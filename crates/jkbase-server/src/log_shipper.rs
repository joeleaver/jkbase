//! Host-side log shipper.
//!
//! Collects the new log lines of each running guest agent over HTTP and appends them to the
//! persistent [`LogStore`]. Pull (host-initiated) rather than push keeps the trust boundary intact:
//! the untrusted guest only ever responds, it never reaches into the control plane.
//!
//! The question waits: the agent answers when it has a line, or empty after [`LOGS_WAIT`], and is
//! then asked again. An agent from before that answers at once, and is asked every [`PACE`].
//!
//! Each VM has a task of its own with one question at a time, bounded in time and size
//! ([`mod@ask`]), so a guest that is silent, dribbles or floods keeps nobody waiting but itself, and
//! whatever it answers it isn't asked faster than [`PACE`], but for a few questions ([`CATCH_UP`])
//! after a full answer.
//!
//! Deduplication uses a per-project cursor of `(agent boot_id, agent seq)`. The
//! agent assigns a monotonic seq per process incarnation and exposes a `boot_id`
//! that changes on cold boot. We fetch `?since=<seq>` so the agent returns only
//! new lines; when the `boot_id` changes (cold boot reset the seq counter) we
//! refetch the full buffer. Cursors are persisted to disk so a server restart
//! doesn't re-ship (and thus duplicate) a snapshot-restored agent's buffer.
//!
//! No lock is held while a question is open: the last flush before a sleep or redeploy asks at once,
//! beside one that waits. What each brings is measured against the cursor when it is stored
//! ([`Book::land`]), so a line that both bring is stored once.

mod ask;

use crate::agent_client::agent_addr;
use crate::platform::{PlatformState, VmLifecycle};
use ask::{Answer, ask};
#[cfg(doc)]
use jkbase_common::logs::LOGS_WAIT;
use jkbase_control::logstore::LogStore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

/// The least time between two questions to one VM, and after an answer with lines: what an app says
/// meanwhile comes in one answer. Also how often the VMs that run are looked up.
const PACE: Duration = Duration::from_secs(2);

/// How many questions may follow at once on answers that were cut: an app that says more in [`PACE`] than
/// one answer holds would lose what its agent can't keep.
const CATCH_UP: usize = 4;

/// How often a flush asks, at most: a full buffer of long lines takes several answers, and its callers
/// bound the whole of it in time.
const FLUSH_ROUNDS: usize = 16;

#[derive(Clone, Serialize, Deserialize)]
struct Cursor {
    boot_id: String,
    seq: u64,
}

pub struct LogShipper {
    book: Arc<Mutex<Book>>,
    /// The task that asks each running VM, with the VM's incarnation.
    asking: std::sync::Mutex<HashMap<String, (u64, AbortHandle)>>,
}

impl LogShipper {
    pub fn new(log_store: LogStore, cursor_path: PathBuf) -> Arc<Self> {
        let cursors = load_cursors(&cursor_path);
        Arc::new(Self {
            book: Arc::new(Mutex::new(Book {
                log_store,
                cursor_path,
                cursors,
            })),
            asking: Default::default(),
        })
    }

    /// Fetch and persist, now, whatever one agent has that is new: before its VM sleeps or goes.
    /// Best-effort: an error ends it, and is logged at debug. The caller bounds it.
    ///
    /// Ends the VM's waiting question first, so that its connection isn't in the snapshot.
    /// [`log_shipper_loop`] begins anew if the VM runs on.
    pub async fn ship(&self, project_id: &str, ip: &str) {
        if let Some((_, task)) = self.asking.lock().unwrap().remove(project_id) {
            task.abort();
        }
        for _ in 0..FLUSH_ROUNDS {
            let cursor = self.cursor(project_id).await;
            match ask(&agent_addr(ip), cursor.as_ref(), false).await {
                Ok(answer) => {
                    if !self.land(project_id, cursor, answer).await {
                        return;
                    }
                }
                Err(e) => {
                    debug!(project = %project_id, ip, error = %e, "log fetch failed");
                    return;
                }
            }
        }
    }

    async fn cursor(&self, project_id: &str) -> Option<Cursor> {
        self.book.lock().await.cursors.get(project_id).cloned()
    }

    /// [`Book::land`] on a thread that may block. Once begun it is done whole, also if the caller is
    /// dropped: lines stored without their cursor would be stored again.
    async fn land(&self, project_id: &str, asked: Option<Cursor>, answer: Answer) -> bool {
        // One at a time, so that a disk that hangs takes one thread and not one for each VM.
        let mut book = self.book.clone().lock_owned().await;
        let id = project_id.to_string();
        let landed = tokio::task::spawn_blocking(move || book.land(&id, asked, answer));
        landed.await.unwrap_or(false)
    }

    /// Have each of the `running` VMs (id, incarnation) asked by a task of its own, and no other.
    fn ask_each(
        self: &Arc<Self>,
        platform: &Arc<Mutex<PlatformState>>,
        running: HashMap<String, u64>,
    ) {
        let mut asking = self.asking.lock().unwrap();
        asking.retain(|id, (vm, task)| {
            let same = running.get(id) == Some(vm);
            if !same {
                // Its question may be to a VM that is gone, whose address another has by now.
                task.abort();
            }
            same && !task.is_finished()
        });
        for (id, vm) in running {
            asking.entry(id.clone()).or_insert_with(|| {
                let task = tokio::spawn(self.clone().ask_on(platform.clone(), id, vm));
                (vm, task.abort_handle())
            });
        }
    }

    /// Ask the VM `id` in its incarnation `vm` for lines, again and again, until it doesn't run.
    async fn ask_on(self: Arc<Self>, platform: Arc<Mutex<PlatformState>>, id: String, vm: u64) {
        // Only what the last answer said. A guest that lies about it gains nothing: the pace is the
        // same.
        let mut waits = false;
        let mut caught_up = 0;
        loop {
            // Asked for each time: by now the address may be another VM's.
            let Some(ip) = running_ip(&*platform.lock().await, &id, vm) else {
                return;
            };
            let cursor = self.cursor(&id).await;
            let began = Instant::now();
            let (mut quiet, mut cut) = (false, false);
            match ask(&agent_addr(&ip), cursor.as_ref(), waits).await {
                Ok(answer) => {
                    // Still the same VM at the same address, so the answer is its own. One that
                    // stopped meanwhile is flushed by whoever stops it.
                    if running_ip(&*platform.lock().await, &id, vm).as_ref() != Some(&ip) {
                        return;
                    }
                    waits = answer.waits;
                    (quiet, cut) = (answer.lines.is_empty(), answer.cut);
                    self.land(&id, cursor, answer).await;
                }
                Err(e) => debug!(project = %id, ip, error = %e, "log fetch failed"),
            }
            if cut && caught_up < CATCH_UP {
                caught_up += 1;
                continue;
            }
            caught_up = 0;
            // After a quiet wait at once, so that the next line finds a question open.
            let from = if quiet { began } else { Instant::now() };
            tokio::time::sleep_until(from + PACE).await;
        }
    }
}

/// How far each project's lines are stored.
struct Book {
    log_store: LogStore,
    cursor_path: PathBuf,
    cursors: HashMap<String, Cursor>,
}

impl Book {
    /// Store what is new in the `answer` to a question from the cursor `asked`. Returns whether there
    /// is more to ask for right away.
    fn land(&mut self, project_id: &str, asked: Option<Cursor>, mut answer: Answer) -> bool {
        let now = self.cursors.get(project_id);
        if now.map(|c| &c.boot_id) != asked.as_ref().map(|c| &c.boot_id) {
            // Another question met another boot meanwhile. This answer may be from before it, or lack
            // that boot's first lines.
            return true;
        }
        let same_boot = now.is_some_and(|c| c.boot_id == answer.boot_id);
        if !same_boot && asked.is_some_and(|c| c.seq > 0) {
            // The agent restarted and its seq counter reset, so the `since` we sent referred to a
            // previous incarnation. Refetch everything.
            self.set_cursor(project_id, answer.boot_id, 0);
            return true;
        }
        // Another question may have brought some of these.
        let stored = now.filter(|_| same_boot).map_or(0, |c| c.seq);
        answer.lines.retain(|l| l.seq > stored);
        let Some(newest) = answer.lines.iter().map(|l| l.seq).max() else {
            // Record the (possibly new) boot_id so future resets are detected even
            // when the agent currently has no buffered output.
            if !same_boot {
                self.set_cursor(project_id, answer.boot_id, 0);
            }
            return answer.cut;
        };
        if let Err(e) = self.log_store.append(project_id, &answer.lines) {
            warn!(project = %project_id, error = %e, "failed to persist shipped logs");
            return false;
        }
        self.set_cursor(project_id, answer.boot_id, newest);
        answer.cut
    }

    fn set_cursor(&mut self, project_id: &str, boot_id: String, seq: u64) {
        let cursor = Cursor { boot_id, seq };
        self.cursors.insert(project_id.to_string(), cursor);
        let Ok(json) = serde_json::to_vec(&self.cursors) else {
            return;
        };
        // Beside the file and then over it: half a file would lose every project's cursor.
        let new = self.cursor_path.with_extension("new");
        let written = std::fs::write(&new, json);
        if let Err(e) = written.and_then(|()| std::fs::rename(&new, &self.cursor_path)) {
            debug!(error = %e, "failed to persist log cursors");
        }
    }
}

fn load_cursors(path: &Path) -> HashMap<String, Cursor> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Collect new guest logs from every running VM (apps, databases and mail alike) into the persistent
/// log store so they survive hibernation, restart, and crashes.
pub(crate) async fn log_shipper_loop(
    platform: Arc<Mutex<PlatformState>>,
    shipper: Arc<LogShipper>,
) {
    loop {
        tokio::time::sleep(PACE).await;

        let running: HashMap<String, u64> = {
            let plat = platform.lock().await;
            let states = plat.vm_states.iter();
            let running = states.filter(|(_, s)| **s == VmLifecycle::Running);
            // One without an incarnation is being replaced.
            running
                .filter_map(|(id, _)| Some((id.clone(), plat.vm_incarnations.current(id)?)))
                .collect()
        };
        shipper.ask_each(&platform, running);
    }
}

/// Where `id`'s VM is, if its incarnation `vm` runs.
fn running_ip(plat: &PlatformState, id: &str, vm: u64) -> Option<String> {
    if plat.vm_states.get(id) != Some(&VmLifecycle::Running)
        || !plat.vm_incarnations.is_current(id, vm)
    {
        return None;
    }
    Some(plat.store.get_vm_allocation(id).ok()??.ip)
}

#[cfg(test)]
mod tests;
