//! VMs that are falling asleep and can still be kept awake.
//!
//! A sleep is slow where the disks are busy, and the VM is paused for all of it. So until its
//! snapshot is whole and on the disk, whoever wants the VM (a request, a deploy, a teardown, the
//! server's end) calls the sleep off, and the same VM goes on where it stopped. A snapshot that
//! fails ends the same way.
//!
//! The sleep holds the VM's lock to its end, so whoever wants the VM calls the sleep off BEFORE
//! queueing for it: [`crate::vm_lock::lock_vm`] does both. [`Sleeps`] is part of the platform state,
//! so what is said here is said under the platform lock, and never waits for a VM's.
//!
//! The VM and its snapshot never both go on: a sleep that was called off or failed records no
//! snapshot, and one that wasn't resumes no VM.

use crate::agent_client::resync_clock_agent;
use crate::disk_moves::{LEAVING, doubt, may_move};
use crate::disk_sleep::Sleeper;
use crate::handoff::{self, HandoffRecord};
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::route_hosts;
use crate::vm_identity;
use crate::vm_launch::Kind;
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, bail};
use jkbase_common::vm_paths;
use jkbase_orch::vm::VmInstance;
use jkbase_orch::vm::snapshot::{ByFirecracker, Hung, Room, WriteFailed};
use jkbase_substrate::SubstrateError;
use jkbase_substrate::disk_copy::Doubt;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[path = "sleeps_writing.rs"]
mod writing;
pub(crate) use writing::{Writer, Writing};

/// How long a snapshot may take to get to the disk before the VM is let run on, to sleep later.
const COPY_LIMIT: Duration = Duration::from_secs(600);
/// The same for its memory to be read in beforehand.
const READ_IN_LIMIT: Duration = Duration::from_secs(300);
/// How long the server's end waits for the VMs to be up again.
const END_WAIT: Duration = Duration::from_secs(3);

/// How long the pause, the snapshot, its copy and the resume may still take, all of them together,
/// once somebody waits. Firecracker's part can't be interrupted, and the copy of a VM that must stop
/// isn't called off, so then the VM is stopped, to boot afresh if it may. That gains nothing if
/// Firecracker is stuck in one long flush, which a kill has to wait for too, but it ends a long row
/// of writes. Well within what a visitor waits ([`crate::vm_ops`]).
pub(crate) const GRACE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 15 });

/// What a sleep in progress hears from outside.
#[derive(Clone, Default)]
pub(crate) struct Calls {
    /// The VM is wanted.
    off: CancellationToken,
    /// Somebody waits for the sleep's end, whichever it is.
    hurry: CancellationToken,
    /// Since when.
    waiting: Arc<OnceLock<Instant>>,
}

impl Calls {
    fn hurry(&self) {
        self.waiting.get_or_init(Instant::now);
        self.hurry.cancel();
    }

    /// Until the VM is wanted.
    pub(crate) async fn wanted(&self) {
        self.off.cancelled().await;
    }

    fn check(&self) -> Result<()> {
        if self.off.is_cancelled() {
            bail!("wanted again");
        }
        Ok(())
    }

    /// `step` of the sleep, given up [`GRACE`] after somebody began to wait.
    async fn within_grace<T>(&self, step: impl Future<Output = Result<T>>) -> Result<T> {
        let too_long = async {
            self.hurry.cancelled().await;
            let since = *self.waiting.get_or_init(Instant::now);
            tokio::time::sleep_until(since + GRACE).await;
        };
        tokio::select! {
            biased;
            r = step => r,
            () = too_long => Err(Hung("the sleep takes long, and somebody waits".into()).into()),
        }
    }
}

struct Going {
    calls: Calls,
    /// Somebody wants it stopped by now: it no longer gets up, whatever happens.
    must_stop: bool,
}

/// Where the room in host RAM for a snapshot comes from.
#[derive(Clone, Copy, Default)]
pub(crate) struct Rooms {
    /// Instead of the host's: whether there is any.
    #[cfg(test)]
    in_test: Option<bool>,
}

impl Rooms {
    /// Room for the snapshot of a VM with `mem_mib`, if there is.
    fn reserve(self, mem_mib: u32) -> Option<Room> {
        #[cfg(test)]
        if let Some(room) = self.in_test {
            return room.then(Room::unchecked);
        }
        Room::reserve(mem_mib)
    }
}

/// The sleeps in progress that can be called off.
#[derive(Default)]
pub(crate) struct Sleeps {
    going: HashMap<String, Going>,
    closed: bool,
    /// Also of the VMs that must stop, whose sleep can't be called off and isn't in `going`.
    pub(crate) writing: Writing,
    pub(crate) rooms: Rooms,
    /// Instead of the VM's own: whether it is of the earlier kind. What stands in for a Firecracker can't
    /// say.
    #[cfg(test)]
    pub(crate) earlier_in_test: Option<bool>,
    /// Instead of the disk's own: the copy every sleep finds on it.
    #[cfg(test)]
    pub(crate) copied_in_test: Option<Arc<dyn crate::disk_sleep::Copied>>,
}

impl Sleeps {
    /// `None` once the server is ending.
    pub(crate) fn begin(&mut self, id: &str) -> Option<Calls> {
        if self.closed {
            return None;
        }
        let calls = Calls::default();
        let going = Going {
            calls: calls.clone(),
            must_stop: false,
        };
        self.going.insert(id.to_string(), going);
        Some(calls)
    }

    pub(crate) fn end(&mut self, id: &str) {
        self.going.remove(id);
    }

    /// Whether `vm` is one that an earlier release started, or that was started as it did.
    pub(crate) fn is_of_earlier_kind(&self, vm: &VmInstance) -> bool {
        #[cfg(test)]
        if let Some(earlier) = self.earlier_in_test {
            return earlier;
        }
        Kind::of(vm) == Kind::Earlier
    }

    /// The VM `id` is wanted. Nothing happens if it isn't falling asleep, or no longer has a choice.
    pub(crate) fn call_off(&self, id: &str) {
        if let Some(going) = self.going.get(id)
            && !going.must_stop
        {
            going.calls.off.cancel();
            going.calls.hurry();
        }
    }

    /// The VM `id`, if it is falling asleep, must not run on: over quota, say. Whether it is.
    pub(crate) fn must_stop(&mut self, id: &str) -> bool {
        let Some(going) = self.going.get_mut(id) else {
            return false;
        };
        going.must_stop = true;
        going.calls.hurry();
        true
    }

    pub(crate) fn may_run_on(&self, id: &str) -> bool {
        self.going.get(id).is_some_and(|g| !g.must_stop)
    }
}

/// Call every sleep off, let none begin, and wait a little for the VMs to be up.
pub(crate) async fn end_all(platform: &Mutex<PlatformState>) {
    {
        let mut plat = platform.lock().await;
        plat.sleeps.closed = true;
        plat.sleeps
            .going
            .keys()
            .for_each(|id| plat.sleeps.call_off(id));
    }
    let asked = Instant::now();
    while !platform.lock().await.sleeps.going.is_empty() {
        if asked.elapsed() >= END_WAIT {
            warn!("a VM is still falling asleep; it cold-boots after the restart");
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Run `work` on a thread of its own: unlike tokio's, the server's end doesn't wait for it.
pub(crate) fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<oneshot::Receiver<T>> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("vm-sleep".into())
        .spawn(move || {
            let _ = tx.send(work());
        })?;
    Ok(rx)
}

/// Tells a thread to stop once nobody waits for it.
pub(crate) struct StopOnDrop(Arc<AtomicBool>);

impl StopOnDrop {
    pub(crate) fn new() -> (Self, Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        (StopOnDrop(stop.clone()), stop)
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Have all of the running VM's memory in RAM and its writes on the disk, so that the pause that
/// follows is short. Whether to go on and put it to sleep: not if the disk is so slow that this
/// wasn't done in time, or that an earlier try still isn't. Only for an idle VM: one that must stop
/// is stopped without asking here.
pub(crate) async fn ready_to_sleep(platform: &Mutex<PlatformState>, id: &str) -> bool {
    let (reader, doubt) = {
        let plat = platform.lock().await;
        let vm = plat.vms.get(id);
        // Only a disk that can be copied ever leaves its device.
        let fc = vm.filter(|_| plat.data_disk.copies_of(id).is_some());
        let fc = fc.and_then(|vm| vm.process());
        (
            vm.and_then(|vm| vm.memory_reader()),
            fc.map(|fc| doubt(fc.pid, fc.starttime)),
        )
    };
    let Some(reader) = reader else {
        return true;
    };
    let (_guard, stop) = StopOnDrop::new();
    let done = match off_runtime(move || {
        let read = reader.read_in(&stop);
        let stop = || stop.load(Ordering::Relaxed) || LEAVING.load(Ordering::SeqCst);
        match flush(doubt.as_ref(), &|| reader.flush_drives(&stop))? {
            true => read.map(|()| true),
            false => Ok(false),
        }
    }) {
        Ok(work) => timeout(READ_IN_LIMIT, work).await,
        Err(e) => Ok(Ok(Err(e))),
    };
    match done {
        Err(_) => {
            warn!(project = %id, "readying the VM for its sleep takes too long; it sleeps later");
            return false;
        }
        Ok(Ok(Ok(true))) => {}
        Ok(Ok(Ok(false))) => {
            warn!(project = %id, "an earlier try still writes its disk out, or the server goes down; it sleeps later");
            return false;
        }
        // It only makes the pause longer.
        Ok(Ok(Err(e))) => {
            warn!(project = %id, error = format!("{e:#}"), "couldn't ready the VM for its sleep")
        }
        Ok(Err(_)) => warn!(project = %id, "couldn't ready the VM for its sleep"),
    }
    true
}

/// Have `drives` write out the VM's pages. A write that failed is known to nobody but the guest's
/// Firecracker from then on, so it bars the VM's disk from ever changing its device, as any push does.
/// `false` if the VM isn't to sleep now: another push goes on, or the server is about to exit.
fn flush(doubt: Option<&Doubt>, drives: &dyn Fn() -> Result<()>) -> Result<bool> {
    let Some(doubt) = doubt else {
        return drives().map(|()| true);
    };
    // A planned exit waits for this one's end, so that no mark is left of it.
    let Ok(_going) = may_move() else {
        return Ok(false);
    };
    let failed = |r: &Result<()>| match r {
        Err(e) if e.is::<WriteFailed>() => Err(std::io::Error::other(format!("{e:#}"))),
        // Whatever else went wrong: no write is known to be lost.
        _ => Ok(true),
    };
    let mut flushed = None;
    let marked = doubt.marked(|| failed(flushed.insert(drives())));
    match (flushed, marked) {
        (Some(flushed), marked) => flushed.and(marked.map_err(Into::into))?,
        (None, Err(SubstrateError::PushGoesOn)) => return Ok(false),
        // It is in doubt already and stays so, or there can be no mark now. A sleep needs the flush
        // all the same, or its pause gets long.
        (None, _) => {
            let flushed = drives();
            if failed(&flushed).is_err()
                && let Err(e @ (SubstrateError::Io(_) | SubstrateError::PushGoesOn)) =
                    doubt.marked(|| failed(&flushed))
            {
                warn!(error = %e, "a lost write can't be noted, so a later copy may hide it from its guest");
            }
            flushed?;
        }
    }
    Ok(!LEAVING.load(Ordering::SeqCst))
}

/// Pause `vm` and put its snapshot into `dir`, whole and flushed. In between, `disk` leaves the live
/// device of a copy: the snapshot names the drive's path of that moment. The VM stays as it is: paused, or
/// after an error, also when it was called off, perhaps still running. The error [`Hung`] means that
/// it isn't to be resumed, only stopped.
///
/// RAM for it, as much as a guest of `mem_mib` takes, is asked of `rooms` only when Firecracker is about to
/// write: the pause and the disk may take long, and nobody else could have it meanwhile.
///
/// `writer` is kept until nobody here writes any more, however this ends. Firecracker may still write
/// into `dir` after an error: the caller keeps one until the VM is resumed or dead.
///
/// Returns what the VM's end still has to look at, if Firecracker wrote the snapshot to the disk itself.
pub(crate) async fn take_snapshot(
    vm: &VmInstance,
    dir: &Path,
    (rooms, mem_mib): (Rooms, u32),
    calls: &Calls,
    disk: Option<&Sleeper>,
    writer: Writer,
) -> Result<Option<ByFirecracker>> {
    calls.check()?;
    tokio::fs::create_dir_all(dir).await?;
    let staged = calls
        .within_grace(async {
            vm.pause().await?;
            // That may have taken long, and so may the next step.
            calls.check()?;
            if let Some(disk) = disk {
                disk.switch(vm, calls).await?;
                calls.check()?;
            }
            let in_ram = vm.takes_ram_snapshot();
            let room = in_ram.then(|| rooms.reserve(mem_mib)).flatten();
            let Some(room) = room else {
                // A mail VM's jail never has RAM for it.
                if in_ram || vm_identity::split_vm_id(&vm.id).1 != vm_identity::VmRole::Mail {
                    warn!(project = %vm.id, in_ram, "no free memory to snapshot into; writing to the disk");
                }
                return vm.snapshot_into_dir(dir).await.map(Err);
            };
            vm.snapshot_into_ram(room).await.map(Ok)
        })
        .await?;
    calls.check()?;
    let staged = match staged {
        Ok(staged) => staged,
        Err(on_disk) => return Ok(Some(on_disk)),
    };
    let (_guard, stop) = StopOnDrop::new();
    let to = dir.to_path_buf();
    let copy = off_runtime(move || {
        let r = staged.copy_to(&to, &stop);
        if r.is_err() {
            // By now perhaps nobody waits for this.
            let _ = std::fs::remove_dir_all(&to);
        }
        drop(writer);
        r
    })?;
    let copied = async {
        let r = timeout(COPY_LIMIT, copy).await;
        r.context("the disk is too slow")?
            .context("the copy died")?
    };
    tokio::select! {
        biased;
        () = calls.off.cancelled() => bail!("wanted again"),
        r = calls.within_grace(copied) => r.map(|()| None),
    }
}

/// The way back from a sleep that didn't happen.
pub(crate) struct GetUp<'a> {
    /// Its lock.
    pub(crate) vm: &'a VmGuard,
    pub(crate) platform: &'a Mutex<PlatformState>,
    pub(crate) routing: &'a jkbase_proxy::RoutingTable,
    /// The VM's, from when its sleep began.
    pub(crate) incarnation: u64,
    /// Its re-adoption record from before, if it had one.
    pub(crate) record: Option<HandoffRecord>,
    pub(crate) agent_ip: &'a str,
    /// The project's, from when its sleep began.
    pub(crate) generation: Option<String>,
    pub(crate) calls: &'a Calls,
    /// The copy of its disk, if there is one.
    pub(crate) disk: Option<&'a Sleeper>,
}

impl GetUp<'_> {
    /// Let `vm`, paused or not, run on. An error means that it can't run on: the caller stops it.
    pub(crate) async fn resume(&self, vm: &VmInstance) -> Result<()> {
        // Fenced, its disk may be another host's by now: it must not run on.
        if !self.may_run(&*self.platform.lock().await) {
            bail!("the VM was fenced, or must stop");
        }
        // First of all: its first write would pass the copy's view by.
        if let Some(disk) = self.disk {
            self.calls.within_grace(disk.before_it_runs()).await?;
        }
        // Not under the platform lock, as Firecracker first does what I/O the guest left it. Nobody
        // takes the VM's place meanwhile: we hold its lock. One that must stop by now, or is fenced,
        // does so in `run_on`.
        self.calls.within_grace(vm.resume()).await?;
        // Its wall clock stood still.
        resync_clock_agent(self.agent_ip).await;
        Ok(())
    }

    /// Make the resumed `vm` the id's Running VM again. Given back if it was fenced meanwhile
    /// or must stop: the caller stops it.
    pub(crate) async fn run_on(&self, vm: VmInstance) -> std::result::Result<(), VmInstance> {
        let id = self.vm.id();
        let mut plat = self.platform.lock().await;
        if !self.may_run(&plat) {
            return Err(vm);
        }
        if let Some(record) = &self.record
            && let Err(e) = handoff::write(&vm_paths::run(&plat.data_dir, id), id, record)
        {
            warn!(project = %id, error = %e, "no re-adoption record; the VM cold-boots on the next restart");
        }
        plat.fc_stopping.remove(id);
        plat.vms.insert(id.to_string(), vm);
        plat.vm_states.insert(id.to_string(), VmLifecycle::Running);
        // Its sleep is over in the same breath: whoever says now that it must stop is told that it is
        // busy, not that it is falling asleep.
        plat.sleeps.end(id);
        // The domain map kept its hosts. A project deleted meanwhile gets no routes: its teardown is
        // next in the queue.
        if vm_identity::proxy_routed(vm_identity::split_vm_id(id).1) {
            let (generation, mut table) = (self.generation.as_deref(), self.routing.write().await);
            if let Err(e) = route_hosts(&plat, &mut table, id, generation, self.agent_ip) {
                warn!(project = %id, error = %e, "kept awake, but not routed");
            }
        }
        Ok(())
    }

    fn may_run(&self, plat: &PlatformState) -> bool {
        plat.vm_incarnations
            .is_current(self.vm.id(), self.incarnation)
            && plat.sleeps.may_run_on(self.vm.id())
    }
}

#[cfg(test)]
#[path = "sleeps_tests.rs"]
mod tests;
