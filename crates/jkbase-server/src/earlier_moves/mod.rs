//! Replaces the VMs that an earlier release started by ones started as all are now, and tells the operator
//! which are left. When is [`policy`]'s to say; who sleeps anyway is replaced by that
//! ([`crate::hibernate`]), and what is left at the end, or asked for by the operator, here: a last flush, a
//! stop and a start, one VM at a time. All of this goes when the last of them has gone.

pub(crate) mod policy;
mod tell;

use crate::boot::Planes;
use crate::hibernate::{Why, hibernate_project};
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::split_vm_id;
use crate::vm_launch::Launcher;
use crate::vm_lock::lock_vm;
use crate::vm_ops::{DEPLOY_WAIT, to_the_end, wake_locked};
use crate::wake::may_wake;
use jkbase_control::api::EarlierMoveError as NotMoved;
use jkbase_control::auth::timestamp;
use jkbase_control::store::Store;
use jkbase_proxy::ActivityTracker;
use policy::{Deferral, Facts, LetBe};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

const LOOK_EVERY: Duration = Duration::from_secs(60);
const TELL_EVERY: Duration = Duration::from_secs(86_400);
/// After one that was stopped and didn't start: if that is the host's fault, it would be so with the next,
/// and all would be down within the hour.
const REST: Duration = Duration::from_secs(3_600);

/// Since when this host replaces them. `None`, told loudly, if the store can't say: then none is, and it is
/// asked again.
pub(crate) fn since(store: &Store) -> Option<u64> {
    let since = store.earlier_vms_since(timestamp());
    since
        .inspect_err(|e| error!(error = %format!("{e:#}"), "since when VMs of earlier releases are replaced can't be read; none is until it can"))
        .ok()
}

/// What [`policy`] goes by for the VM `id`. What can't be read holds back this one alone.
pub(crate) fn facts(plat: &PlatformState, id: &str) -> Facts {
    Facts {
        now: timestamp(),
        since: plat.earlier_since,
        switch: plat.earlier_launch,
        deferral: match plat.store.earlier_deferral(split_vm_id(id).0) {
            Ok(None) => Deferral::None,
            Ok(Some(d)) => Deferral::Until(d.until_unix),
            Err(_) => Deferral::Unreadable,
        },
        term: plat.store.earlier_vm_term(id).unwrap_or(Some(u64::MAX)),
    }
}

/// Whether the VM `id` is of the earlier kind and mustn't be stopped for being idle.
pub(crate) fn kept_awake(plat: &PlatformState, id: &str) -> Option<LetBe> {
    let vm = plat.vms.get(id)?;
    if !plat.sleeps.is_of_earlier_kind(vm) {
        return None;
    }
    facts(plat, id).may_sleep().err()
}

/// The VM `id` was restored from a snapshot of the earlier kind and is about to be committed: one that comes
/// after the others' end has a term, written down first, so that no restart gives it another.
pub(crate) fn restored(plat: &PlatformState, id: &str) {
    let Some(until) = policy::late_term(timestamp(), plat.earlier_since) else {
        return;
    };
    match plat.store.set_earlier_vm_term(id, until) {
        Ok(()) => {
            info!(project = %id, until, "a VM of an earlier release was restored late; it is replaced then")
        }
        // So it is replaced right away. Its files are written out first, as always.
        Err(e) => {
            error!(project = %id, error = %format!("{e:#}"), "its term can't be written down")
        }
    }
}

type Held = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Copy, PartialEq)]
enum By {
    /// Its time is over.
    End,
    Operator,
}

#[derive(Clone)]
pub(crate) struct Mover {
    planes: Planes,
    activity: ActivityTracker,
    /// [`crate::keep_warm::held_awake`].
    held: Held,
    /// Whoever moves one.
    one: Arc<Mutex<()>>,
}

/// What a look remembers for the next.
#[derive(Default)]
struct Seen {
    told: Option<Instant>,
    unreadable: HashSet<String>,
    rest_until: Option<Instant>,
}

/// Once all VMs the last server left are adopted.
pub(crate) fn start(planes: &Planes, activity: &ActivityTracker, held: Held) -> Mover {
    let mover = Mover {
        planes: planes.clone(),
        activity: activity.clone(),
        held,
        one: Arc::default(),
    };
    let looks = mover.clone();
    tokio::spawn(async move {
        let mut seen = Seen::default();
        loop {
            looks.look(&mut seen).await;
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
    mover
}

impl Mover {
    async fn look(&self, seen: &mut Seen) {
        let store = {
            let mut plat = self.planes.platform.lock().await;
            if plat.earlier_since.is_none() {
                plat.earlier_since = since(&plat.store);
            }
            // Under the lock, as a term is written with its VM's commit.
            let gone =
                |id: &str| matches!(plat.vm_states.get(id), None | Some(VmLifecycle::Hibernated));
            if let Err(e) = plat.store.keep_earlier_vm_terms(|id| !gone(id)) {
                warn!(error = %format!("{e:#}"), "the terms of VMs that are gone stay");
            }
            plat.store.clone()
        };
        if let Err(e) = end_deferrals(&store, &mut seen.unreadable) {
            error!(error = %format!("{e:#}"), "the deferrals can't be listed");
        }
        if seen.told.is_none_or(|at| at.elapsed() >= TELL_EVERY) {
            self.tell().await;
            seen.told = Some(Instant::now());
        }
        if seen.rest_until.is_none_or(|until| Instant::now() >= until) {
            seen.rest_until = None;
            self.move_all().await.unwrap_or_else(|e| {
                error!(error = %e, rest = ?REST, "a VM of an earlier release was stopped, but its replacement didn't start; the others wait");
                seen.rest_until = Some(Instant::now() + REST);
            });
        }
    }

    /// Replace all whose time is over. An error: one is down now.
    async fn move_all(&self) -> Result<(), String> {
        let mut over: Vec<String> = {
            let plat = self.planes.platform.lock().await;
            let earlier = plat.vms.iter().filter(|(id, vm)| {
                plat.sleeps.is_of_earlier_kind(vm) && facts(&plat, id).must_move()
            });
            earlier.map(|(id, _)| id.clone()).collect()
        };
        over.sort();
        for id in over {
            match self.replace(&id, By::End).await {
                Ok(()) => {}
                Err(NotMoved::Refused(why)) => {
                    warn!(project = %id, why, "a VM of an earlier release isn't replaced yet, though its time is over")
                }
                Err(NotMoved::Failed(e)) => return Err(format!("{id}: {e}")),
            }
        }
        Ok(())
    }

    /// Replace the VM `id`, to the end whoever asked. [`NotMoved::Refused`]: nothing was done.
    async fn replace(&self, id: &str, by: By) -> Result<(), NotMoved> {
        let (mover, id) = (self.clone(), id.to_string());
        let done = to_the_end(async move { Ok(mover.replace_one(&id, by).await) }).await;
        done.unwrap_or_else(|e| Err(NotMoved::Failed(format!("{e:#}"))))
    }

    async fn replace_one(&self, id: &str, by: By) -> Result<(), NotMoved> {
        let _one = self.one.lock().await;
        let platform = &self.planes.platform;
        // Before it queues, as that calls off a sleep that would do the same.
        let launcher = {
            let plat = platform.lock().await;
            may_replace(&plat, id, by)?;
            Launcher::of(&plat)
        };
        // Or it would be stopped for a next one that no launch here can make.
        if let Err(e) = launcher.can_launch(split_vm_id(id).1).await {
            return Err(NotMoved::Refused(format!(
                "this host can't start the next one: {e:#}"
            )));
        }
        let vm = match by {
            By::End => platform.lock().await.vm_locks.try_lock(id),
            By::Operator => lock_vm(platform, id, DEPLOY_WAIT).await,
        };
        let Some(vm) = vm else {
            return Err(NotMoved::Refused("it is busy; try again".into()));
        };
        let generation = may_replace(&*platform.lock().await, id, by)?;
        let asked = by == By::Operator;
        warn!(project = %id, asked, "replacing a VM of an earlier release: it is flushed, stopped and started again");
        let (routing, shipper) = (&self.planes.routing, &self.planes.shipper);
        let why = match by {
            By::End => Why::Replaced,
            By::Operator => Why::MustStop,
        };
        hibernate_project(&vm, platform, routing, shipper, why).await;
        if platform.lock().await.vms.contains_key(id) {
            return Err(NotMoved::Refused(
                "it runs on: deferred meanwhile, or the server is stopping".into(),
            ));
        }
        // Nobody has used the next one yet.
        self.activity.write().await.remove(id);
        let woken = wake_locked(self.planes.clone(), vm, Some(generation)).await;
        woken.map_err(|e| NotMoved::Failed(format!("stopped, but not started again: {e:?}")))?;
        info!(project = %id, "the VM of an earlier release is replaced");
        Ok(())
    }
}

/// The incarnation of its project, if the VM `id` may be replaced now.
fn may_replace(plat: &PlatformState, id: &str, by: By) -> Result<String, NotMoved> {
    let no = |why: &str| Err(NotMoved::Refused(why.into()));
    let project = split_vm_id(id).0;
    let vm = match (plat.vms.get(id), plat.vm_states.get(id)) {
        (Some(vm), Some(VmLifecycle::Running)) => vm,
        (_, Some(VmLifecycle::Hibernating | VmLifecycle::Waking)) => {
            return no("it is starting or stopping; try again");
        }
        _ => return no("no such VM runs"),
    };
    if !plat.sleeps.is_of_earlier_kind(vm) {
        return no("it wasn't started by an earlier release");
    }
    if plat.closing {
        return no("the server is stopping");
    }
    if plat.deploying.contains(project) {
        return no("its project is being deployed");
    }
    let facts = facts(plat, id);
    facts
        .may_move()
        .map_err(|why| NotMoved::Refused(why.to_string()))?;
    if by == By::End && !facts.must_move() {
        return no("its time isn't over any more");
    }
    // Or it would be stopped, and then not started.
    may_wake(plat, id).map_err(|e| NotMoved::Refused(format!("it couldn't start again: {e:?}")))?;
    match plat.store.project_generation(project) {
        Ok(Some(generation)) => Ok(generation),
        Ok(None) => no("its project is deleted"),
        Err(e) => no(&format!("its project can't be read ({e:#})")),
    }
}

/// Take those away that are over, and tell, once each, which can't be read.
fn end_deferrals(store: &Store, unreadable: &mut HashSet<String>) -> anyhow::Result<()> {
    let now = timestamp();
    let projects = store.earlier_deferred_projects()?;
    unreadable.retain(|id| projects.contains(id));
    for id in projects {
        match store.earlier_deferral(&id) {
            Err(e) => {
                if unreadable.insert(id.clone()) {
                    error!(project = %id, error = %format!("{e:#}"), "its deferral can't be read: its VMs of an earlier release stay until it is cleared or set anew");
                }
                continue;
            }
            Ok(Some(d)) if d.until_unix <= now => {
                if store.end_earlier_deferral(&id, now)? {
                    info!(project = %id, "the deferral ended: its VMs of an earlier release are replaced like all");
                }
            }
            Ok(_) => {}
        }
        unreadable.remove(&id);
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
