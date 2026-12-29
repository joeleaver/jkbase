//! A health check for the data disk of every running VM (`docs/hung-guest-design.md`). The host asks the
//! agent to write a block and looks at its own side of the disk while it waits.
//!
//! What it finds goes to the log, to counts and to report files. **Only a guest that hangs on its disk while
//! the host is well gets more** ([`steps`]): one pause and resume, and the end of a copy that is on. Nothing
//! in here stops or starts a VM. It shares no connections with the agent watchdog and the mail keeper, which
//! probe as if it weren't there; the keeper is told which VMs still hang ([`left`]). The copies of running
//! VMs' disks go by it too ([`mover`]): whether one may begin, and whether it counts.
//!
//! While the file `disk-health-off` is in the server's data directory the rounds ask no VM. It is looked for
//! in every one, so neither turning the check off nor on again takes a restart. A move of a disk asks all the
//! same, as its copy counts only with an answer; the moves have a brake of their own.

mod aside;
mod ask;
mod check;
mod hands;
mod judge;
pub(crate) mod ledger;
pub(crate) mod left;
pub(crate) mod moved;
pub(crate) mod mover;
#[cfg(test)]
mod onbox;
mod own_disk;
mod records;
mod report;
mod steps;
mod traffic;
mod turns;
mod vms;

use crate::platform::{PlatformState, unix_now};
use crate::vm_identity::split_vm_id;
use check::Outcome;
use judge::{HANG, Verdict, Why};
use ledger::Ledger;
use left::{Hang, Left, NoSteps};
use moved::Moves;
use own_disk::HostDisk;
use records::{Kind, Limit, Records, Say};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use steps::Went;
use tokio::sync::Mutex;
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;
use tracing::{error, info, warn};
use turns::Turns;
use vms::Vms;

/// How often the VMs that run are gone through.
const ROUND: Duration = Duration::from_secs(5);

/// What everybody who asks VMs about their disks has together. It knows no platform, whose state it is
/// part of. Cloning shares it.
#[derive(Clone)]
pub(crate) struct Shared {
    aside: aside::Aside,
    own_disk: HostDisk,
    turns: Turns,
    moves: Arc<Moves>,
    ledger: Arc<Ledger>,
    left: Left,
}

impl Shared {
    /// `marks` as in [`Moves::new`].
    pub(crate) fn new(data_dir: &Path, marks: &Path) -> Self {
        Self {
            aside: Default::default(),
            own_disk: HostDisk::new(data_dir),
            turns: Turns::default(),
            moves: Arc::new(Moves::new(data_dir, marks)),
            ledger: Arc::new(Ledger::new(marks)),
            left: Left::default(),
        }
    }
}

pub(crate) async fn spawn(platform: &Arc<Mutex<PlatformState>>) {
    let shared = platform.lock().await.disk_checks.clone();
    shared.own_disk.clean_up();
    let vms = Arc::new(Vms::shared(platform.clone(), &shared));
    tokio::spawn(Checks::new(vms).run());
}

/// What came of a task about one VM.
enum Heard {
    /// And why no steps may follow it, if none may.
    Check(Outcome, Option<NoSteps>),
    /// `report`: where the one is that was to be written first, if one was.
    Steps {
        /// The "guest" that led to them.
        found: Outcome,
        went: Went,
        report: Option<Option<PathBuf>>,
    },
}

struct Checks {
    vms: Arc<Vms>,
    records: Records,
    asked: JoinSet<Heard>,
    /// Whom each task asks.
    askers: HashMap<Id, (String, u64)>,
    /// Each ends with the VM and where its report is, if there is one.
    reports: JoinSet<(String, u64, Option<PathBuf>)>,
    host: HostAlert,
    held_up: HeldUp,
    /// It was said that the check waits to be on again.
    is_wait_said: bool,
}

impl Checks {
    fn new(vms: Arc<Vms>) -> Self {
        Self {
            vms,
            records: Records::new(),
            asked: JoinSet::new(),
            askers: HashMap::new(),
            reports: JoinSet::new(),
            host: HostAlert::new(Instant::now()),
            held_up: HeldUp::new(Instant::now()),
            is_wait_said: false,
        }
    }

    async fn run(mut self) {
        loop {
            self.round().await;
            tokio::time::sleep(ROUND).await;
        }
    }

    /// Waits for no check: one VM that stalls holds up no other's.
    async fn round(&mut self) {
        self.collect();
        self.host.look(self.vms.own_disk.waits(), Instant::now());
        if let Some(day) = self.records.day_over(unix_now()) {
            info!(
                verdicts = ?day.verdicts, slowest_ms = day.slowest.as_millis() as u64,
                databases_restarted_by_the_strict_rule = day.would_restart,
                lines_kept_back = day.unsaid,
                steps = ?day.steps, healed_by = ?day.healed_by,
                "disk check: the day's counts"
            );
        }
        self.look_for_the_switch().await;
        if self.vms.is_off() {
            return;
        }
        self.held_up.look(self.records.held_up(), Instant::now());
        let Some(running) = self.vms.running().await else {
            return;
        };
        let incarnations: HashMap<&String, u64> = running.iter().map(|(id, n)| (id, *n)).collect();
        (self.vms.left).keep_only(|id| running.iter().any(|(runs, _)| runs == id));
        for (id, before) in self.records.due(&running, Instant::now(), spread) {
            let incarnation = incarnations[&id];
            let (vms, vm) = (self.vms.clone(), id.clone());
            let task = self.asked.spawn(async move {
                // A copy asks: it has the VM in its hands, or is about to.
                let Some(_turn) = vms.turns.try_take(&vm) else {
                    return Heard::Check(Outcome::of(Verdict::CantTell(Why::Changes)), None);
                };
                let o = check::check(&*vms, &vm, &before).await;
                let mut no_steps = None;
                mover::hangs_meanwhile(&vms.moves, &vm, &o);
                match o.verdict {
                    Verdict::Guest => no_steps = vms.no_steps(&vm, incarnation).await,
                    Verdict::Well | Verdict::Failed(_) | Verdict::Busy => {
                        vms.hang_is_over(&vm).await
                    }
                    _ => {}
                }
                Heard::Check(o, no_steps)
            });
            self.askers.insert(task.id(), (id, incarnation));
        }
    }

    async fn look_for_the_switch(&mut self) {
        // With no answer in time, as while the host's disk hangs, it stays as it was.
        let was_off = self.vms.is_off();
        let is_off = self.vms.is_turned_off().await.unwrap_or(was_off);
        if is_off == was_off {
            self.is_wait_said = false;
            return;
        }
        // The last questions go on to their end, and only then are there new ones: never two for one VM.
        if was_off && !self.askers.is_empty() {
            if !std::mem::replace(&mut self.is_wait_said, true) {
                let vms = self.askers.len();
                info!(
                    vms,
                    "disk check: to be on again, once its last questions are through"
                );
            }
            return;
        }
        self.is_wait_said = false;
        self.vms.turn(is_off);
        if is_off {
            self.vms.left.keep_only(|_| false);
            warn!(
                "disk check: off, as {} is in the data directory or can't be looked for",
                vms::OFF_FILE
            );
        } else {
            // What was so before says nothing about the time between.
            self.records.forget_vms();
            self.held_up = HeldUp::new(Instant::now());
            info!("disk check: turned on again");
        }
    }

    fn collect(&mut self) {
        self.collect_at(Instant::now());
    }

    fn collect_at(&mut self, now: Instant) {
        while let Some(done) = self.reports.try_join_next() {
            if let Ok((id, incarnation, path)) = done {
                self.records.reported(&id, incarnation, path);
            }
        }
        while let Some(done) = self.asked.try_join_next_with_id() {
            let (task, heard) = match done {
                Ok((task, h)) => (task, Some(h)),
                Err(e) => (e.id(), None),
            };
            let Some((id, incarnation)) = self.askers.remove(&task) else {
                continue;
            };
            // Whatever is heard now says it anew, or doesn't.
            self.vms.left.take(&id);
            let (o, no_steps) = match heard {
                None => {
                    self.records.given_up(&id, now);
                    continue;
                }
                Some(Heard::Check(o, no_steps)) => (o, no_steps),
                Some(Heard::Steps {
                    found,
                    went,
                    report,
                }) => {
                    if let Some(path) = report {
                        self.records.reported(&id, incarnation, path);
                    }
                    self.records.stepped(&id, &went, now);
                    let Some(last) = went.last else {
                        if let Some(why) = went.never {
                            self.leave(&id, incarnation, &found, why);
                        }
                        continue;
                    };
                    (last, Some(NoSteps::Ever(ledger::HAD_THEM)))
                }
            };
            let no_steps = match self.vms.is_off() {
                true => Some(NoSteps::Now(steps::TURNED_OFF)),
                false => no_steps,
            };
            let say = self.records.note(&id, &o, now, spread);
            tell(&id, &o, &say, no_steps.map(NoSteps::why));
            if let Some(NoSteps::Ever(why)) = no_steps {
                self.leave(&id, incarnation, &o, why);
            }
            let vms = self.vms.clone();
            let written = self.records.report_of(&id).filter(|_| !say.report);
            // Never without a report: the first step may take the evidence away.
            let may_step = o.verdict == Verdict::Guest && no_steps.is_none();
            if may_step && (say.report || written.is_some()) {
                self.records.hold(&id);
                let vm = id.clone();
                let task = self
                    .asked
                    .spawn(take_steps(vms, vm, incarnation, o, written));
                self.askers.insert(task.id(), (id, incarnation));
            } else if say.report {
                self.reports.spawn(async move {
                    let path = report::write(vms, id.clone(), incarnation, o).await;
                    (id, incarnation, path)
                });
            }
        }
    }

    /// After a "guest" that no step follows. Not without a report, as with the steps: the restart takes
    /// the evidence away. If that is still to be written the next check comes here again.
    fn leave(&self, id: &str, incarnation: u64, o: &Outcome, why: &'static str) {
        if o.verdict != Verdict::Guest || self.vms.is_off() {
            return;
        }
        let Some(report) = self.records.report_of(id) else {
            info!(vm = %id, "disk check: the VM hangs with no step left, and isn't started again before its report is written");
            return;
        };
        let hang = Hang {
            incarnation,
            seen: o.signals().cloned().collect(),
            report,
            why,
            looked: false,
        };
        self.vms.left.put(id, hang);
    }
}

/// After a "guest": its report, unless that is `written`, and then the steps.
async fn take_steps(
    vms: Arc<Vms>,
    id: String,
    incarnation: u64,
    o: Outcome,
    written: Option<PathBuf>,
) -> Heard {
    let (path, report) = match written {
        Some(path) => (Some(path), None),
        None => {
            let path = report::write(vms.clone(), id.clone(), incarnation, o.clone()).await;
            (path.clone(), Some(path))
        }
    };
    let mut went = Went::default();
    // To the end: a question of somebody else's would begin ours anew. A move that wants it comes later.
    let turn = vms.turns.try_take(&id);
    if let (Some(path), Some(_turn)) = (path, &turn) {
        let hands = vms.clone().hands(&id, path);
        went = steps::run(&hands, &id, incarnation, &o).await;
        if went.healed_by.is_some() {
            vms.hang_is_over(&id).await;
        }
    }
    Heard::Steps {
        found: o,
        went,
        report,
    }
}

/// A random part of `most`.
fn spread(most: Duration) -> Duration {
    let mut byte = [0; 4];
    // Without chance they are asked together, which is no harm.
    let _ = getrandom::getrandom(&mut byte);
    most.mul_f64(f64::from(u32::from_ne_bytes(byte)) / f64::from(u32::MAX))
}

/// `no_steps`: why none follow a "guest", if none do.
fn tell(id: &str, o: &Outcome, say: &Say, no_steps: Option<&str>) {
    let role = split_vm_id(id).1;
    let signals = o.last_signals();
    let device = signals.and_then(|s| s.device.as_ref());
    let on_copy = device.is_some_and(|d| d.on_copy);
    let unsaid = say.unsaid;
    match say.line {
        None => {}
        Some(None) => info!(vm = %id, ?role, unsaid, "disk check: the VM is well again"),
        Some(Some(kind @ (Kind::Failed | Kind::Untried))) => {
            let (Verdict::Failed(error) | Verdict::CantTell(Why::Untried(error))) = &o.verdict
            else {
                return;
            };
            warn!(vm = %id, ?role, verdict = kind.word(), unsaid, guest_says = %error, "disk check: it ended with an error");
        }
        Some(Some(Kind::Slow)) => {
            warn!(vm = %id, ?role, on_copy, unsaid, "disk check: the VM's disk has been slow for 10 minutes")
        }
        // Of one VM; an alert for the host is [`HeldUp`]'s.
        Some(Some(kind @ Kind::Host)) => info!(
            vm = %id, ?role, verdict = kind.word(), on_copy, unsaid,
            device = device.map(|d| d.number.as_str()), open_requests = device.map(|d| d.open),
            firecracker_answers = signals.map(|s| s.firecracker_answers),
            waits_for_disk = signals.map(|s| s.waits_for_disk),
            "disk check: the host holds up the VM's disk; nothing is done about it"
        ),
        // It says nothing about the disk: a guest that keeps all its CPUs busy is silent too.
        Some(Some(kind @ Kind::Silent)) => warn!(
            vm = %id, ?role, verdict = kind.word(), on_copy, unsaid,
            "disk check: the VM's agent doesn't answer; nothing is done about it here"
        ),
        Some(Some(kind @ Kind::Guest)) => error!(
            vm = %id, ?role, verdict = kind.word(), on_copy, unsaid,
            then = no_steps.unwrap_or("a pause and resume, if it still hangs"),
            device = device.map(|d| d.number.as_str()), open_requests = device.map(|d| d.open),
            firecracker_answers = signals.map(|s| s.firecracker_answers),
            waits_for_disk = signals.map(|s| s.waits_for_disk),
            "disk check: the VM's disk doesn't answer"
        ),
    }
    if say.would_restart {
        warn!(vm = %id, unsaid, "disk check: the strict rule for databases would have restarted this VM; it was not");
    }
}

/// One alert for the host, however many VMs hang with it.
struct HostAlert {
    limit: Limit,
    is_said: bool,
}

impl HostAlert {
    fn new(now: Instant) -> Self {
        Self {
            limit: Limit::new(now),
            is_said: false,
        }
    }

    /// `waits`: how long the host's own write has.
    fn look(&mut self, waits: Option<Duration>, now: Instant) {
        let hangs = waits.is_some_and(|w| w >= HANG);
        if hangs && !self.is_said {
            // Kept back, it is said as soon as it may be, if the hang lasts that long.
            if self.limit.may_say(now).is_some() {
                self.is_said = true;
                error!("disk check: the host's disk doesn't answer");
            }
        } else if waits.is_none() && self.is_said {
            // Always, after its alert.
            self.is_said = false;
            info!("disk check: the host's disk answers again");
        }
    }
}

/// One alert for all VMs that the host holds up while its own write is well.
struct HeldUp {
    /// When `most` was begun.
    since: Instant,
    /// The highest number said in this hour.
    most: usize,
    /// The last number said, none since the line that it is over.
    said: usize,
    limit: Limit,
}

impl HeldUp {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            most: 0,
            said: 0,
            limit: Limit::new(now),
        }
    }

    /// Said once an hour, when it begins again and when it is more; the last two within a limit. Twice the
    /// hour's highest number is said whatever the limit: guests that look held up on and off can use up
    /// its lines, but not hide that the host holds up many more.
    fn look(&mut self, vms: usize, now: Instant) {
        if vms == 0 {
            if std::mem::take(&mut self.said) > 0 {
                info!("disk check: the host holds up no VM's disk any more");
            }
            return;
        }
        if now.duration_since(self.since) >= records::HOUR {
            self.most = 0;
        }
        let is_far_more = vms >= (2 * self.most).max(1);
        if !is_far_more && (vms <= self.said || self.limit.may_say(now).is_none()) {
            return;
        }
        if self.most == 0 {
            self.since = now;
        }
        (self.most, self.said) = (self.most.max(vms), vms);
        error!(
            vms,
            "disk check: the host holds up VMs' disks; nothing is done about it"
        );
    }
}

#[cfg(test)]
mod tests;
