//! The accounts in each running mail VM follow the store's mailboxes
//! (docs/managed-mailboxes-design.md §8.1): the store is changed first, and what the VM then
//! confirms is noted there. What is asked of a VM, and in which order, is `jkbase-mail-admin`'s.
//!
//! **The guest is hostile.** Each plane has a task and a deadline of its own and shares no slots,
//! so one that answers slowly, or never, delays nobody else's. How many there can be, the memory
//! budget of the mail VMs says. What a VM answers changes only its own plane's rows.
//!
//! **The secret goes to that VM alone** (P0-MBX-7): see [`Door`].
//!
//! It wakes a VM only where someone lost a way in ([`super::passwords`]), for until the VM has that
//! nobody else may wake it. How a VM behaves here is no reason to end it: that is
//! [`super::keeper`]'s to judge, which this never waits for or holds up.

use super::deliver::Patient;
use super::pace::doubled;
use super::{available, watch};
use crate::boot::Planes;
use crate::platform::{PlatformState, VmLifecycle, unix_now};
use crate::vm_identity::{VmRole, vm_id};
use crate::wake::app_wake_callback;
use anyhow::{Context, Result, ensure};
use jkbase_common::mailbox::{HTTP_PORT, LMTP_PORT};
use jkbase_control::store::{
    Mailbox, MailboxPlane, MailboxPurge, MailboxState, MailboxUse, PlaneState, Store,
};
use jkbase_mail_admin::{Access, Client, Dial, Report, Wanted, reconcile};
use jkbase_proxy::WakeCallback;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, warn};

const EVERY: Duration = Duration::from_secs(3);
/// Between two looks at a VM where nothing is known to be missing: for what changed in there, for
/// mailboxes whose time is up, and for what they use.
const AGAIN: Duration = Duration::from_secs(300);
/// After the first run that didn't do everything; twice as long after each more.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MOST: Duration = Duration::from_secs(600);
/// The longest pause while someone lost a way in and the VM isn't known to have it: the client ports
/// of the whole project stay shut until a run is through, also once a VM that hung is well again.
/// Each run still holds one task and no slot of another plane's.
const RETRY_SHUT: Duration = RETRY_FIRST;
/// No call begins later than this into a run. What was done until then counts.
pub(super) const RUN_MOST: Duration = Duration::from_secs(300);
/// How long the kernel says something again that the VM doesn't acknowledge.
const UNHEARD_MOST: Duration = Duration::from_secs(2);
/// The same for a letter, which may have to wait for the VM's disk. Its line is cut when the VM goes
/// ([`super::deliver`]).
const LETTER_UNHEARD_MOST: Duration = Duration::from_secs(20);

/// Opens a connection to a port at an address, whoever has it.
pub(crate) trait Connect: Clone + Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn connect(&self, ip: IpAddr, port: u16) -> impl Future<Output = Result<Self::Stream>> + Send;
}

#[derive(Clone)]
pub(crate) struct Tcp;

impl Connect for Tcp {
    type Stream = TcpStream;
    async fn connect(&self, ip: IpAddr, port: u16) -> Result<TcpStream> {
        let stream = TcpStream::connect((ip, port)).await?;
        let unheard = match port {
            LMTP_PORT => LETTER_UNHEARD_MOST,
            _ => UNHEARD_MOST,
        };
        forgetful(&stream, unheard)?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

/// The secret, or a letter, may still wait in the kernel for a VM that is gone while another gets its address:
/// what isn't acknowledged is soon forgotten, and at the end of the call at once.
fn forgetful(stream: &TcpStream, unheard: Duration) -> std::io::Result<()> {
    let socket = socket2::SockRef::from(stream);
    socket.set_linger(Some(Duration::ZERO))?;
    socket.set_tcp_user_timeout(Some(unheard))
}

/// The way into one plane's VM. Before a connection is handed on, and the secret or a letter sent
/// over it, the VM that had the address when it was opened must still be there, and be this plane's:
/// its marker is of one start and never used again.
pub(super) struct Door<'a, C> {
    pub(super) platform: &'a Mutex<PlatformState>,
    pub(super) store: &'a Store,
    pub(super) plane: &'a MailboxPlane,
    /// `On`; and only for an upgrade's own calls `Upgrading`, for those after a restore `Starting`.
    pub(super) while_it_is: PlaneState,
    pub(super) incarnation: u64,
    /// No connection is begun later than this.
    pub(super) until: Instant,
    pub(super) port: u16,
    pub(super) connect: &'a C,
}

impl<C: Connect> Door<'_, C> {
    async fn address(&self) -> Result<IpAddr> {
        let project = &self.plane.project_id;
        let now = self.store.mail_vm_may_run(project)?;
        ensure!(
            now.state == self.while_it_is && same(&now, self.plane),
            "its plane changed"
        );
        let id = vm_id(project, VmRole::Mail);
        let slot = {
            let plat = self.platform.lock().await;
            let up = incarnation(&plat, &id);
            ensure!(up == Some(self.incarnation), "its VM is down or another");
            plat.store.get_vm_allocation(&id)?
        };
        Ok(slot.context("its VM has no address")?.ip.parse()?)
    }
}

impl<C: Connect> Dial for Door<'_, C> {
    type Stream = C::Stream;
    async fn dial(&self) -> Result<C::Stream> {
        ensure!(Instant::now() < self.until, "it takes too long");
        let ip = self.address().await?;
        let stream = self.connect.connect(ip, self.port).await?;
        ensure!(self.address().await? == ip, "its address changed");
        Ok(stream)
    }
}

pub(super) fn is_on(plane: &MailboxPlane) -> bool {
    plane.state == PlaneState::On
}

pub(super) fn same(a: &MailboxPlane, b: &MailboxPlane) -> bool {
    a.mbx_id == b.mbx_id && a.state_seq == b.state_seq
}

/// The marker of the VM that runs as `id`, if one does.
pub(super) fn incarnation(plat: &PlatformState, id: &str) -> Option<u64> {
    let marker = plat.vm_incarnations.current(id);
    marker.filter(|_| watch::is_up(plat, id))
}

/// Who may change the accounts of a VM now: one at a time for each plane, by its `mbx_id`. Apart
/// from the keeper's own, which a slow guest must not hold.
#[derive(Default)]
pub(super) struct Turns(SyncMutex<HashMap<String, Arc<Mutex<()>>>>);

impl Turns {
    pub(super) fn of(&self, mbx_id: &str) -> Arc<Mutex<()>> {
        let mut turns = self.0.lock().unwrap();
        // One that nobody holds or waits for is no different from a new one.
        turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        turns.entry(mbx_id.into()).or_default().clone()
    }
}

/// What the rows said that a run went by: every change of one raises its revision.
type Revisions = Vec<(String, u64)>;

fn revisions(rows: &[Mailbox]) -> Revisions {
    rows.iter().map(|m| (m.id.clone(), m.revision)).collect()
}

/// The last run for a plane.
struct Last {
    state_seq: u64,
    incarnation: u64,
    revisions: Revisions,
    /// Runs in a row that didn't do everything.
    failures: u32,
    next: Instant,
    /// When it ended; until then, when it began.
    at: Instant,
    /// What the operator was told since all was well: a VM can't have it said again by taking turns.
    told: Vec<String>,
}

impl Last {
    /// What of `says` the operator wasn't told yet: once, not at every run.
    fn news(&mut self, says: Vec<String>) -> Vec<String> {
        if says.is_empty() || self.told.len() > TOLD_MOST {
            self.told.clear();
        }
        let news = says.into_iter().filter(|what| {
            let new = !self.told.contains(what);
            if new {
                self.told.push(what.clone());
            }
            new
        });
        news.collect()
    }
}

/// All by `mbx_id`.
#[derive(Default)]
pub(super) struct Notes {
    /// Planes with a run, or being woken for one.
    pub(super) busy: HashSet<String>,
    last: HashMap<String, Last>,
    /// Planes to be looked at at the next round, whatever the last run said.
    pub(super) asked: HashSet<String>,
    /// How often a plane was woken since its last good run, and when it may be again.
    pub(super) wakes: HashMap<String, (u32, Instant)>,
    /// How many are waiting for an app password of a plane.
    pub(super) asking: HashMap<String, usize>,
    /// The export passwords in use, by mailbox: no row lists them, and a run must leave them alone.
    pub(super) exports: HashMap<String, String>,
}

pub(crate) struct Reconciler {
    pub(super) platform: Arc<Mutex<PlatformState>>,
    pub(super) store: Store,
    /// Of the client ports.
    pub(super) sessions: Arc<MailSessions>,
    /// By VM id.
    pub(super) wake: WakeCallback,
    pub(super) turns: Turns,
    pub(super) notes: SyncMutex<Notes>,
    pub(super) clock: Box<dyn Fn() -> u64 + Send + Sync>,
}

/// How a run ended.
pub(super) struct Outcome {
    revisions: Revisions,
    /// What is wrong, for the operator.
    pub(super) says: Vec<String>,
    /// Nothing is left that another run could do.
    done: bool,
    /// The store has all that the VM confirmed, whatever that refused.
    pub(super) written: bool,
}

impl Outcome {
    fn nothing(rows: &[Mailbox], why: anyhow::Error) -> Self {
        Self {
            revisions: revisions(rows),
            says: vec![format!("{why:#}")],
            done: false,
            written: false,
        }
    }
}

/// More than this isn't kept of what the operator was told of one plane.
const TOLD_MOST: usize = 1000;

impl Reconciler {
    pub(crate) fn new(planes: &Planes, store: Store, sessions: Arc<MailSessions>) -> Arc<Self> {
        let wake = app_wake_callback(
            planes.platform.clone(),
            planes.routing.clone(),
            planes.domains.clone(),
            planes.shipper.clone(),
        );
        Self::with_clock(planes.platform.clone(), store, sessions, wake, unix_now)
    }

    pub(super) fn with_clock(
        platform: Arc<Mutex<PlatformState>>,
        store: Store,
        sessions: Arc<MailSessions>,
        wake: WakeCallback,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            clock: Box::new(clock),
            platform,
            store,
            sessions,
            wake,
            turns: Turns::default(),
            notes: SyncMutex::default(),
        })
    }

    /// One round: a run begun for every plane that is due one and isn't at it, and a wake for one
    /// that is shut and sleeps.
    async fn round<C: Connect>(self: &Arc<Self>, connect: &C) -> JoinSet<()> {
        let mut runs = JoinSet::new();
        let store = self.store.clone();
        let Ok(planes) = store.list_mailbox_planes() else {
            return runs; // the keeper says so
        };
        {
            let known: HashSet<&str> = planes.iter().map(|p| p.mbx_id.as_str()).collect();
            let mut notes = self.notes.lock().unwrap();
            notes.last.retain(|id, _| known.contains(id.as_str()));
            notes.asked.retain(|id| known.contains(id.as_str()));
            notes.wakes.retain(|id, _| known.contains(id.as_str()));
        }
        let (mut up, mut asleep) = (Vec::new(), Vec::new());
        {
            let plat = self.platform.lock().await;
            for p in planes.into_iter().filter(is_on) {
                let id = vm_id(&p.project_id, VmRole::Mail);
                match (incarnation(&plat, &id), plat.vm_states.get(&id)) {
                    (Some(marker), _) => up.push((p, marker)),
                    (None, None | Some(VmLifecycle::Hibernated)) => asleep.push(p),
                    (None, Some(_)) => {} // on its way, or the keeper's to judge
                }
            }
        }
        for plane in asleep {
            if !self.begin_wake(&plane) {
                continue;
            }
            let busy = Busy(self.clone(), plane);
            let connect = connect.clone();
            runs.spawn(async move { busy.0.wake_shut(&busy.1, &connect).await });
        }
        for (plane, incarnation) in up {
            // Rows that can't be read are told of by the run.
            let rows = store.list_mailboxes(&plane.project_id).ok().flatten();
            let rows = rows.unwrap_or_default();
            let shut = rows.iter().any(|m| m.closing.is_some());
            if !self.begin(&plane, incarnation, revisions(&rows), shut) {
                continue;
            }
            let busy = Busy(self.clone(), plane);
            let (store, connect) = (store.clone(), connect.clone());
            runs.spawn(async move {
                let Busy(this, plane) = &busy;
                let outcome = this.run(&store, plane, incarnation, &connect).await;
                this.end(plane, outcome);
            });
        }
        runs
    }

    /// Whether a run is due; then it is entered as one that failed, until it ends otherwise. `shut`:
    /// the client ports wait for one.
    fn begin(
        &self,
        plane: &MailboxPlane,
        incarnation: u64,
        revisions: Revisions,
        shut: bool,
    ) -> bool {
        let mut notes = self.notes.lock().unwrap();
        if notes.busy.contains(&plane.mbx_id) {
            return false;
        }
        let asked = notes.asked.remove(&plane.mbx_id);
        let last = notes.last.remove(&plane.mbx_id);
        let now = Instant::now();
        let due = asked
            || last.as_ref().is_none_or(|l| {
                (l.state_seq, l.incarnation) != (plane.state_seq, incarnation)
                    || l.revisions != revisions
                    || now >= l.next
                    || (shut && now >= l.at + RETRY_SHUT)
            });
        let last = match (due, last) {
            (false, Some(last)) => last,
            (_, last) => {
                let (failures, told) = last.map_or((0, Vec::new()), |l| (l.failures, l.told));
                let failures = failures.saturating_add(1);
                notes.busy.insert(plane.mbx_id.clone());
                Last {
                    state_seq: plane.state_seq,
                    incarnation,
                    revisions,
                    failures,
                    next: now + doubled(RETRY_FIRST, RETRY_MOST, failures),
                    at: now,
                    told,
                }
            }
        };
        notes.last.insert(plane.mbx_id.clone(), last);
        due
    }

    fn end(&self, plane: &MailboxPlane, outcome: Outcome) {
        let mut notes = self.notes.lock().unwrap();
        if outcome.done {
            notes.wakes.remove(&plane.mbx_id);
        }
        let Some(last) = notes.last.get_mut(&plane.mbx_id) else {
            return; // deleted meanwhile
        };
        last.revisions = outcome.revisions;
        let pause = match outcome.done {
            true => {
                last.failures = 0;
                AGAIN
            }
            false => doubled(RETRY_FIRST, RETRY_MOST, last.failures),
        };
        last.at = Instant::now();
        last.next = last.at + pause;
        for what in last.news(outcome.says) {
            warn!(project = %plane.project_id, "mail accounts: {what}");
        }
    }

    async fn run<C: Connect>(
        &self,
        store: &Store,
        plane: &MailboxPlane,
        incarnation: u64,
        connect: &C,
    ) -> Outcome {
        let turn = self.turns.of(&plane.mbx_id);
        let _turn = turn.lock().await;
        // Before the rows: one that came back in its last second must not count as due.
        let now = (self.clock)();
        // The rows only now: whoever had the turn before may have changed them.
        let rows = store.list_mailboxes(&plane.project_id);
        let rows = match rows.and_then(|rows| rows.context("the plane is gone")) {
            Ok(rows) => rows,
            Err(e) => return Outcome::nothing(&[], e),
        };
        let secret = match store.mail_management_secret(&plane.project_id, &plane.mbx_id) {
            Ok(secret) => secret,
            Err(e) => return Outcome::nothing(&rows, e),
        };
        // Who else woke it may not have waited for its mail server.
        let door = Patient(Door {
            platform: &self.platform,
            store,
            plane,
            while_it_is: PlaneState::On,
            incarnation,
            until: Instant::now() + RUN_MOST,
            port: HTTP_PORT,
            connect,
        });
        let client = Client::new(door, secret.expose());
        let mut wanted: Vec<Wanted> = rows.iter().map(|m| wanted(plane, m, now)).collect();
        // Made in a turn of their own, so none is on its way now.
        self.keep_exports(&mut wanted);
        // In doubt it wasn't: then its mail stays.
        let purged = |id: &str| store.purged_deletion(&plane.mbx_id, id).ok().flatten();
        let report = reconcile(&client, &wanted, purged).await;
        debug!(project = %plane.project_id, changes = report.changes, "mail accounts looked at");
        // Before the ports open again: whoever is connected may have come in by what is gone now.
        // Nobody new can have, since the row says so.
        let cut = || self.cut(&plane.project_id);
        enter(store, &plane.mbx_id, rows, report, now, cut)
    }
}

impl Reconciler {
    /// `tag` is about to be made for the export of a mailbox. Call it in the plane's turn.
    pub(super) fn note_export(&self, mailbox_id: &str, tag: String) {
        let mut notes = self.notes.lock().unwrap();
        notes.exports.insert(mailbox_id.into(), tag);
    }

    /// The export of a mailbox is over: the next round removes its password.
    pub(super) fn forget_export(&self, mbx_id: &str, mailbox_id: &str) {
        let had = self.notes.lock().unwrap().exports.remove(mailbox_id);
        if had.is_some() {
            self.ask(mbx_id);
        }
    }

    fn keep_exports(&self, wanted: &mut [Wanted]) {
        let notes = self.notes.lock().unwrap();
        for w in wanted.iter_mut().filter(|w| w.access == Access::Open) {
            w.passwords.extend(notes.exports.get(&w.id).cloned());
        }
    }
}

pub(super) fn wanted(plane: &MailboxPlane, m: &Mailbox, now: u64) -> Wanted {
    let access = match m.state {
        _ if !m.known() => Access::Leave,
        MailboxState::Active => Access::Open,
        MailboxState::Suspended => Access::Suspended,
        // From here on it can't come back.
        MailboxState::Deleted if plane.purge_due(m, now) => Access::Purge,
        MailboxState::Deleted => Access::Deleted,
        MailboxState::Unknown => Access::Leave,
    };
    Wanted {
        id: m.id.clone(),
        address: m.address.clone(),
        aliases: m.aliases.clone(),
        quota_bytes: m.quota_bytes,
        access,
        account_id: m.vm_account_id.clone(),
        deletion: m.deletion(),
        passwords: m.active_passwords().map(|p| p.tag.clone()).collect(),
    }
}

/// Write down what the VM has, as far as the run got. `rows` is what it went by: a mailbox changed
/// since then stays pending. `cut` ends the plane's client sessions.
pub(super) fn enter(
    store: &Store,
    mbx_id: &str,
    mut rows: Vec<Mailbox>,
    report: Report,
    now: u64,
    cut: impl Fn(),
) -> Outcome {
    let mut says = Vec::new();
    let well = report.broken.is_none() && report.refused.is_empty();
    let mut written = true;
    let mut failed = |e: anyhow::Error| {
        says.push(format!("not written down: {e:#}"));
        written = false;
    };
    for (id, account) in &report.applied {
        let Some(m) = rows.iter().find(|m| m.id == *id) else {
            continue;
        };
        if !m.pending() && !m.refused && m.vm_account_id.as_ref() == Some(account) {
            continue;
        }
        if let Err(e) = store.mailbox_applied(mbx_id, id, m.revision, account) {
            failed(e);
        }
    }
    for m in &rows {
        let lost = report.lost.iter().filter(|(id, _)| *id == m.id);
        let lost: Vec<&str> = lost.map(|(_, tag)| tag.as_str()).collect();
        if !lost.is_empty()
            && let Err(e) = store.app_passwords_lost(mbx_id, &m.id, &lost)
        {
            failed(e);
        }
        // Only what the rows it went by had taken away.
        if m.closing.is_some() && report.shut.contains(&m.id) {
            cut();
            if let Err(e) = store.mailbox_shut(mbx_id, &m.id, m.revision) {
                failed(e);
            }
        }
    }
    for id in &report.gone {
        match store.purge_mailbox(mbx_id, id, now) {
            Ok(MailboxPurge::Done | MailboxPurge::NotFound) => rows.retain(|m| m.id != *id),
            Ok(MailboxPurge::NotDue) => {}
            Err(e) => failed(e),
        }
    }
    let uses = report.usage.into_iter().map(|u| MailboxUse {
        mailbox_id: u.id,
        used_bytes: u.used_bytes,
        queued_bytes: u.queued_bytes,
    });
    let uses: Vec<_> = uses.collect();
    if !uses.is_empty()
        && let Err(e) = store.note_mailbox_use(mbx_id, &uses, now)
    {
        failed(e);
    }
    for id in &report.remade {
        says.push(format!(
            "{id} had an account, and it was gone: made again, empty"
        ));
    }
    for (id, why) in &report.refused {
        says.push(format!("{id} isn't as it should be: {why}"));
    }
    if report.strangers > 0 {
        let n = report.strangers;
        says.push(format!(
            "{n} accounts of no known mailbox; their mail stays"
        ));
    }
    if report.strangers_in > 0 {
        let n = report.strangers_in;
        says.push(format!("{n} of those can't be kept from signing in"));
    }
    says.extend(report.broken.map(|e| format!("{e:#}")));
    Outcome {
        revisions: revisions(&rows),
        says,
        done: well && written,
        written,
    }
}

/// Whatever ends a run ends its hold on the plane, a panic too.
struct Busy(Arc<Reconciler>, MailboxPlane);

impl Drop for Busy {
    fn drop(&mut self) {
        let mut notes = self.0.notes.lock().unwrap();
        notes.busy.remove(&self.1.mbx_id);
    }
}

pub(crate) async fn run(reconciler: Arc<Reconciler>) {
    if !available() {
        return;
    }
    loop {
        let mut runs = reconciler.round(&Tcp).await;
        tokio::spawn(async move {
            while let Some(end) = runs.join_next().await {
                if let Err(e) = end {
                    error!(error = %e, "a run over mail accounts ended early");
                }
            }
        });
        tokio::time::sleep(EVERY).await;
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
