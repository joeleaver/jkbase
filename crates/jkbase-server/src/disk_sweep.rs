//! Removes what is left of disk copies that nobody works on: a server's that died, or one whose copier
//! gave up or panicked. Comes back until it is done, as whoever has a device open may take long to go.
//!
//! In the background from a server's start on. A try holds only that app's lock, and only briefly, so
//! no boot waits for it; a boot that is first removes the same by itself (`Copies::attach`).

use crate::disk_moves::records::DiskRecords;
use crate::disk_moves::{Vm, doubt};
use crate::disk_recovery::{LOOK_WAIT, Site, bring_back, leased};
use crate::platform::PlatformState;
use crate::vm_lock::VmGuard;
use anyhow::Result;
use jkbase_orch::pause;
use jkbase_orch::vm::FcProcess;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// Between two looks for leftovers, and between two tries at one at most.
const LOOK: Duration = Duration::from_secs(10);
const SLOWEST: Duration = Duration::from_secs(60);
/// While something is left.
const SOON: Duration = Duration::from_secs(1);
/// What is left for so long won't go by itself.
const REPORT: Duration = Duration::from_secs(3600);

pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    let Some(site) = Site::of(&platform).await else {
        return;
    };
    let mut sweeper = Sweeper::new(platform, site);
    loop {
        sweeper.round().await;
        tokio::time::sleep(sweeper.pause()).await;
    }
}

/// One leftover that didn't go at the first try.
struct Stuck {
    since: Instant,
    next: Instant,
    wait: Duration,
    reported: bool,
}

pub(crate) struct Sweeper {
    platform: Arc<Mutex<PlatformState>>,
    site: Site,
    /// A try that hangs holds up no other disk's.
    tries: JoinSet<(String, Result<()>)>,
    trying: HashSet<String>,
    stuck: HashMap<String, Stuck>,
}

impl Sweeper {
    pub(crate) fn new(platform: Arc<Mutex<PlatformState>>, site: Site) -> Self {
        Self {
            platform,
            site,
            tries: JoinSet::new(),
            trying: HashSet::new(),
            stuck: HashMap::new(),
        }
    }

    fn pause(&self) -> Duration {
        match self.trying.is_empty() && self.stuck.is_empty() {
            true => LOOK,
            false => SOON,
        }
    }

    /// Note how the tries went, and begin those that are due. Waits for none.
    pub(crate) async fn round(&mut self) {
        while let Some(done) = self.tries.try_join_next() {
            // The work's own panic is an error in here, so this has the id.
            if let Ok((id, done)) = done {
                self.trying.remove(&id);
                self.note(id, done);
            }
        }
        let copies = self.site.copies.clone();
        let left = tokio::task::spawn_blocking(move || copies.left()).await;
        let ids = match left {
            Ok(Ok(ids)) => ids,
            Ok(Err(e)) => return warn!(error = %e, "leftovers of disk copies can't be listed"),
            Err(e) => return warn!(error = %e, "leftovers of disk copies can't be listed"),
        };
        // A boot may have been first.
        self.stuck
            .retain(|id, _| ids.contains(id) || self.trying.contains(id));
        for id in ids {
            let due = self.stuck.get(&id).is_none_or(|s| s.next <= Instant::now());
            if !due || !self.trying.insert(id.clone()) {
                continue;
            }
            let (platform, site) = (self.platform.clone(), self.site.clone());
            self.tries.spawn(async move {
                let done = sweep_disk(&platform, &site, &id).await;
                (id, done)
            });
        }
    }

    fn note(&mut self, id: String, done: Result<()>) {
        let e = match done {
            Ok(()) => {
                self.stuck.remove(&id);
                return info!(project = %id, "removed what was left of a disk copy");
            }
            Err(e) => format!("{e:#}"),
        };
        let now = Instant::now();
        let stuck = self.stuck.entry(id.clone()).or_insert_with(|| {
            warn!(project = %id, error = %e, "what is left of a disk copy stays for now");
            Stuck {
                since: now,
                next: now,
                wait: SOON,
                reported: false,
            }
        });
        stuck.next = now + stuck.wait;
        stuck.wait = (stuck.wait * 2).min(SLOWEST);
        if !stuck.reported && now - stuck.since > REPORT {
            stuck.reported = true;
            error!(project = %id, error = %e, "what is left of a disk copy doesn't go: no copies of this disk");
        }
    }
}

/// The VM this server runs, which may be on the live device.
struct Running {
    fc: FcProcess,
    api: PathBuf,
    records: DiskRecords,
}

/// One try. A VM on the live device is moved back on to a loop first.
pub(crate) async fn sweep_disk(
    platform: &Arc<Mutex<PlatformState>>,
    site: &Site,
    id: &str,
) -> Result<()> {
    let (vms, copies) = (platform.clone(), site.copies.clone());
    let (runtime_dir, runtime) = (site.runtime_dir.clone(), tokio::runtime::Handle::current());
    leased(platform, id, move |lock| {
        // Under the VM's lock, so that it is still so when it is used.
        let plat = vms.blocking_lock();
        let running = plat.vms.get(lock.id()).and_then(|vm| {
            Some(Running {
                fc: vm.process()?,
                api: vm.socket_path().to_path_buf(),
                records: DiskRecords {
                    disks: plat.data_disk.clone(),
                    token: plat.disk_tokens.get(lock.id())?.clone(),
                    runtime_dir,
                    id: lock.id().to_string(),
                    runtime,
                },
            })
        });
        drop(plat);
        let taken = copies.take_over(lock.id(), LOOK_WAIT)?;
        let Some(d) = taken.as_ref().and_then(|t| t.devices.as_ref()) else {
            return Ok(());
        };
        if let Some(r) = &running {
            come_back(&lock, d, r)?;
        }
        Ok(d.remove_within(LOOK_WAIT)?)
    })
    .await
}

fn come_back(
    lock: &VmGuard,
    d: &jkbase_substrate::disk_copy::CopyDevices,
    r: &Running,
) -> Result<()> {
    let vm = Vm {
        api: &r.api,
        drive_id: "data",
        records: &r.records,
        doubt: doubt(r.fc.pid, r.fc.starttime),
        budget: pause::BUDGET,
        at: &|_| {},
    };
    bring_back(
        lock,
        d,
        r.fc.pid,
        &vm,
        Duration::ZERO,
        &AtomicBool::new(false),
    )
}
