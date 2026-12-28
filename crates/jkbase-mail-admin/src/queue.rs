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
use crate::ops::{Kind, Op};
use crate::reconcile::{Access, Wanted};
use chrono::{DateTime, Utc};
use jkbase_common::mailbox::INTERNAL_DOMAIN;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

/// When a parked recipient is due: never. Also how one is known again.
pub(crate) const PARKED: &str = "2200-01-01T00:00:00Z";
/// Letters asked for, and changed, at once. One with its 50 recipients is about 30 KiB, an answer at
/// most 1 MiB.
pub(crate) const BATCH: usize = 10;
/// Of ids and addresses kept in memory, as all is listed before anything is changed: twice what
/// 10,000 letters to 50 people take.
const MAX_KEPT: usize = 32 << 20;
/// The whole queue is looked at again until nothing is left to do, this often at most.
pub(crate) const ROUNDS: usize = 5;
/// Before the next look, if the VM said no to something.
pub(crate) const PAUSE: Duration = Duration::from_secs(1);
/// For all of it: a VM can draw out every call.
const PATIENCE: Duration = Duration::from_secs(20 * 60);

/// A letter that waits for outside addresses. **The guest's words**, bounded by the size of an answer
/// alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideLetter {
    /// The VM's id of it.
    pub id: String,
    /// The envelope's sender; `<>` for an automatic one.
    pub from: String,
    pub queued_at: Option<DateTime<Utc>>,
    /// The outside addresses it won't go to any more.
    pub to: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cancelled {
    /// Letters that were listed.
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

/// The addresses that are the project's own: those of every mailbox but one about to be purged. **An
/// address on its domain that no mailbox has is outside:** nobody waits for that letter, trying it
/// would send its writer a failure notice, and once the domain is gone it would leave the VM.
pub(crate) struct Inside(BTreeSet<String>);

impl Inside {
    pub fn new(wanted: &[Wanted]) -> Self {
        let kept = wanted.iter().filter(|w| w.access != Access::Purge);
        let all = kept.flat_map(|w| std::iter::once(&w.address).chain(&w.aliases));
        Self(all.map(|a| a.to_ascii_lowercase()).collect())
    }

    pub fn has(&self, address: &str) -> bool {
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
#[derive(Default)]
struct Todo {
    /// Taken out, and the letter with them.
    out: Vec<String>,
    park: Vec<String>,
    /// It waits for one of ours, and nothing is to be done now.
    waits: bool,
}

/// `inside` of `None`: only what is parked is anybody's business.
fn todo(letter: &Waits, inside: Option<&Inside>) -> (Todo, Vec<String>) {
    let (mut parked, mut outside, mut ours) = (Vec::new(), Vec::new(), false);
    for (address, r) in letter.recipients.iter().filter(|(_, r)| r.is_pending()) {
        if r.is_parked() {
            parked.push(address.clone());
        } else if inside.is_some_and(|i| !i.has(address)) {
            outside.push(address.clone());
        } else {
            ours = true;
        }
    }
    let new = outside.clone();
    let mut todo = Todo::default();
    if ours {
        todo.waits = !parked.is_empty() || !outside.is_empty();
        todo.park = outside;
    } else {
        todo.out = parked;
        todo.out.extend(outside);
    }
    (todo, new)
}

/// Where a recipient is in a change to its letter.
pub(crate) fn path(address: &str) -> String {
    let escaped = address.replace('~', "~0").replace('/', "~1");
    format!("recipients/{escaped}")
}

impl Todo {
    fn is_nothing(&self) -> bool {
        self.out.is_empty() && self.park.is_empty()
    }

    /// As changes to the letter by path: what isn't named stays as it is.
    fn wire(&self) -> Value {
        let mut patch = Map::new();
        for address in &self.out {
            patch.insert(path(address), Value::Null);
        }
        for address in &self.park {
            let at = path(address);
            let end = serde_json::json!({"@type": "Ttl", "expiresAt": PARKED});
            patch.insert(format!("{at}/retryDue"), PARKED.into());
            patch.insert(format!("{at}/notifyDue"), PARKED.into());
            patch.insert(format!("{at}/expires"), end);
        }
        patch.into()
    }
}

/// Cancel what waits for outside addresses in a restored disk's queue: `wanted` is all mailboxes of
/// the project. `list` gets all the letters **before** the first is cancelled, with all their
/// outside recipients, and must have them on disk when it returns `Ok`; on `Err` nothing is touched.
/// It is called again only for letters that a later look finds.
///
/// `Ok` only once a look at the whole queue found nothing left. May be cut off anywhere and called
/// again: a letter that was listed and not yet cancelled is listed again, one parked isn't. Nothing
/// may bring the VM new mail meanwhile, and a restored VM must be started with sending held back, or
/// what is due goes out, or fails and is reported to its writer, before anybody can call this.
pub async fn cancel_outside<D: Dial, F>(
    client: &Client<D>,
    wanted: &[Wanted],
    list: impl FnMut(Vec<OutsideLetter>) -> F + Send,
) -> Result<Cancelled, Error>
where
    F: Future<Output = anyhow::Result<()>> + Send,
{
    in_time(run(client, Some(&Inside::new(wanted)), list)).await
}

/// Remove the letters whose outside recipients [`cancel_outside`] parked and that no mailbox of ours
/// waits for any more. How many are left; for any time after the restore, as it touches nothing else.
pub async fn clear_parked<D: Dial>(client: &Client<D>) -> Result<usize, Error> {
    let nothing = |_| std::future::ready(Ok(()));
    Ok(in_time(run(client, None, nothing)).await?.parked)
}

pub(crate) async fn in_time<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let done = tokio::time::timeout(PATIENCE, work).await;
    done.unwrap_or_else(|_| Err(broken(format_args!("the queue took over {PATIENCE:?}"))))
}

async fn run<D: Dial, F>(
    client: &Client<D>,
    inside: Option<&Inside>,
    mut list: impl FnMut(Vec<OutsideLetter>) -> F + Send,
) -> Result<Cancelled, Error>
where
    F: Future<Output = anyhow::Result<()>> + Send,
{
    // By id: a letter that takes more than one round is one letter.
    let mut listed = BTreeSet::new();
    for _ in 0..ROUNDS {
        let (mut parked, mut kept, mut refused) = (0, 0, false);
        let (mut letters, mut todos) = (Vec::new(), Vec::new());
        for ids in client.ids(Kind::Waiting).await?.chunks(BATCH) {
            for letter in client.get::<Waits>(Kind::Waiting, ids).await? {
                let (todo, to) = todo(&letter, inside);
                parked += usize::from(todo.waits);
                if todo.is_nothing() {
                    continue;
                }
                let addresses = todo.out.iter().chain(&todo.park);
                kept += letter.id.len() + letter.return_path.len();
                kept += addresses.map(String::len).sum::<usize>();
                if kept > MAX_KEPT {
                    return Err(broken("the queue is too much to keep"));
                }
                if !to.is_empty() && listed.insert(letter.id.clone()) {
                    letters.push(OutsideLetter {
                        id: letter.id.clone(),
                        from: letter.return_path,
                        queued_at: time(&letter.created_at),
                        to,
                    });
                }
                todos.push((letter.id, todo));
            }
        }
        if !letters.is_empty() {
            list(letters).await.map_err(Error::Broken)?;
        }
        for some in todos.chunks(BATCH) {
            let changes = some.iter().map(|(id, t)| (id.clone(), t.wire()));
            // What it says of it doesn't count: the next look does. A letter that went meanwhile is
            // refused too.
            match client.call(Op::ChangeWaiting(changes.collect())).await {
                Err(Error::Refused(_)) => refused = true,
                said => drop(said?),
            }
        }
        if todos.is_empty() {
            return Ok(Cancelled {
                letters: listed.len(),
                parked,
            });
        }
        if refused {
            tokio::time::sleep(PAUSE).await;
        }
    }
    Err(broken("letters for outside still wait"))
}
