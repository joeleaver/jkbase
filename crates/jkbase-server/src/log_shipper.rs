//! Host-side log shipper.
//!
//! Periodically pulls new log lines from each running guest agent over HTTP and
//! appends them to the persistent [`LogStore`]. Pull (host-initiated) rather than
//! push keeps the trust boundary intact: the untrusted guest only ever responds,
//! it never reaches into the control plane.
//!
//! Deduplication uses a per-project cursor of `(agent boot_id, agent seq)`. The
//! agent assigns a monotonic seq per process incarnation and exposes a `boot_id`
//! that changes on cold boot. We fetch `?since=<seq>` so the agent returns only
//! new lines; when the `boot_id` changes (cold boot reset the seq counter) we
//! refetch the full buffer. Cursors are persisted to disk so a server restart
//! doesn't re-ship (and thus duplicate) a snapshot-restored agent's buffer.

use crate::platform::{PlatformState, VmLifecycle};
use anyhow::Result;
use jkbase_common::logs::LogsResponse;
use jkbase_control::logstore::LogStore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, warn};

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Serialize, Deserialize)]
struct Cursor {
    boot_id: String,
    seq: u64,
}

pub struct LogShipper {
    log_store: LogStore,
    cursor_path: PathBuf,
    cursors: Mutex<HashMap<String, Cursor>>,
    /// Per-project locks so the poll loop and the hibernate/redeploy final flush
    /// can't ship the same project concurrently (which would double-append).
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl LogShipper {
    pub fn new(log_store: LogStore, cursor_path: PathBuf) -> Arc<Self> {
        let cursors = load_cursors(&cursor_path);
        Arc::new(Self {
            log_store,
            cursor_path,
            cursors: Mutex::new(cursors),
            locks: Mutex::new(HashMap::new()),
        })
    }

    async fn project_lock(&self, project_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks
            .entry(project_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Fetch and persist any new log lines from one running agent.
    /// Best-effort: transport errors are logged at debug and otherwise ignored
    /// (the next poll retries).
    pub async fn ship(&self, project_id: &str, ip: &str) {
        let lock = self.project_lock(project_id).await;
        let _guard = lock.lock().await;

        let (used_since, stored_boot) = {
            let cursors = self.cursors.lock().await;
            match cursors.get(project_id) {
                Some(c) => (c.seq, Some(c.boot_id.clone())),
                None => (0, None),
            }
        };

        let mut resp = match fetch_logs(ip, used_since).await {
            Ok(r) => r,
            Err(e) => {
                debug!(project = %project_id, ip, error = %e, "log fetch failed");
                return;
            }
        };

        // boot_id mismatch ⇒ the agent restarted and its seq counter reset, so the
        // `since` we sent referred to a previous incarnation. Refetch everything.
        let reset = stored_boot.as_deref() != Some(resp.boot_id.as_str());
        if reset && used_since > 0 {
            match fetch_logs(ip, 0).await {
                Ok(r) => resp = r,
                Err(e) => {
                    debug!(project = %project_id, ip, error = %e, "log refetch failed");
                    return;
                }
            }
        }

        if resp.lines.is_empty() {
            // Record the (possibly new) boot_id so future resets are detected even
            // when the agent currently has no buffered output.
            if reset {
                self.update_cursor(project_id, resp.boot_id, 0).await;
            }
            return;
        }

        let new_seq = resp.lines.iter().map(|l| l.seq).max().unwrap_or(used_since);
        let boot_id = resp.boot_id.clone();

        if let Err(e) = self.log_store.append(project_id, &resp.lines) {
            warn!(project = %project_id, error = %e, "failed to persist shipped logs");
            return;
        }

        self.update_cursor(project_id, boot_id, new_seq).await;
    }

    async fn update_cursor(&self, project_id: &str, boot_id: String, seq: u64) {
        let snapshot = {
            let mut cursors = self.cursors.lock().await;
            cursors.insert(project_id.to_string(), Cursor { boot_id, seq });
            cursors.clone()
        };
        self.persist(&snapshot);
    }

    fn persist(&self, cursors: &HashMap<String, Cursor>) {
        let Ok(json) = serde_json::to_vec(cursors) else {
            return;
        };
        if let Err(e) = std::fs::write(&self.cursor_path, json) {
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

async fn fetch_logs(ip: &str, since: u64) -> Result<LogsResponse> {
    fetch_logs_at(&format!("{ip}:{}", crate::agent_client::AGENT_PORT), since).await
}

/// Pull from the agent at `addr` directly — never through the public proxy, which refuses
/// `/_jkbase/`; unstamped, so the agent's edge fence admits it.
async fn fetch_logs_at(addr: &str, since: u64) -> Result<LogsResponse> {
    // Bound the whole connect->handshake->send->collect against a wedged agent so
    // neither the 2s steady-state poll nor the shutdown final-flush can hang (and
    // so the spawned `conn` task can't accumulate against an unresponsive guest).
    tokio::time::timeout(Duration::from_secs(3), async {
        let stream = tokio::net::TcpStream::connect(addr).await?;
        let io = hyper_util::rt::TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
        tokio::spawn(conn);

        let url = format!("http://{addr}/_jkbase/logs?since={since}");
        let req = hyper::Request::builder()
            .uri(url)
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())?;

        let resp = sender.send_request(req).await?;
        let body = http_body_util::BodyExt::collect(resp.into_body())
            .await?
            .to_bytes();
        Ok(serde_json::from_slice(&body)?)
    })
    .await
    .map_err(|_| anyhow::anyhow!("fetch_logs timed out"))?
}

/// Periodically pull new guest logs from every running VM into the persistent
/// log store so they survive hibernation, restart, and crashes.
pub(crate) async fn log_shipper_loop(
    platform: Arc<Mutex<PlatformState>>,
    shipper: Arc<LogShipper>,
) {
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;

        let running: Vec<String> = {
            let plat = platform.lock().await;
            let running = plat.vm_states.iter();
            let running = running.filter(|(_, s)| **s == VmLifecycle::Running);
            running.map(|(id, _)| id.clone()).collect()
        };

        for id in running {
            // Asked for at its turn: agents that don't answer make a round long, and by then the
            // address may be another VM's.
            let ip = running_ip(&*platform.lock().await, &id);
            if let Some(ip) = ip {
                shipper.ship(&id, &ip).await;
            }
        }
    }
}

/// Where `id`'s VM is, if it runs.
fn running_ip(plat: &PlatformState, id: &str) -> Option<String> {
    if plat.vm_states.get(id) != Some(&VmLifecycle::Running) {
        return None;
    }
    Some(plat.store.get_vm_allocation(id).ok()??.ip)
}

#[cfg(test)]
mod tests {
    use crate::agent_client::tests::{assert_host_shaped, recording_agent};
    use crate::platform::{PlatformState, VmLifecycle};

    #[test]
    fn a_vm_that_is_gone_or_doesnt_run_has_no_address_to_ask() {
        let dir = tempfile::tempdir().unwrap();
        let store = jkbase_control::store::Store::open(&dir.path().join("s.redb")).unwrap();
        let slot = |n: u8| (format!("tap{n}"), format!("172.16.0.{n}"), String::new());
        let ip = store.allocate_vm("p", "", &slot).unwrap().0.ip;
        let mut plat = PlatformState::for_test(dir.path(), store.clone());
        assert_eq!(super::running_ip(&plat, "p"), None);
        plat.vm_states.insert("p".into(), VmLifecycle::Running);
        assert_eq!(super::running_ip(&plat, "p"), Some(ip));
        store.remove_vm_allocation("p").unwrap();
        assert_eq!(super::running_ip(&plat, "p"), None);
    }

    #[tokio::test]
    async fn the_shipper_pulls_logs_from_the_agent_directly_unstamped() {
        let (addr, seen) = recording_agent().await;
        let resp = super::fetch_logs_at(&addr, 42).await.unwrap();
        assert_eq!(resp.boot_id, "b");
        assert_host_shaped(&seen.lock().unwrap(), &["/_jkbase/logs?since=42"]);
    }
}
