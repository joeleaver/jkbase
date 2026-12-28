//! What waits in the queue of a disk that was put back from its copy
//! (docs/managed-mailboxes-design.md §7): letters to outside addresses were sent long ago and must
//! never go again; those to the project's own mailboxes may not have arrived yet, and stay.
//!
//! **Stalwart tells the writer of a recipient taken out as if delivery had failed**, at the
//! letter's next turn, unless the letter goes with it: it does once nobody is left to deliver to. So
//! where one of ours still waits for the same letter, the outside ones are **parked** instead: next
//! try, next notice and end are all put at [`PARKED`]. [`clear_parked`] removes such a letter once
//! ours is through.

use crate::client::{Client, Dial, Error, broken};
use crate::ops::{Kind, Op, sound};
use crate::reconcile::{Access, Wanted};
use chrono::{DateTime, Utc};
use jkbase_common::mailbox::INTERNAL_DOMAIN;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// When a parked recipient is due: never. Also how one is known again.
pub(crate) const PARKED: &str = "2200-01-01T00:00:00Z";
/// Letters that are listed, and then cancelled, at once at most: what a kill in between can make be
/// listed again.
pub const QUEUE_PORTION: usize = 100;
/// Letters asked for, and changed, by one call. One with its 50 recipients is about 30 KiB, an answer
/// at most 1 MiB.
pub(crate) const BATCH: usize = 10;
/// A portion ends early beyond this: at most one answer's worth is added to it. What the strings of a
/// letter and of an address take beside their bytes counts, or tiny ones would be free.
const MAX_KEPT: usize = 2 << 20;
const LETTER_COST: usize = 256;
const ADDRESS_COST: usize = 64;
/// As many as the settings let a letter have. The VM's own letters go to one each.
pub(crate) const MAX_TO: usize = 50;
/// Looks at a page of the queue in one run, and so the writes of `list` too. The worst mixture of
/// 100,000 letters for outside and for us takes some 5,000.
pub(crate) const MAX_LOOKS: usize = 10_000;
/// Times that letters just cancelled may still be there.
pub(crate) const AGAIN: usize = 5;
/// Before each of them.
pub(crate) const PAUSE: Duration = Duration::from_secs(1);
/// For all of a restored queue: 100,000 letters, ten times what the settings let wait, are done if a
/// call takes 40 ms on average. A VM can draw out every call.
pub(crate) const PATIENCE: Duration = Duration::from_secs(3600);
/// For [`clear_parked`], which others wait for.
const PATIENCE_PARKED: Duration = Duration::from_secs(5 * 60);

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
    fn cost(&self) -> usize {
        let to = self.to.iter().map(|a| a.len() + ADDRESS_COST);
        LETTER_COST + self.id.len() + self.from.len() + to.sum::<usize>()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cancelled {
    /// Letters that were listed by this run.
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
    expires_at: Option<String>,
}

fn time(said: &Option<String>) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(said.as_deref()?).ok()?;
    Some(time.to_utc())
}

impl Recipient {
    /// When it is given up, if that goes by the clock.
    pub fn expires(&self) -> Option<DateTime<Utc>> {
        time(&self.expires.expires_at)
    }

    /// When its writer hears that it is late.
    pub fn notifies(&self) -> Option<DateTime<Utc>> {
        time(&self.notify_due)
    }

    /// Not through with, one way or the other. A status we don't know counts.
    pub fn is_pending(&self) -> bool {
        !matches!(&*self.status.kind, "Completed" | "PermanentFailure")
    }

    /// All three: any of them alone would let something out.
    pub fn is_parked(&self) -> bool {
        let never = time(&Some(PARKED.into()));
        [&self.retry_due, &self.notify_due, &self.expires.expires_at]
            .into_iter()
            .all(|at| time(at) >= never)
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

/// What is to be done about one letter.
enum Todo {
    /// `parked`: it waits for one of ours, and for nobody else.
    Nothing { parked: bool },
    /// Somebody outside isn't cancelled yet: all of them, those parked before too.
    Cancel(OutsideLetter),
    /// All were parked, and it waits for nobody any more.
    Finish(OutsideLetter),
}

/// `inside` of `None`: only what is parked is anybody's business.
fn todo(letter: Waits, inside: Option<&AllMailboxes>) -> Todo {
    let (mut to, mut new, mut ours) = (Vec::new(), false, false);
    let pending = letter
        .recipients
        .into_iter()
        .filter(|(_, r)| r.is_pending());
    for (address, r) in pending {
        if !r.is_parked() {
            if inside.is_none_or(|i| i.has(&address)) {
                ours = true;
                continue;
            }
            new = true;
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

/// Where a recipient is in a change to its letter.
pub(crate) fn path(address: &str) -> String {
    let escaped = address.replace('~', "~0").replace('/', "~1");
    format!("recipients/{escaped}")
}

/// The changes to a letter by path: what isn't named stays as it is.
fn wire(letter: &OutsideLetter) -> Value {
    let mut patch = Map::new();
    for address in &letter.to {
        let at = path(address);
        if !letter.stays {
            patch.insert(at, Value::Null);
            continue;
        }
        let end = serde_json::json!({"@type": "Ttl", "expiresAt": PARKED});
        patch.insert(format!("{at}/retryDue"), PARKED.into());
        patch.insert(format!("{at}/notifyDue"), PARKED.into());
        patch.insert(format!("{at}/expires"), end);
    }
    patch.into()
}

/// Cancel what waits for outside addresses in a restored disk's queue, however long that is: a portion
/// of at most [`QUEUE_PORTION`] letters is given to `list`, which must have it on disk when it returns
/// `Ok`, and **then** cancelled, and only when it is gone comes the next. On `Err` of `list` nothing
/// of that portion is touched.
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
    list: impl FnMut(Arc<Vec<OutsideLetter>>) -> F + Send,
) -> Result<Cancelled, Error>
where
    F: Future<Output = anyhow::Result<()>> + Send,
{
    in_time(PATIENCE, run(client, Some(mailboxes), list)).await
}

/// Remove the letters whose outside recipients [`cancel_outside`] parked and that no mailbox of ours
/// waits for any more. How many are left; for any time after the restore, as it touches nothing else.
/// It asks for parked letters alone, which nothing but this moves or adds to: none is passed over
/// because the rest of the queue is alive.
pub async fn clear_parked<D: Dial>(client: &Client<D>) -> Result<usize, Error> {
    let nothing = |_| std::future::ready(Ok(()));
    let done = in_time(PATIENCE_PARKED, run(client, None, nothing)).await?;
    Ok(done.parked)
}

pub(crate) async fn in_time<T>(
    most: Duration,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let done = tokio::time::timeout(most, work).await;
    done.unwrap_or_else(|_| Err(broken(format_args!("the queue took over {most:?}"))))
}

/// What one look finds from some place in the queue on.
#[derive(Default)]
struct Portion {
    cancel: Vec<OutsideLetter>,
    finish: Vec<OutsideLetter>,
    /// Letters there is nothing to do about, and how many of them have somebody parked.
    quiet: usize,
    parked: usize,
    /// Named by the queue, but not there.
    absent: BTreeSet<String>,
}

impl<D: Dial> Client<D> {
    /// The next ids of waiting letters, the first due first; or only of those with somebody parked.
    pub(crate) async fn waiting(&self, from: usize, parked: bool) -> Result<Vec<String>, Error> {
        let since = parked.then_some(PARKED);
        let answer = self.call(Op::Waiting(from, QUEUE_PORTION, since)).await?;
        let page = answer["ids"].as_array().ok_or_else(|| broken("no ids"))?;
        if page.len() > QUEUE_PORTION {
            return Err(broken("more ids than asked for"));
        }
        let ids = page.iter().map(|id| id.as_str().filter(|id| sound(id)));
        let ids: Option<Vec<String>> = ids.map(|id| id.map(str::to_string)).collect();
        let ids = ids.ok_or_else(|| broken("an id that is none"))?;
        match ids.iter().collect::<BTreeSet<_>>().len() == ids.len() {
            true => Ok(ids),
            false => Err(broken("an id told twice")),
        }
    }

    async fn portion(
        &self,
        ids: &[String],
        inside: Option<&AllMailboxes>,
    ) -> Result<Portion, Error> {
        let (mut portion, mut kept) = (Portion::default(), 0);
        for ids in ids.chunks(BATCH) {
            let mut absent: BTreeSet<&String> = ids.iter().collect();
            for letter in self.get::<Waits>(Kind::Waiting, ids).await? {
                absent.remove(&letter.id);
                if letter.recipients.len() > MAX_TO {
                    return Err(broken("a letter to more than may be"));
                }
                match todo(letter, inside) {
                    Todo::Nothing { parked } => {
                        portion.quiet += 1;
                        portion.parked += usize::from(parked);
                    }
                    Todo::Cancel(letter) => {
                        kept += letter.cost();
                        portion.cancel.push(letter);
                    }
                    Todo::Finish(letter) => {
                        kept += letter.cost();
                        portion.finish.push(letter);
                    }
                }
            }
            portion.absent.extend(absent.into_iter().cloned());
            if kept > MAX_KEPT {
                break;
            }
        }
        Ok(portion)
    }
}

async fn run<D: Dial, F>(
    client: &Client<D>,
    inside: Option<&AllMailboxes>,
    mut list: impl FnMut(Arc<Vec<OutsideLetter>>) -> F + Send,
) -> Result<Cancelled, Error>
where
    F: Future<Output = anyhow::Result<()>> + Send,
{
    let mut done = Cancelled::default();
    // Letters passed over from the queue's start on, and whether this pass changed any.
    let (mut from, mut changed) = (0, false);
    // The ids of the portion before, and how often some of them came again.
    let (mut last, mut again) = (BTreeSet::new(), 0);
    let mut absent = BTreeSet::new();
    for _ in 0..MAX_LOOKS {
        let ids = client.waiting(from, inside.is_none()).await?;
        if ids.is_empty() {
            if !changed {
                return Ok(done);
            }
            (from, changed, done.parked) = (0, false, 0);
            continue;
        }
        let portion = client.portion(&ids, inside).await?;
        // One that went since it was named has moved those behind it up: look at the place again. If
        // the queue still names it, it's an entry without a letter, and nothing to anybody.
        if !portion.absent.is_subset(&absent) {
            absent = portion.absent;
            continue;
        }
        let (cancel, finish) = (Arc::new(portion.cancel), portion.finish);
        let todo = || cancel.iter().chain(&finish);
        let ids: BTreeSet<String> = todo().map(|l| l.id.clone()).collect();
        if ids.is_empty() {
            from += portion.quiet + portion.absent.len();
            done.parked += portion.parked;
            continue;
        }
        // The same place is looked at again until there is nothing to do: what is behind moves up, and
        // a portion that isn't gone is never left for the next.
        changed = true;
        // "Done" isn't believed.
        again = match ids.is_disjoint(&last) {
            true => 0,
            false => again + 1,
        };
        if again == AGAIN {
            return Err(broken("letters for outside still wait"));
        }
        if again > 0 {
            tokio::time::sleep(PAUSE).await;
        }
        if !cancel.is_empty() {
            list(cancel.clone()).await.map_err(Error::Broken)?;
        }
        done.letters += cancel.iter().filter(|l| !last.contains(&l.id)).count();
        let mut left = todo().peekable();
        while left.peek().is_some() {
            let some = left.by_ref().take(BATCH);
            let changes = some.map(|l| (l.id.clone(), wire(l))).collect();
            match client.call(Op::ChangeWaiting(changes)).await {
                // One of them; the next look says which.
                Err(Error::Refused(_)) => {}
                said => drop(said?),
            }
        }
        last = ids;
    }
    Err(broken("the queue has no end"))
}
