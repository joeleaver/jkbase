//! The real [`World`]. It has the platform's state to read, and is the only one in here that has.
//!
//! No VM's lock is taken or queued for, as a sleep would be called off for it, and no lock is held while
//! anything is waited for. Whatever may touch a disk goes [`Aside`].

use super::Shared;
use super::aside::Aside;
use super::ask;
use super::check::{NotNow, World};
use super::hands::VmHands;
use super::judge::{Answer, CpuTime, OwnDisk, Signals};
use super::ledger::Ledger;
use super::left::{Left, NoSteps};
use super::moved::Moves;
use super::own_disk::HostDisk;
use super::turns::Turns;
use crate::adoption::proc_alive_at;
use crate::agent_watchdog::diagnostics::cpu_usage_usec;
use crate::disk_sweep::waits_for_a_disk;
use crate::mail_vm::watch::is_down;
use crate::metering::OwnTraffic;
use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle, unix_now};
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_launch::Launcher;
use jkbase_control::store::{PlaneState, Store};
use jkbase_orch::pause::{self, Api};
use jkbase_orch::vm::FcProcess;
use jkbase_substrate::DataDiskProvider;
use jkbase_substrate::device_io::{self, DeviceIo};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, timeout};

/// For the platform's lock. Whoever has it for longer has no VM checked meanwhile.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// For what is read from memory unless the host's disk hangs.
const READ_WAIT: Duration = Duration::from_secs(5);
/// In the data directory. While it is there, whatever it is, nobody is asked. The operator makes and
/// removes it.
pub(super) const OFF_FILE: &str = "disk-health-off";
const FIRECRACKER_WAIT: Duration = Duration::from_secs(2);

pub(super) struct Vms {
    platform: Arc<Mutex<PlatformState>>,
    pub(super) aside: Aside,
    pub(super) own_disk: HostDisk,
    pub(super) turns: Turns,
    pub(super) moves: Arc<Moves>,
    ledger: Arc<Ledger>,
    pub(super) left: Left,
    off: AtomicBool,
}

/// The platform's state, to read: what looks can't as much as name a way to change it ([`VmHands`] can).
struct Seen<'a>(MutexGuard<'a, PlatformState>);

impl Deref for Seen<'_> {
    type Target = PlatformState;

    fn deref(&self) -> &PlatformState {
        &self.0
    }
}

/// A running VM, as of one moment.
#[derive(Clone)]
pub(super) struct Vm {
    pub id: String,
    pub incarnation: u64,
    pub fc: FcProcess,
    pub cgroup: PathBuf,
    pub console_log: PathBuf,
    pub data_dir: PathBuf,
    pub store: Store,
    api: Api,
    disks: Arc<dyn DataDiskProvider>,
    ip: String,
    own_traffic: OwnTraffic,
}

impl Vms {
    /// With nothing shared, for a test.
    #[cfg(test)]
    pub(super) fn new(platform: Arc<Mutex<PlatformState>>, own_disk: HostDisk) -> Self {
        Self {
            platform,
            ledger: Arc::new(Ledger::new(own_disk.dir())),
            moves: Arc::new(Moves::new(own_disk.dir(), own_disk.dir())),
            aside: Aside::default(),
            own_disk,
            turns: Turns::default(),
            left: Left::default(),
            off: AtomicBool::new(false),
        }
    }

    pub(super) fn shared(platform: Arc<Mutex<PlatformState>>, with: &Shared) -> Self {
        Self {
            platform,
            aside: with.aside.clone(),
            own_disk: with.own_disk.clone(),
            turns: with.turns.clone(),
            moves: with.moves.clone(),
            ledger: with.ledger.clone(),
            left: with.left.clone(),
            off: AtomicBool::new(false),
        }
    }

    async fn plat(&self) -> Option<Seen<'_>> {
        let plat = timeout(LOCK_WAIT, self.platform.lock()).await;
        plat.ok().map(Seen)
    }

    /// As the last look for the switch left it.
    pub(super) fn is_off(&self) -> bool {
        self.off.load(SeqCst)
    }

    pub(super) fn turn(&self, off: bool) {
        self.off.store(off, SeqCst);
    }

    /// Whether the operator turned the check off. An error is a yes: off is the safe side. `None` if there
    /// is no answer in time.
    pub(super) async fn is_turned_off(&self) -> Option<bool> {
        let file = self.plat().await?.data_dir.join(OFF_FILE);
        let look = move || match std::fs::symlink_metadata(file) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        self.aside.run("off".into(), READ_WAIT, look).await
    }

    /// Every VM that runs with a data disk, and which one it is. `None` if nobody can say just now.
    pub(super) async fn running(&self) -> Option<Vec<(String, u64)>> {
        let plat = self.plat().await?;
        let ids = plat.disk_tokens.keys();
        Some(
            ids.filter_map(|id| Some((id.clone(), runs(&plat, id)?)))
                .collect(),
        )
    }
}

fn runs(plat: &PlatformState, id: &str) -> Option<u64> {
    let runs = plat.vm_states.get(id) == Some(&VmLifecycle::Running);
    plat.vm_incarnations.current(id).filter(|_| runs)
}

/// The VM's incarnation, if it runs with a data disk and nobody is at work on it: a deploy, a sleep, a
/// move, an upgrade and the steps after a restore each say so before they begin.
fn at_rest(plat: &PlatformState, id: &str) -> Option<u64> {
    undisturbed(plat, id).filter(|_| !plat.vm_locks.is_taken(id))
}

/// [`at_rest`], for who has the VM's lock itself.
pub(super) fn undisturbed(plat: &PlatformState, id: &str) -> Option<u64> {
    let (project, role) = split_vm_id(id);
    let in_steps = match role {
        VmRole::App | VmRole::Db => false,
        VmRole::Mail => plat.mail_steps.of(project).is_some(),
    };
    let in_hands = in_steps
        || plat.closing
        || plat.deploying.contains(project)
        || plat.fc_stopping.contains_key(id)
        || !plat.disk_tokens.contains_key(id);
    runs(plat, id).filter(|_| !in_hands)
}

/// The address of `id`, if it is to be asked: a mail VM only while its mailboxes are on, and none that is
/// cut off from the network and so can't answer.
fn address(store: &Store, id: &str) -> Option<String> {
    let (project, role) = split_vm_id(id);
    match role {
        VmRole::App | VmRole::Db => {}
        VmRole::Mail => {
            let plane = store.mailbox_plane(project).ok()??;
            if plane.state != PlaneState::On {
                return None;
            }
        }
    }
    let slot = store.get_vm_allocation(id).ok()??;
    (!is_down(&slot.tap_device)).then_some(slot.ip)
}

impl World for Vms {
    type Vm = Vm;

    async fn vm(&self, id: &str) -> Result<Vm, NotNow> {
        let mut vm = {
            let plat = self.plat().await.ok_or(NotNow::Changes)?;
            let incarnation = at_rest(&plat, id).ok_or(NotNow::Changes)?;
            let vm = plat.vms.get(id).ok_or(NotNow::Changes)?;
            let cgroup = match split_vm_id(id).1 {
                VmRole::App | VmRole::Db => PathBuf::from(RUNTIME_CGROUP_PARENT).join(id),
                VmRole::Mail => Launcher::of(&plat).jail_cgroup(id),
            };
            Vm {
                id: id.into(),
                incarnation,
                fc: vm.process().ok_or(NotNow::Changes)?,
                cgroup,
                console_log: vm.log_path().into(),
                data_dir: plat.data_dir.clone(),
                store: plat.store.clone(),
                api: vm.api(),
                disks: plat.data_disk.clone(),
                ip: String::new(),
                own_traffic: plat.own_traffic.clone(),
            }
        };
        vm.ip = match self.address(&vm).await {
            None => return Err(NotNow::Hangs),
            Some(None) => return Err(NotNow::CutOff(vm.incarnation)),
            Some(Some(ip)) => ip,
        };
        Ok(vm)
    }

    fn incarnation(&self, vm: &Vm) -> u64 {
        vm.incarnation
    }

    /// Waits for the platform's lock however long: "none" would be taken for the VM's end.
    async fn current(&self, id: &str) -> Option<u64> {
        let plat = Seen(self.platform.lock().await);
        let has_vm = plat.vms.contains_key(id);
        plat.vm_incarnations.current(id).filter(|_| has_vm)
    }

    async fn is_same(&self, vm: &Vm) -> bool {
        (self.plat().await).is_some_and(|p| at_rest(&p, &vm.id) == Some(vm.incarnation))
    }

    async fn is_unchanged(&self, vm: &Vm) -> Option<bool> {
        let address = self.address(vm).await;
        if !self.is_same(vm).await {
            return Some(false);
        }
        address.map(|ip| ip.as_ref() == Some(&vm.ip))
    }

    async fn ask(&self, vm: &Vm, number: u64) -> Answer {
        let (answer, cost) = ask::ask(&vm.ip, number).await;
        vm.own_traffic.add(&vm.id, cost);
        answer
    }

    async fn device(&self, vm: &Vm) -> Option<DeviceIo> {
        let v = vm.clone();
        let look = move || device(&v);
        (self.aside)
            .run(format!("device {}", vm.id), READ_WAIT, look)
            .await?
    }

    async fn signals(&self, vm: &Vm) -> Option<Signals> {
        let (v, api) = (vm.clone(), vm.api.clone());
        // Apart: a Firecracker that never answers may keep its thread, and the rest is to be seen then.
        let answers = self.aside.run(
            format!("firecracker {}", vm.id),
            FIRECRACKER_WAIT + READ_WAIT,
            move || pause::answers(&api, FIRECRACKER_WAIT).is_ok(),
        );
        let host = self
            .aside
            .run(format!("signals {}", vm.id), READ_WAIT, move || {
                let waits_for_disk = waits_for_a_disk(v.fc.pid);
                let seen = (Instant::now(), device(&v), cpu(&v.cgroup));
                // Or all of it may be another process's.
                proc_alive_at(v.fc.pid, v.fc.starttime).then_some((waits_for_disk, seen))
            });
        let (answers, host) = tokio::join!(answers, host);
        let (waits_for_disk, (at, device, cpu)) = host??;
        Some(Signals {
            at,
            device,
            cpu,
            firecracker_answers: answers == Some(true),
            waits_for_disk,
        })
    }

    fn own_disk(&self, since: Instant) -> OwnDisk {
        self.own_disk.ask(since)
    }

    fn number(&self) -> Option<u64> {
        let mut bytes = [0; 8];
        getrandom::getrandom(&mut bytes).ok()?;
        Some(u64::from_ne_bytes(bytes))
    }
}

impl Vms {
    /// What may be done to `id` after a "guest", whose report is at `path`.
    pub(super) fn hands(self: Arc<Self>, id: &str, path: PathBuf) -> VmHands {
        VmHands {
            platform: self.platform.clone(),
            ledger: self.ledger.clone(),
            aside: self.aside.clone(),
            vms: self,
            id: id.into(),
            path,
        }
    }

    /// Why no step may follow a "guest" about this VM, if none may.
    pub(super) async fn no_steps(&self, id: &str, incarnation: u64) -> Option<NoSteps> {
        let fc = match self.vm(id).await {
            Ok(vm) if vm.incarnation == incarnation => vm.fc,
            _ => return Some(NoSteps::Now("the VM is changing")),
        };
        let (ledger, vm) = (self.ledger.clone(), id.to_string());
        let ask = move || ledger.refuses(&vm, &fc, unix_now());
        let asked = (self.aside).run(format!("steps {id}"), READ_WAIT, ask);
        match asked.await {
            Some(why) => why.map(NoSteps::Ever),
            None => Some(NoSteps::Now("its steps can't be looked up")),
        }
    }

    /// Its disk answers.
    pub(super) async fn hang_is_over(&self, id: &str) {
        let (ledger, vm) = (self.ledger.clone(), id.to_string());
        let note = move || ledger.over(&vm);
        (self.aside)
            .run(format!("steps {id}"), READ_WAIT, note)
            .await;
    }

    /// Whether it can still be asked where it was, for who has its lock: not cut off, nor switched off.
    pub(super) async fn is_where_it_was(&self, vm: &Vm) -> bool {
        self.address(vm).await.flatten().as_ref() == Some(&vm.ip)
    }

    /// `None`: it can't be read in time.
    async fn address(&self, vm: &Vm) -> Option<Option<String>> {
        let (store, id) = (vm.store.clone(), vm.id.clone());
        (self.aside)
            .run(format!("address {id}"), READ_WAIT, move || {
                address(&store, &id)
            })
            .await
    }
}

/// A limit of the cgroup's own needs no look: whoever is held back by it has used all it allows.
fn cpu(cgroup: &Path) -> Option<CpuTime> {
    let pressure = std::fs::read_to_string(cgroup.join("cpu.pressure")).ok()?;
    let some = pressure.lines().find_map(|l| l.strip_prefix("some "))?;
    let waited = some.split(' ').find_map(|w| w.strip_prefix("total="))?;
    Some(CpuTime {
        used: cpu_usage_usec(cgroup)?,
        waited: waited.parse().ok()?,
    })
}

fn device(vm: &Vm) -> Option<DeviceIo> {
    device_io::of_vm(vm.disks.copies_of(&vm.id)?, &vm.id, vm.fc.pid)
        .ok()
        .flatten()
}

#[cfg(test)]
#[path = "vms_tests.rs"]
pub(super) mod tests;
