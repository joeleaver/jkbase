//! The loop that makes what runs match what the store says of each project's mailboxes: first boot
//! and retries, a larger disk, other facts, and the end of a plane that is off, revoked, deleted
//! or replaced. One step at a time per project; the projects don't wait for each other.
//!
//! **The order of an end:** the state changes first (in the store, by whoever ends it), then the
//! client sessions are cut, the VM is proven dead, what belongs to it is removed, and only then is
//! the store told, which frees its memory and the project's name.

use super::boot::{self, Platform};
use super::{available, places, stop};
use crate::boot::Planes;
use crate::cli::Args;
use crate::layer_plan;
use crate::log_shipper::LogShipper;
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, vm_id};
use anyhow::Result;
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, Store};
use jkbase_proxy::DomainMap;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;
use tracing::{error, info, warn};

const EVERY: Duration = Duration::from_secs(5);
/// Cold boots and removals at once, on the whole host.
const AT_ONCE: usize = 2;
/// After the first failure; twice as long after each more.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MOST: Duration = Duration::from_secs(3600);

pub(crate) struct Keeper {
    pub(super) platform: Arc<Mutex<PlatformState>>,
    pub(super) routing: jkbase_proxy::RoutingTable,
    pub(super) domains: DomainMap,
    pub(super) shipper: Arc<LogShipper>,
    pub(super) sessions: Arc<MailSessions>,
    pub(super) about: Platform,
    notes: SyncMutex<Notes>,
    slots: Semaphore,
}

/// Per project. Lost at a restart, which only means trying again sooner.
#[derive(Default)]
struct Notes {
    busy: HashSet<String>,
    failures: HashMap<String, (u32, Instant)>,
    /// Planes whose image was compared with the facts of this server.
    facts_seen: HashSet<String>,
}

/// What a project needs next.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Nothing,
    /// Remove what its deleted planes left.
    Remove,
    /// Prove its VM dead and give the memory back.
    Stop,
    Boot,
    /// It failed: back to `starting`.
    Retry,
    /// Down and up again, for this.
    Again(&'static str),
}

/// What of a running plane differs from what its VM was booted with.
#[derive(Clone, Copy, Default)]
struct Differs {
    disk_grows: bool,
    facts: bool,
}

fn next(left: bool, plane: Option<&MailboxPlane>, differs: Differs) -> Next {
    // First: until then no newer plane of this project may run.
    if left {
        return Next::Remove;
    }
    let Some(plane) = plane else {
        return Next::Nothing;
    };
    match plane.state {
        PlaneState::Starting => Next::Boot,
        PlaneState::Failed => Next::Retry,
        PlaneState::Off | PlaneState::Revoked => {
            // Its memory is given back only by the step below, so held means not yet done.
            if plane.vm_recorded && plane.reserved_mem_mib > 0 {
                Next::Stop
            } else {
                Next::Nothing
            }
        }
        PlaneState::On if differs.disk_grows => Next::Again("a larger disk"),
        PlaneState::On if differs.facts => Next::Again("other facts"),
        // An upgrade is driven by whoever began it (PR 12); a newer version's state isn't ours.
        PlaneState::On | PlaneState::Upgrading | PlaneState::Unknown => Next::Nothing,
    }
}

fn retry_after(failures: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(RETRY_MOST)
}

impl Keeper {
    pub(crate) fn new(planes: &Planes, sessions: Arc<MailSessions>, args: &Args) -> Arc<Self> {
        Arc::new(Self {
            platform: planes.platform.clone(),
            routing: planes.routing.clone(),
            domains: planes.domains.clone(),
            shipper: planes.shipper.clone(),
            sessions,
            about: Platform {
                domain: args.domain.clone(),
                source_url: args.mail_source_url.clone(),
            },
            notes: SyncMutex::default(),
            slots: Semaphore::new(AT_ONCE),
        })
    }

    /// Without a server around it.
    #[cfg(test)]
    pub(super) fn for_test(
        platform: Arc<Mutex<PlatformState>>,
        dir: &Path,
        about: Platform,
    ) -> Arc<Self> {
        let logs = jkbase_control::logstore::LogStore::new(dir.join("logs"));
        Arc::new(Self {
            platform,
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(logs, dir.join("cursors")),
            sessions: MailSessions::new(),
            about,
            notes: SyncMutex::default(),
            slots: Semaphore::new(AT_ONCE),
        })
    }

    async fn store_and_dir(&self) -> (Store, std::path::PathBuf) {
        let plat = self.platform.lock().await;
        (plat.store.clone(), plat.data_dir.clone())
    }

    fn waits(&self, project: &str) -> bool {
        let notes = self.notes.lock().unwrap();
        notes.busy.contains(project)
            || notes
                .failures
                .get(project)
                .is_some_and(|(_, until)| Instant::now() < *until)
    }

    fn failed(&self, project: &str) {
        let mut notes = self.notes.lock().unwrap();
        let n = notes
            .failures
            .get(project)
            .map_or(0, |f| f.0)
            .saturating_add(1);
        notes
            .failures
            .insert(project.into(), (n, Instant::now() + retry_after(n)));
    }

    /// Whether the image says something else than this server would. Asked until it doesn't, then
    /// not again: a running server's own facts don't change.
    fn facts_differ(&self, store: &Store, data_dir: &Path, plane: &MailboxPlane) -> bool {
        if self
            .notes
            .lock()
            .unwrap()
            .facts_seen
            .contains(&plane.mbx_id)
        {
            return false;
        }
        let settled = || {
            let mut notes = self.notes.lock().unwrap();
            notes.facts_seen.insert(plane.mbx_id.clone());
            false
        };
        let image = vm_paths::metadata_image(data_dir, &vm_id(&plane.project_id, VmRole::Mail));
        match (
            layer_plan::mail_facts_of(&image),
            self.about.facts(store, plane),
        ) {
            (Ok(Some(is)), Ok(should)) if is != should => true,
            (Ok(Some(_)), Ok(_)) => settled(),
            // Keep what runs.
            (Ok(None), _) | (Err(_), _) | (_, Err(_)) => {
                warn!(project = %plane.project_id, "mail VM's facts can't be compared; left as they are");
                settled()
            }
        }
    }

    fn differs(&self, store: &Store, data_dir: &Path, plane: &MailboxPlane) -> Result<Differs> {
        if plane.state != PlaneState::On {
            return Ok(Differs::default());
        }
        let wanted = store.mail_disk_mib(&plane.project_id)?;
        let has = places::disk_mib(data_dir, &plane.project_id)?;
        Ok(Differs {
            disk_grows: has.is_some_and(|has| wanted > has),
            facts: self.facts_differ(store, data_dir, plane),
        })
    }

    /// One step for `project`; `Err` = try again later.
    async fn step(&self, project: &str) -> Result<()> {
        let (store, data_dir) = self.store_and_dir().await;
        let left = store.mail_vms_to_remove()?;
        let has_left = left.iter().any(|l| l.project_id == project);
        let plane = match has_left {
            true => None,
            false => store.mailbox_plane(project)?,
        };
        let differs = match &plane {
            Some(p) => self.differs(&store, &data_dir, p)?,
            None => Differs::default(),
        };
        let id = vm_id(project, VmRole::Mail);
        match (next(has_left, plane.as_ref(), differs), plane) {
            (Next::Remove, _) => {
                self.sessions.cut_vm(&id);
                stop::remove(&self.platform, project, &left).await?;
                info!(%project, "what a deleted mail VM left is removed");
            }
            (Next::Stop, Some(plane)) => {
                self.sessions.cut_vm(&id);
                stop::stop(&self.platform, project).await?;
                store.mail_vm_stopped(&plane)?;
                info!(%project, "mail VM stopped");
            }
            (Next::Boot, Some(plane)) => self.boot(&store, &plane).await?,
            (Next::Retry, Some(plane)) => {
                if let Some(plane) = store.step_mailbox_plane(&plane, PlaneStep::Starting)? {
                    self.boot(&store, &plane).await?;
                }
            }
            (Next::Again(why), Some(plane)) => {
                let wanted = store.mail_disk_mib(project)?;
                let has = places::disk_mib(&data_dir, project)?.unwrap_or(0);
                // Asked before it goes down: it serves on with the disk it has.
                places::room_for(&data_dir, wanted.saturating_sub(has))?;
                info!(%project, why, "mail VM restarts");
                if let Some(plane) = store.step_mailbox_plane(&plane, PlaneStep::Starting)? {
                    self.boot(&store, &plane).await?;
                }
            }
            (Next::Nothing, _) | (_, None) => {}
        }
        Ok(())
    }

    async fn boot(&self, store: &Store, plane: &MailboxPlane) -> Result<()> {
        let up = boot::boot(self, plane).await;
        let step = match &up {
            Ok(()) => PlaneStep::On,
            Err(e) => PlaneStep::Failed(&format!("{e:#}")),
        };
        // `None`: it was ended meanwhile, and the next round sees to that.
        store.step_mailbox_plane(plane, step)?;
        up
    }

    /// The projects that may need a step. A plane's row that can't be read is no reason to act.
    fn projects(store: &Store) -> Result<BTreeSet<String>> {
        let left = store.mail_vms_to_remove()?;
        let planes = store.list_mailbox_planes()?;
        let planes = planes.into_iter().map(|p| p.project_id);
        Ok(left
            .into_iter()
            .map(|l| l.project_id)
            .chain(planes)
            .collect())
    }

    /// One round: a step begun for every project that isn't at one or waiting.
    async fn round(self: &Arc<Self>, available: bool) -> tokio::task::JoinSet<()> {
        let mut steps = tokio::task::JoinSet::new();
        if !available {
            return steps;
        }
        let (store, _) = self.store_and_dir().await;
        let projects = match Self::projects(&store) {
            Ok(p) => p,
            Err(e) => {
                error!(error = %format!("{e:#}"), "mail planes can't be read; no mail VM is changed");
                return steps;
            }
        };
        for project in projects {
            if self.waits(&project) {
                continue;
            }
            self.notes.lock().unwrap().busy.insert(project.clone());
            let busy = Busy(self.clone(), project);
            steps.spawn(async move {
                let Busy(k, project) = &busy;
                let _slot = k.slots.acquire().await;
                match k.step(project).await {
                    Ok(()) => {
                        k.notes.lock().unwrap().failures.remove(project);
                    }
                    Err(e) => {
                        error!(%project, error = %format!("{e:#}"), "mail VM: trying again later");
                        k.failed(project);
                    }
                }
            });
        }
        steps
    }
}

/// Whatever ends a step ends its hold on the project, a panic too.
struct Busy(Arc<Keeper>, String);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.notes.lock().unwrap().busy.remove(&self.1);
    }
}

pub(crate) async fn run(keeper: Arc<Keeper>) {
    if !available() {
        return;
    }
    tell_unknown(&keeper).await;
    loop {
        keeper.round(available()).await.detach_all();
        tokio::time::sleep(EVERY).await;
    }
}

/// Once per start: files no plane is known for, which nothing here will ever delete.
async fn tell_unknown(keeper: &Keeper) {
    let (store, data_dir) = keeper.store_and_dir().await;
    let known: BTreeSet<String> = match Keeper::projects(&store) {
        Ok(p) => p,
        Err(_) => return, // the first round says so
    };
    for path in places::unknown(&data_dir, |p| known.contains(p)) {
        warn!(path = %path.display(), "a mail VM's file no mailboxes are known for; left alone");
    }
}

#[cfg(test)]
#[path = "keeper_tests.rs"]
mod tests;
