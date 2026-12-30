//! The loop that makes what runs match what the store says of each project's mailboxes: first boot
//! and retries, a larger disk, other facts, and the end of a plane that is off, revoked, deleted
//! or replaced; and a VM that died or hangs, be it only on its disk, is started again. One step at a
//! time per project; the projects don't wait for each other, and an end never waits for a boot.
//!
//! **The order of an end:** the state changes first (in the store, by whoever ends it), then the
//! client sessions are cut, the VM is proven dead, what belongs to it is removed, and only then is
//! the store told, which frees its memory and the project's name.

use super::after_restore::{self, AfterRestore, ByVm};
use super::boot::{self, Platform};
use super::pace::{Pace, Try};
use super::reconcile::Tcp;
use super::room::Room;
use super::versions::{Guest, Versions};
use super::watch::{self, Seen};
use super::{available, forward, places, restored, stop, upgrade};
use crate::boot::Planes;
use crate::cli::Args;
use crate::disk_health::left::{StillHung, last_look};
use crate::layer_plan::{self, SourceOffer};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle, unix_now};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result};
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, Store, UpgradeStep};
use jkbase_proxy::DomainMap;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, error, info, warn};

const EVERY: Duration = Duration::from_secs(5);
/// How often the log says that a restore keeps a mail VM down.
const HOLD_TOLD_EVERY: Duration = Duration::from_secs(3600);
/// Cold boots at once, on the whole host; and as many ends beside them. A boot may take minutes,
/// as long as its guest likes.
const AT_ONCE: usize = 2;

pub(crate) struct Keeper {
    pub(super) platform: Arc<Mutex<PlatformState>>,
    pub(super) routing: jkbase_proxy::RoutingTable,
    pub(super) domains: DomainMap,
    pub(super) shipper: Arc<LogShipper>,
    pub(super) sessions: Arc<MailSessions>,
    pub(super) about: Platform,
    pub(super) room: Arc<Room>,
    pub(super) versions: Arc<dyn Versions>,
    pub(super) after_restore: Arc<dyn AfterRestore>,
    notes: SyncMutex<Notes>,
    /// Held from the last look at what the operator said of a restore until that is through, and while
    /// the operator says it: so what is on record as asked for is carried out.
    pub(super) restore_ends: Mutex<()>,
    pub(super) boots: Semaphore,
    pub(super) ends: Semaphore,
    /// The store has no more than one begin; its copy may take long, and no boot waits for it.
    upgrades: Semaphore,
}

#[derive(Default)]
struct Notes {
    /// Projects at a step.
    busy: HashSet<String>,
    /// Projects whose parked letters are cleared, beside their steps.
    clearing: HashSet<String>,
    pace: Pace,
    /// Planes whose image has the facts of this server, and what of a restore was in them.
    facts_seen: HashMap<String, RestoreFacts>,
    /// Of each plane kept down by a restore: which one was told, and when.
    holds_told: HashMap<String, (Hold, Instant)>,
}

/// What the log says of a plane that a restore keeps down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hold {
    /// The restore of then, by its name.
    Lasts(u64),
    /// Its steps have failed for too long.
    TooLong(u64),
    CantTell,
}

/// What the facts say of a restore: when it was, and whether its hold lasts. All of them that changes
/// while this server runs.
type RestoreFacts = (Option<u64>, bool);

/// What a project needs next.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Nothing,
    /// Remove what its deleted planes left.
    Remove,
    /// Prove its VM dead and give the memory back.
    Stop,
    /// Its upgrade was begun: from the first step to the last, here.
    Upgrade,
    /// Whoever drove its upgrade is gone: put the version of before back, before anything else.
    Undo,
    Boot,
    /// It failed: back to `starting`.
    Retry,
    /// Down and up again, for a larger disk.
    Grow,
    /// Down and up again, for other facts.
    Tell,
    /// It sleeps, and its disk is gone: `failed`, for no start can help.
    Lost,
    /// It should be running and isn't: down for good, then an ordinary boot.
    Revive,
}

/// What of a running plane isn't as it should be.
#[derive(Clone, Copy, Default)]
struct Differs {
    dead: bool,
    /// By the disk check, which has done for it what it can.
    disk_hangs: bool,
    /// Never of one that runs: what it has open is the last there is of the mail.
    disk_lost: bool,
    disk_grows: bool,
    facts: bool,
}

fn just_begun(plane: &MailboxPlane) -> bool {
    let step = plane.upgrade.as_ref().map(|u| u.step);
    step == Some(UpgradeStep::Asked)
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
        PlaneState::Off | PlaneState::Revoked => {
            // Its memory is given back only by the step below, so held means not yet done.
            if plane.vm_recorded && plane.reserved_mem_mib > 0 {
                Next::Stop
            } else if upgrade::to_undo(plane) {
                Next::Undo
            } else {
                Next::Nothing
            }
        }
        // Before any start: the disk may be the new version's.
        _ if upgrade::to_undo(plane) => Next::Undo,
        PlaneState::Starting => Next::Boot,
        PlaneState::Failed => Next::Retry,
        PlaneState::On if differs.dead || differs.disk_hangs => Next::Revive,
        PlaneState::On if differs.disk_lost => Next::Lost,
        // Before the disk, whose room may never come: it can be what ends a restore's hold.
        PlaneState::On if differs.facts => Next::Tell,
        PlaneState::On if differs.disk_grows => Next::Grow,
        PlaneState::Upgrading if just_begun(plane) => Next::Upgrade,
        // A newer version's state isn't ours.
        PlaneState::On | PlaneState::Upgrading | PlaneState::Unknown => Next::Nothing,
    }
}

impl Keeper {
    /// What an operation on a VM needs.
    pub(super) fn planes(&self) -> Planes {
        Planes {
            platform: self.platform.clone(),
            routing: self.routing.clone(),
            domains: self.domains.clone(),
            shipper: self.shipper.clone(),
        }
    }

    pub(crate) fn new(planes: &Planes, sessions: Arc<MailSessions>, args: &Args) -> Arc<Self> {
        Arc::new(Self {
            platform: planes.platform.clone(),
            routing: planes.routing.clone(),
            domains: planes.domains.clone(),
            shipper: planes.shipper.clone(),
            sessions,
            about: Platform {
                domain: args.domain.clone(),
                source: SourceOffer::new(
                    args.mail_source_url.as_deref(),
                    args.mail_source_template.clone(),
                    args.mail_unpublished_source.clone(),
                    args.mail_source_on_request.clone(),
                ),
            },
            room: Arc::default(),
            versions: Arc::new(Guest(Tcp)),
            after_restore: Arc::new(ByVm(Tcp)),
            notes: SyncMutex::default(),
            restore_ends: Mutex::default(),
            boots: Semaphore::new(AT_ONCE),
            ends: Semaphore::new(AT_ONCE),
            upgrades: Semaphore::new(1),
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
            room: Arc::default(),
            versions: Arc::new(Guest(Tcp)),
            after_restore: Arc::new(ByVm(Tcp)),
            notes: SyncMutex::default(),
            restore_ends: Mutex::default(),
            boots: Semaphore::new(AT_ONCE),
            ends: Semaphore::new(AT_ONCE),
            upgrades: Semaphore::new(1),
        })
    }

    pub(super) async fn store_and_dir(&self) -> (Store, std::path::PathBuf) {
        let plat = self.platform.lock().await;
        (plat.store.clone(), plat.data_dir.clone())
    }

    pub(super) fn pace<T>(&self, ask: impl FnOnce(&mut Pace) -> T) -> T {
        ask(&mut self.notes.lock().unwrap().pace)
    }

    /// Whether it is time to say `hold` of the plane `mbx_id` again.
    pub(super) fn tell_hold(&self, mbx_id: &str, hold: Hold) -> bool {
        let mut notes = self.notes.lock().unwrap();
        let told = notes.holds_told.get(mbx_id);
        if told.is_some_and(|(of, when)| *of == hold && when.elapsed() < HOLD_TOLD_EVERY) {
            return false;
        }
        notes
            .holds_told
            .insert(mbx_id.into(), (hold, Instant::now()));
        true
    }

    /// Whether the image says something else than this server would. Asked until it doesn't, then
    /// not again before the plane's restore says something else. What can't be read is no answer: what
    /// runs is left as it is, and it is asked again later.
    fn facts_differ(&self, store: &Store, data_dir: &Path, plane: &MailboxPlane) -> bool {
        let id = &plane.mbx_id;
        let restore = plane.restore.as_ref();
        let now: RestoreFacts = (restore.map(|r| r.restored_at), plane.in_restore());
        {
            let notes = self.notes.lock().unwrap();
            if notes.facts_seen.get(id) == Some(&now) || !notes.pace.may(id, Try::Facts) {
                return false;
            }
        }
        let image = vm_paths::metadata_image(data_dir, &vm_id(&plane.project_id, VmRole::Mail));
        let is = layer_plan::mail_facts_of(&image);
        let should = || {
            let plan = layer_plan::mail_plan_of(&image)?.context("no image")?;
            let kept = is.as_ref().ok().and_then(|f| f.as_ref());
            self.about.facts(store, plane, &plan, kept)
        };
        let should = should();
        match (is, should) {
            (Ok(Some(is)), Ok(should)) if is != should => true,
            (Ok(Some(_)), Ok(_)) => {
                let mut notes = self.notes.lock().unwrap();
                notes.facts_seen.insert(id.clone(), now);
                false
            }
            (Ok(None), _) | (Err(_), _) | (_, Err(_)) => {
                warn!(project = %plane.project_id, "mail VM's facts can't be compared; left as they are for now");
                self.pace(|p| p.tried(id, Try::Facts));
                false
            }
        }
    }

    /// Whether the VM of `plane`, which is `on`, is to be started again: it died, hasn't answered for too
    /// long, or hangs on its disk.
    async fn to_revive(&self, plane: &MailboxPlane) -> Option<Differs> {
        let id = vm_id(&plane.project_id, VmRole::Mail);
        let seen = watch::look(&self.platform, &id).await;
        let disk_hangs = seen == Seen::DiskHangs;
        let dead = self.pace(|p| match seen {
            Seen::Dead => true,
            Seen::Silent => p.silent(&plane.mbx_id),
            // Its answers make up for nothing.
            Seen::DiskHangs => {
                p.rests(&plane.mbx_id);
                false
            }
            Seen::Answers => {
                p.answered(&plane.mbx_id);
                false
            }
            Seen::Rests => {
                p.rests(&plane.mbx_id);
                false
            }
        });
        (dead || disk_hangs).then_some(Differs {
            dead,
            disk_hangs,
            ..Differs::default()
        })
    }

    async fn differs(
        &self,
        store: &Store,
        data_dir: &Path,
        plane: &MailboxPlane,
    ) -> Result<Differs> {
        if plane.state != PlaneState::On {
            return Ok(Differs::default());
        }
        if let Some(differs) = self.to_revive(plane).await {
            return Ok(differs);
        }
        let wanted = store.mail_disk_mib(&plane.project_id)?;
        let has = places::disk_mib(data_dir, &plane.project_id)?;
        let sleeps = {
            let id = vm_id(&plane.project_id, VmRole::Mail);
            let plat = self.platform.lock().await;
            matches!(
                plat.vm_states.get(&id),
                None | Some(VmLifecycle::Hibernated)
            )
        };
        Ok(Differs {
            dead: false,
            disk_hangs: false,
            disk_lost: sleeps && has.is_none(),
            disk_grows: has.is_some_and(|has| wanted > has),
            facts: self.facts_differ(store, data_dir, plane),
        })
    }

    /// One step for `project`; `Err` = try again later. One that may not be taken yet, or finds no
    /// slot free, is left to a later round, which asks the store again.
    async fn step(&self, project: &str) -> Result<()> {
        let (store, data_dir) = self.store_and_dir().await;
        let left = store.mail_vms_to_remove()?;
        let has_left = left.iter().any(|l| l.project_id == project);
        let plane = match has_left {
            true => None,
            false => store.mailbox_plane(project)?,
        };
        let held = plane.as_ref().filter(|p| {
            !matches!(
                p.state,
                PlaneState::Off | PlaneState::Revoked | PlaneState::Unknown
            )
        });
        if let Some(plane) = held
            && restored::look(self, plane).await?
        {
            return Ok(());
        }
        if let Some(plane) = &plane
            && let Err(e) = upgrade::expire(&store, &data_dir, plane, unix_now()).await
        {
            // It takes room, and holds up nothing.
            warn!(%project, error = %format!("{e:#}"), "the disk kept from an upgrade can't be deleted");
        }
        let differs = match &plane {
            Some(p) => self.differs(&store, &data_dir, p).await?,
            None => Differs::default(),
        };
        let id = vm_id(project, VmRole::Mail);
        let next = next(has_left, plane.as_ref(), differs);
        let mbx_id = plane.as_ref().map_or("", |p| &p.mbx_id);
        let (slots, may) = match next {
            Next::Nothing => return Ok(()),
            Next::Remove | Next::Stop | Next::Undo | Next::Revive => {
                (&self.ends, self.pace(|p| p.may_end(project)))
            }
            Next::Upgrade => (&self.upgrades, self.pace(|p| p.may_end(project))),
            Next::Lost => (&self.ends, true),
            Next::Boot | Next::Retry => (&self.boots, self.pace(|p| p.may(mbx_id, Try::Boot))),
            Next::Grow => (&self.boots, self.pace(|p| p.may(mbx_id, Try::Grow))),
            Next::Tell => (&self.boots, self.pace(|p| p.may(mbx_id, Try::Facts))),
        };
        if !may {
            return Ok(());
        }
        // It takes seconds, so before it gets one of the few places; and it is the only one until the next
        // check, so not if there is none to get.
        if differs.disk_hangs && slots.available_permits() == 0 {
            return Ok(());
        }
        let hung = match differs.disk_hangs {
            true => match last_look(&self.platform, &id).await {
                Ok(hung) => Some(hung),
                Err(why) => {
                    debug!(%project, why, "mail VM isn't started again for its disk now");
                    return Ok(());
                }
            },
            false => None,
        };
        let Ok(_slot) = slots.try_acquire() else {
            return Ok(());
        };
        match (next, plane) {
            (Next::Remove, _) => {
                self.sessions.cut_vm(&id);
                let removed = stop::remove(&self.platform, project, &left).await;
                self.pace(|p| p.ended(project, removed.is_ok()));
                removed?;
                for l in left.iter().filter(|l| l.project_id == project) {
                    self.pace(|p| p.forget(&l.mbx_id));
                }
                info!(%project, "what a deleted mail VM left is removed");
            }
            (Next::Stop, Some(plane)) => {
                self.sessions.cut_vm(&id);
                let stopped = stop::stop(&self.platform, project).await;
                self.pace(|p| p.ended(project, stopped.is_ok()));
                stopped?;
                store.mail_vm_stopped(&plane)?;
                info!(%project, "mail VM stopped");
            }
            (Next::Upgrade, Some(plane)) => {
                let went = forward::go(self, &plane).await;
                self.pace(|p| p.ended(project, went.is_ok()));
                went?;
            }
            (Next::Undo, Some(plane)) => {
                self.sessions.cut_vm(&id);
                let undone = upgrade::undo(&self.platform, &plane).await;
                self.pace(|p| p.ended(project, undone.is_ok()));
                undone?;
            }
            (Next::Revive, Some(plane)) => {
                if let Some(hung) = hung {
                    return self.revive_hung(&store, &plane, hung).await;
                }
                error!(%project, "mail VM died or doesn't answer; starting it again from cold");
                self.pace(|p| p.died(&plane.mbx_id));
                // The state first, so that no client wakes it before its boot.
                store.step_mailbox_plane(&plane, PlaneStep::Starting)?;
                self.sessions.cut_vm(&id);
                stop::stop(&self.platform, project).await?; // or else the boot sees to it
            }
            (Next::Lost, Some(plane)) => {
                // Asked again, and in the same words as a boot would.
                if let Err(e) = places::check(&data_dir, &plane) {
                    error!(%project, error = %format!("{e:#}"), "mail VM asleep has no disk");
                    self.pace(|p| p.tried(&plane.mbx_id, Try::Boot));
                    store.step_mailbox_plane(&plane, PlaneStep::Failed(&format!("{e:#}")))?;
                }
            }
            (Next::Boot, Some(plane)) => self.boot(&store, &plane).await?,
            (Next::Retry, Some(plane)) => {
                if blocked(&store, project) {
                    return Ok(());
                }
                if let Some(plane) = store.step_mailbox_plane(&plane, PlaneStep::Starting)? {
                    self.boot(&store, &plane).await?;
                }
            }
            (change @ (Next::Grow | Next::Tell), Some(plane)) => {
                if blocked(&store, project) {
                    return Ok(());
                }
                let tells = change == Next::Tell;
                // One that serves on without the change isn't restarted for it at every round.
                let what = if tells { Try::Facts } else { Try::Grow };
                self.pace(|p| p.tried(&plane.mbx_id, what));
                store.mail_vm_records_readable()?;
                let wanted = store.mail_disk_mib(project)?;
                // Asked before it goes down: it serves on with the disk it has. With other facts it
                // starts on that disk if there is no room, as after a crash.
                let _room = match self.room.reserve(&data_dir, project, wanted) {
                    Err(e) if tells => {
                        warn!(%project, error = %format!("{e:#}"), "mail VM restarts on its disk as it is");
                        None
                    }
                    room => Some(room?),
                };
                let why = if tells {
                    "other facts"
                } else {
                    "a larger disk"
                };
                info!(%project, why, "mail VM restarts");
                if let Some(plane) = store.step_mailbox_plane(&plane, PlaneStep::Starting)? {
                    self.boot(&store, &plane).await?;
                }
            }
            (Next::Nothing, _) | (_, None) => {}
        }
        Ok(())
    }

    /// Under the lock that the last look was taken with, so that it is that VM that goes down.
    async fn revive_hung(
        &self,
        store: &Store,
        plane: &MailboxPlane,
        hung: StillHung,
    ) -> Result<()> {
        let project = &plane.project_id;
        // Switched off meanwhile, or it has other work to do first: this VM isn't ours to end here.
        if (store.step_mailbox_plane(plane, PlaneStep::Starting)?).is_none() {
            return Ok(());
        }
        self.pace(|p| p.died(&plane.mbx_id));
        error!(
            %project, no_steps = hung.no_steps, report = %hung.report.path.display(),
            "mail VM's disk doesn't answer, and the disk check has no step left for it; starting it again from cold"
        );
        self.sessions.cut_vm(hung.vm.id());
        // At once: others wait for this place.
        let (_, stopped) = tokio::join!(
            (hung.report).note("the mail keeper starts the VM again from cold"),
            stop::stop_held(&self.platform, hung.vm)
        );
        stopped?; // or else the boot sees to it
        Ok(())
    }

    /// A project over its bandwidth cap stays `starting` and waits: no wake would start its VM, and
    /// nothing failed.
    async fn boot(&self, store: &Store, plane: &MailboxPlane) -> Result<()> {
        let project = &plane.project_id;
        if blocked(store, project) {
            return Ok(());
        }
        let up = boot::boot(self, plane).await;
        let step = match &up {
            Ok(()) => PlaneStep::On,
            // Blocked meanwhile, which is what ended the boot.
            Err(e) if blocked(store, project) => {
                info!(%project, why = %format!("{e:#}"), "mail VM waits for the bandwidth cap");
                return Ok(());
            }
            Err(e) => {
                self.pace(|p| p.tried(&plane.mbx_id, Try::Boot));
                PlaneStep::Failed(&format!("{e:#}"))
            }
        };
        // `None`: it was ended meanwhile, and the next round sees to that.
        store.step_mailbox_plane(plane, step)?;
        up
    }

    /// The projects that may need a step. A row that can't be read is no reason to act, and holds up
    /// no other project's.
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

    /// One round: a step begun for every project that isn't at one.
    pub(super) async fn round(self: &Arc<Self>, available: bool) -> tokio::task::JoinSet<()> {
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
        if let Err(e) = store.mail_vm_records_readable() {
            error!(error = %format!("{e:#}"), "a deleted mail plane can't be read; none starts");
        }
        for project in projects {
            if !self.notes.lock().unwrap().busy.insert(project.clone()) {
                continue;
            }
            let busy = Busy(self.clone(), project);
            steps.spawn(async move {
                let Busy(k, project) = &busy;
                if let Err(e) = k.step(project).await {
                    error!(%project, error = %format!("{e:#}"), "mail VM: trying again later");
                    return;
                }
                // It takes as long as its VM likes: the next steps don't wait for it.
                let (k, project) = (k.clone(), project.clone());
                drop(busy);
                if !k.notes.lock().unwrap().clearing.insert(project.clone()) {
                    return;
                }
                let clearing = Clearing(k, project);
                if let Err(e) = after_restore::clear(&clearing.0, &clearing.1).await {
                    warn!(project = %clearing.1, error = %format!("{e:#}"), "parked letters can't be cleared yet");
                }
            });
        }
        steps
    }
}

/// As a wake sees it: over the cap, none starts.
pub(super) fn blocked(store: &Store, project: &str) -> bool {
    matches!(store.get_quota_status(project), Ok(Some(s)) if s.bandwidth_blocked)
}

/// Whatever ends a step ends its hold on the project, a panic too.
struct Busy(Arc<Keeper>, String);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.notes.lock().unwrap().busy.remove(&self.1);
    }
}

/// The same of the clearing.
struct Clearing(Arc<Keeper>, String);

impl Drop for Clearing {
    fn drop(&mut self) {
        self.0.notes.lock().unwrap().clearing.remove(&self.1);
    }
}

pub(crate) async fn run(keeper: Arc<Keeper>) {
    if !available() {
        return;
    }
    let (_, data_dir) = keeper.store_and_dir().await;
    let image = vm_paths::metadata_image(&data_dir, &vm_id("any", VmRole::Mail));
    if let Some(Err(e)) = image.parent().map(layer_plan::sweep_mail_temp) {
        error!(error = %e, "what an interrupted image of a mail VM left can't be removed");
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
pub(super) mod tests;
