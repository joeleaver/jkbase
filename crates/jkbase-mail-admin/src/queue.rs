//! What waits in the queue of a disk that was put back from its copy
//! (docs/managed-mailboxes-design.md §7): letters to outside addresses were sent long ago and must
//! never go again; those to the project's own mailboxes may not have arrived yet, and stay.
//!
//! **Stalwart tells the writer of a recipient taken out as if delivery had failed**, at the
//! letter's next turn, unless the letter goes with it: it does once nobody is left to deliver to. So
//! where one of ours still waits for the same letter, the outside ones are **parked** instead: next
//! try, next notice and end are all put at [`PARKED`] or after. [`clear_parked`] removes such a letter
//! once ours is through.
//!
//! **What the VM can be asked:** the ids of letters by when they are due. It has one such date for each
//! of its own queues a letter is in: the earliest of all who still wait there. An address of the
//! project's domain is in the same one as our mailboxes, whether somebody has it or not, so the date of
//! a letter to both says nothing of the parked one: only the letter itself does.

use crate::client::{Client, Dial, Error, broken};
use crate::ops::{Kind, Op, sound};
use crate::reconcile::{Access, Wanted};
use crate::renew::Renewal;
use chrono::{DateTime, SecondsFormat, Utc};
use jkbase_common::mailbox::INTERNAL_DOMAIN;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// When a parked recipient is due at the earliest: never. Also how one is known again.
pub(crate) const PARKED: &str = "2200-01-01T00:00:00Z";
const PARKED_UNIX: i64 = 7_258_118_400;
/// After whatever is due, the parked too.
pub(crate) const TOP: i64 = 1 << 34;
/// Ids told at once: as many as Stalwart tells at most. All of one answer are of one moment.
const PAGE: usize = 5000;
/// Letters that are listed, and then cancelled, at once at most: what a kill in between can make be
/// listed again.
pub const QUEUE_PORTION: usize = 100;
/// Letters asked for, and changed, by one call. One with its 50 recipients is about 30 KiB, an answer
/// at most 1 MiB.
const BATCH: usize = 10;
/// A portion ends early beyond so many bytes: at most one answer's worth is added to it. What its
/// strings take beside those is little, as there are at most [`QUEUE_PORTION`] times [`MAX_TO`].
const MAX_KEPT: usize = 2 << 20;
/// As many as the settings let a letter have. The VM's own letters go to one each.
const MAX_TO: usize = 50;
/// Looks at the queue in one run, and portions read, and so the writes of `list` too. 100,000 letters
/// that are all for outside and for us take some 4,000.
pub(crate) const MAX_STEPS: usize = 10_000;
/// Times that a portion is cancelled, if some of it is still there.
const TRIES: usize = 5;
/// Before each but the first.
const PAUSE: Duration = Duration::from_secs(1);
/// For all of a restored queue: 100,000 letters, ten times what the settings let wait, are done if a
/// call takes 40 ms on average. A VM can draw out every call.
pub(crate) const PATIENCE: Duration = Duration::from_secs(3600);
/// For [`clear_parked`], which others wait for: as many letters, only read.
const PATIENCE_PARKED: Duration = Duration::from_secs(15 * 60);

/// A letter that waits for outside addresses. **The guest's words**, bounded by the size of an answer
/// alone: whoever keeps them cuts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideLetter {
    /// The VM's id of it.
    pub id: String,
    /// The envelope's sender; `<>` for an automatic one.
    pub from: String,
    pub queued_at: Option<DateTime<Utc>>,
    /// The outside addresses it won't go to any more.
    pub to: Vec<String>,
    /// It still waits for a mailbox of ours, so they are parked, not taken out.
    pub stays: bool,
}

impl OutsideLetter {
    fn bytes(&self) -> usize {
        let to = self.to.iter().map(String::len);
        self.id.len() + self.from.len() + to.sum::<usize>()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cancelled {
    /// Letters that were listed, or renewed, by this run.
    pub letters: usize,
    /// Letters that still wait for a mailbox of ours, their outside recipients parked. If there are
    /// any, [`clear_parked`] has to be called later on.
    pub parked: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Waits {
    pub id: String,
    #[serde(default)]
    return_path: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    pub recipients: BTreeMap<String, Recipient>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Recipient {
    status: Status,
    #[serde(default)]
    retry_due: Option<String>,
    #[serde(default)]
    notify_due: Option<String>,
    #[serde(default)]
    expires: Expires,
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(rename = "@type")]
    kind: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Expires {
    #[serde(rename = "@type")]
    kind: String,
    expires_at: Option<String>,
}

fn time(said: &Option<String>) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(said.as_deref()?).ok()?;
    Some(time.to_utc())
}

pub(crate) fn date(unix: i64) -> String {
    let at = DateTime::from_timestamp(unix, 0).unwrap_or(DateTime::<Utc>::MAX_UTC);
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The dates one restore parks at: its `restored_at`, in whole seconds as the VM keeps them. So who was
/// parked after an earlier restore, and is still in the copy, is known from who was after this one.
pub(crate) struct Stamp {
    retry: i64,
    notify: i64,
}

impl Stamp {
    pub(crate) fn of(restored_at: u64) -> Self {
        let (secs, micros) = (restored_at / 1_000_000, restored_at % 1_000_000);
        Self {
            // Below `TOP`, and another for 136 years.
            retry: PARKED_UNIX + i64::from(secs as u32),
            notify: PARKED_UNIX + micros as i64,
        }
    }

    fn is_on(&self, r: &Recipient) -> bool {
        let is = |at, unix| time(at).is_some_and(|at| at.timestamp() == unix);
        r.is_parked() && is(&r.retry_due, self.retry) && is(&r.notify_due, self.notify)
    }
}

impl Recipient {
    /// Not through with, one way or the other. A status we don't know counts.
    pub fn is_pending(&self) -> bool {
        !matches!(&*self.status.kind, "Completed" | "PermanentFailure")
    }

    /// Given up after a number of tries, whatever date stands beside that.
    pub fn ends_by_tries(&self) -> bool {
        self.expires.kind == "Attempts"
    }

    /// Next try, next notice, end; without those that never come: once its writer had the last notice
    /// the VM has the greatest number there is for the next one, last in its index, and tells it as a
    /// moment before 1970 or as no date.
    pub fn dates(&self) -> [Option<DateTime<Utc>>; 3] {
        let all = [&self.retry_due, &self.notify_due, &self.expires.expires_at];
        all.map(|at| time(at).filter(|at| at.timestamp() >= 0))
    }

    /// All three: any of them alone would let something out.
    pub fn is_parked(&self) -> bool {
        let is = |at: Option<DateTime<Utc>>| at.is_some_and(|at| at.timestamp() >= PARKED_UNIX);
        self.dates().into_iter().all(is)
    }
}

impl Waits {
    /// The earliest of its places in the VM's queues.
    fn first_due(&self) -> Option<i64> {
        let pending = self.recipients.values().filter(|r| r.is_pending());
        let dates = pending.flat_map(|r| r.dates()).flatten();
        dates.map(|at| at.timestamp()).min()
    }
}

/// The addresses that are the project's own: those of **every** mailbox it has, but one about to be
/// purged. A mailbox that is missing here has its waiting mail cancelled, so there is no way to make
/// this of less than all rows. **An address on the project's domain that no mailbox has is outside:**
/// nobody waits for that letter, trying it would send its writer a failure notice, and once the domain
/// is gone it would leave the VM.
#[derive(Debug, Clone)]
pub struct AllMailboxes(BTreeSet<String>);

impl AllMailboxes {
    /// Of all the project's rows, as they are read: one that can't be read refuses the whole. One of a
    /// newer version's ([`Access::Leave`]) is a mailbox like the others.
    pub fn of_rows<E>(rows: impl IntoIterator<Item = Result<Wanted, E>>) -> Result<Self, E> {
        let mut all = BTreeSet::new();
        for row in rows {
            let row = row?;
            if row.access != Access::Purge {
                let addresses = std::iter::once(&row.address).chain(&row.aliases);
                all.extend(addresses.map(|a| a.to_ascii_lowercase()));
            }
        }
        Ok(Self(all))
    }

    pub(crate) fn has(&self, address: &str) -> bool {
        let address = address.to_ascii_lowercase();
        let Some((local, domain)) = address.rsplit_once('@') else {
            return false;
        };
        let local = local.split('+').next().unwrap_or(local);
        // The host's probe, to an account of the host's own.
        domain == INTERNAL_DOMAIN || self.0.contains(&format!("{local}@{domain}"))
    }
}

/// Whom a run is about.
pub(crate) enum Whom<'a> {
    /// Everybody outside.
    Outside(&'a AllMailboxes, Stamp),
    /// Only who is parked, by any restore.
    Parked,
    /// Ours, who are to have until then ([`crate::renew`]).
    Ours(&'a AllMailboxes, DateTime<Utc>),
}

/// What is to be done about one letter.
enum Todo {
    /// `parked`: somebody is, and it waits for one of ours.
    Nothing { parked: bool },
    /// Somebody outside isn't cancelled by this restore yet: all of them, those that are too.
    Cancel(OutsideLetter),
    /// All were parked, and it waits for nobody any more.
    Finish(OutsideLetter),
    /// Some of ours have less time than they are to have.
    Renew(Renewal),
}

impl Whom<'_> {
    fn todo(&self, letter: Waits) -> Todo {
        if let Self::Ours(ours, until) = self {
            let renewal = Renewal::of(letter, ours, *until);
            return renewal.map_or(Todo::Nothing { parked: false }, Todo::Renew);
        }
        let (mut to, mut new, mut ours) = (Vec::new(), false, false);
        let all = letter.recipients.into_iter();
        for (address, r) in all.filter(|(_, r)| r.is_pending()) {
            match self {
                // One parked before had been cancelled, whoever has the address since.
                Self::Outside(_, stamp) if r.is_parked() => new |= !stamp.is_on(&r),
                Self::Outside(inside, _) if !inside.has(&address) => new = true,
                Self::Parked if r.is_parked() => {}
                _ => {
                    ours = true;
                    continue;
                }
            }
            to.push(address);
        }
        let parked = !to.is_empty();
        let letter = OutsideLetter {
            id: letter.id,
            from: letter.return_path,
            queued_at: time(&letter.created_at),
            to,
            stays: ours,
        };
        match (new, ours) {
            (true, _) => Todo::Cancel(letter),
            (false, false) if parked => Todo::Finish(letter),
            _ => Todo::Nothing { parked },
        }
    }
}

/// Where a recipient is in a change to its letter.
pub(crate) fn path(address: &str) -> String {
    let escaped = address.replace('~', "~0").replace('/', "~1");
    format!("recipients/{escaped}")
}

/// A letter something is done about.
pub(crate) trait Change {
    fn id(&self) -> &str;
    /// The changes to it by path: what isn't named stays as it is.
    fn wire(&self, whom: &Whom) -> Value;
}

impl Change for OutsideLetter {
    fn id(&self) -> &str {
        &self.id
    }

    fn wire(&self, whom: &Whom) -> Value {
        let mut patch = Map::new();
        for address in &self.to {
            let at = path(address);
            match whom {
                Whom::Outside(_, stamp) if self.stays => {
                    let end = serde_json::json!({"@type": "Ttl", "expiresAt": PARKED});
                    patch.insert(format!("{at}/retryDue"), date(stamp.retry).into());
                    patch.insert(format!("{at}/notifyDue"), date(stamp.notify).into());
                    patch.insert(format!("{at}/expires"), end);
                }
                _ => drop(patch.insert(at, Value::Null)),
            }
        }
        patch.into()
    }
}

/// Cancel what waits for outside addresses in a restored disk's queue, however long that is: a portion
/// of at most [`QUEUE_PORTION`] letters is given to `list`, which must have it on disk when it returns
/// `Ok`, and **then** cancelled, and only when it is gone comes the next. On `Err` of `list` nothing
/// of that portion is touched. `restored_at` names the restore, as on the plane's row: what an earlier
/// one parked, and the copy still has, is listed for this one too.
///
/// `Ok` only once a look at the whole queue found nothing left. May be cut off anywhere and called
/// again: what was cancelled is gone, so each run goes on where the last one stopped, and only letters
/// of the last portion are listed twice. A letter that is parked isn't. On `Err` the restore must not
/// go on; a VM that lies, or whose queue grows all the time, gets one within [`PATIENCE`].
///
/// Nothing may bring the VM new mail meanwhile, and a restored VM must be started with sending held
/// back, or what is due goes out, or fails and is reported to its writer, before anybody can call this.
pub async fn cancel_outside<D: Dial, F>(
    client: &Client<D>,
    mailboxes: &AllMailboxes,
    restored_at: u64,
    list: impl FnMut(Arc<Vec<OutsideLetter>>) -> F + Send,
) -> Result<Cancelled, Error>
where
    F: Future<Output = anyhow::Result<()>> + Send,
{
    let whom = Whom::Outside(mailboxes, Stamp::of(restored_at));
    let mut run = Run::new(client, whom, list);
    in_time(PATIENCE, run.until_done(TOP)).await
}

/// Remove the letters whose outside recipients [`cancel_outside`] parked and that no mailbox of ours
/// waits for any more. At least so many are left; **0 only if none is**, for which it reads the whole
/// queue. For any time after the restore, as it touches nothing else.
pub async fn clear_parked<D: Dial>(client: &Client<D>) -> Result<usize, Error> {
    let nothing = |_| std::future::ready(Ok(()));
    let mut run = Run::new(client, Whom::Parked, nothing);
    let work = async {
        // Those with a place of their own among the parked; then those that ours hide.
        run.pass(Span(PARKED_UNIX, TOP)).await?;
        if run.done.parked == 0 {
            run.pass(Span(0, TOP)).await?;
        }
        Ok(run.done.parked)
    };
    in_time(PATIENCE_PARKED, work).await
}

pub(crate) async fn in_time<T>(
    most: Duration,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let done = tokio::time::timeout(most, work).await;
    done.unwrap_or_else(|_| Err(broken(format_args!("the queue took over {most:?}"))))
}

/// From one second to another, both with it.
#[derive(Clone, Copy)]
struct Span(i64, i64);

impl Span {
    fn has(self, at: i64) -> bool {
        (self.0..=self.1).contains(&at) || (self.is_last() && at > self.1)
    }

    fn is_last(self) -> bool {
        self.1 >= TOP
    }
}

struct Page {
    ids: Vec<String>,
    /// There may be more.
    full: bool,
}

impl<D: Dial> Client<D> {
    /// Ids of the letters due then, from this place on, the first due first.
    async fn waiting(&self, due: Span, at: usize) -> Result<Page, Error> {
        let (from, to) = (date(due.0), date(due.1));
        let to = (!due.is_last()).then_some(&*to);
        let answer = self.call(Op::Waiting(&from, to, at, PAGE)).await?;
        let page = answer["ids"].as_array().ok_or_else(|| broken("no ids"))?;
        if page.len() > PAGE {
            return Err(broken("more ids than asked for"));
        }
        let ids = page.iter().map(|id| id.as_str().filter(|id| sound(id)));
        let ids: Option<Vec<String>> = ids.map(|id| id.map(str::to_string)).collect();
        let ids = ids.ok_or_else(|| broken("an id that is none"))?;
        if ids.iter().collect::<BTreeSet<_>>().len() < ids.len() {
            return Err(broken("an id told twice"));
        }
        // It names its own limit if that is lower.
        let full = ids.len() == PAGE || answer["limit"].is_number();
        Ok(Page { ids, full })
    }
}

/// What was read of the queue at once.
#[derive(Default)]
struct Portion {
    /// So many of the ids.
    read: usize,
    cancel: Vec<OutsideLetter>,
    finish: Vec<OutsideLetter>,
    renew: Vec<Renewal>,
    /// Ids that keep their place: with nothing to do about them, or without a letter, as a crash can
    /// leave one.
    stay: usize,
}

pub(crate) struct Run<'a, D, L> {
    client: &'a Client<D>,
    whom: Whom<'a>,
    list: L,
    pub(crate) steps: usize,
    changed: bool,
    done: Cancelled,
}

impl<'a, D: Dial, L, F> Run<'a, D, L>
where
    L: FnMut(Arc<Vec<OutsideLetter>>) -> F + Send,
    F: Future<Output = anyhow::Result<()>> + Send,
{
    pub fn new(client: &'a Client<D>, whom: Whom<'a>, list: L) -> Self {
        Self {
            client,
            whom,
            list,
            steps: 0,
            changed: false,
            done: Cancelled::default(),
        }
    }

    fn step(&mut self) -> Result<(), Error> {
        self.steps += 1;
        match self.steps > MAX_STEPS {
            true => Err(broken("the queue has no end")),
            false => Ok(()),
        }
    }

    /// All that is due up to then, until a pass over it finds nothing to do.
    pub async fn until_done(&mut self, end: i64) -> Result<Cancelled, Error> {
        loop {
            (self.changed, self.done.parked) = (false, 0);
            self.pass(Span(0, end)).await?;
            if !self.changed {
                return Ok(self.done);
            }
        }
    }

    /// Everything due then, by spans short enough for one answer each. A letter is only ever put
    /// off, never brought forward, so in a queue that is alive too none gets behind the pass unseen: a
    /// place counted from the queue's start would move with each letter that goes.
    async fn pass(&mut self, all: Span) -> Result<(), Error> {
        let (mut from, mut long) = (all.0, all.1);
        loop {
            let span = Span(from, all.1.min(from + long));
            self.step()?;
            let mut page = self.client.waiting(span, 0).await?;
            if page.full && span.1 > span.0 {
                long = (span.1 - span.0) / 2;
                continue;
            }
            let mut at = self.settle(&page.ids, span).await?;
            // All the parked have one second: there, and while sending is held, places don't move but by
            // what is done here. What stays is before all that wasn't seen.
            while page.full {
                if matches!(self.whom, Whom::Parked) && from < PARKED_UNIX {
                    return Err(broken("too many letters due at once"));
                }
                self.step()?;
                page = self.client.waiting(span, at).await?;
                at += self.settle(&page.ids, span).await?;
            }
            if span.1 == all.1 {
                return Ok(());
            }
            (from, long) = (span.1 + 1, (2 * long + 1).min(TOP));
        }
    }

    /// Do what is to be done about these. So many of them keep their place.
    async fn settle(&mut self, mut ids: &[String], span: Span) -> Result<usize, Error> {
        let mut stay = 0;
        while !ids.is_empty() {
            self.step()?;
            let some = &ids[..ids.len().min(QUEUE_PORTION)];
            let portion = self.portion(some, span).await?;
            ids = &ids[portion.read..];
            stay += portion.stay;
            let cancel = Arc::new(portion.cancel);
            if !cancel.is_empty() {
                let listed = (self.list)(cancel.clone()).await;
                listed.map_err(Error::Broken)?;
                self.done.letters += cancel.len();
            }
            self.change(cancel.iter().chain(&portion.finish).collect())
                .await?;
            self.done.letters += portion.renew.len();
            self.change(portion.renew.iter().collect()).await?;
        }
        Ok(stay)
    }

    async fn portion(&mut self, ids: &[String], span: Span) -> Result<Portion, Error> {
        let (mut portion, mut kept) = (Portion::default(), 0);
        for ids in ids.chunks(BATCH) {
            portion.read += ids.len();
            portion.stay += ids.len();
            for letter in self.client.get::<Waits>(Kind::Waiting, ids).await? {
                if letter.recipients.len() > MAX_TO {
                    return Err(broken("a letter to more than may be"));
                }
                // One in two of the VM's queues comes twice. While sending is held it counts at the
                // first; later on it may have left that before it was looked at.
                let first = letter.first_due().is_none_or(|due| span.has(due));
                let counts = first || matches!(self.whom, Whom::Parked);
                let (list, letter) = match self.whom.todo(letter) {
                    Todo::Nothing { parked } => {
                        self.done.parked += usize::from(parked && counts);
                        continue;
                    }
                    Todo::Cancel(letter) => (&mut portion.cancel, letter),
                    Todo::Finish(letter) => (&mut portion.finish, letter),
                    // Most keep their place, by the next try. Counted as gone they are only read once more.
                    Todo::Renew(letter) => {
                        kept += letter.bytes();
                        portion.renew.push(letter);
                        portion.stay -= 1;
                        continue;
                    }
                };
                kept += letter.bytes();
                list.push(letter);
                portion.stay -= 1;
            }
            if kept > MAX_KEPT {
                break;
            }
        }
        Ok(portion)
    }

    /// Cancel or renew these. "Done" isn't believed: each is read again, and the next portion must not come
    /// before this one is gone.
    async fn change<C: Change + Sync>(&mut self, mut left: Vec<&C>) -> Result<(), Error> {
        self.changed |= !left.is_empty();
        for again in 0..TRIES {
            if left.is_empty() {
                return Ok(());
            }
            if again > 0 {
                tokio::time::sleep(PAUSE).await;
            }
            let mut still = BTreeSet::new();
            for some in left.chunks(BATCH) {
                let changes = some
                    .iter()
                    .map(|l| (l.id().to_string(), l.wire(&self.whom)));
                match self.client.call(Op::ChangeWaiting(changes.collect())).await {
                    // One of them; the look says which.
                    Err(Error::Refused(_)) => {}
                    said => drop(said?),
                }
                let ids: Vec<String> = some.iter().map(|l| l.id().to_string()).collect();
                for letter in self.client.get::<Waits>(Kind::Waiting, &ids).await? {
                    let id = letter.id.clone();
                    if !matches!(self.whom.todo(letter), Todo::Nothing { .. }) {
                        still.insert(id);
                    }
                }
            }
            left.retain(|l| still.contains(l.id()));
        }
        match left.is_empty() {
            true => Ok(()),
            false if matches!(self.whom, Whom::Ours(..)) => {
                Err(broken("letters to our own mailboxes still run out"))
            }
            false => Err(broken("letters for outside still wait")),
        }
    }
}
