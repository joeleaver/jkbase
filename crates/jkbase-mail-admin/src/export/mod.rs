//! One mailbox, read into an archive (docs/managed-mailboxes-design.md §8.5). It signs in as the
//! mailbox, with a password that can only read ([`crate::add_export_password`]).
//!
//! **No letter is left out without a word.** What was listed and couldn't be read is asked for again
//! in the next listing, and only a listing that ends with nothing missing makes the archive whole:
//! then `complete.json` comes last, and [`export`] says so. A letter that comes or goes while it runs
//! may be in the archive or not. One whose conversation is joined with another meanwhile gets a new
//! id, and may be in it twice. Events and contacts ([`dav`]) come after the letters, and the same
//! holds for them: one that is moved meanwhile may be in it twice.
//!
//! **The VM is hostile,** and can spoil its own archive only: letters, events and contacts are
//! passed on without a look, each with the length that was announced; ids, pages, bytes
//! and time are limited; the paths are ours.

mod archive;
mod dav;
mod multistatus;
#[cfg(test)]
mod tests;

pub use archive::Sink;

use crate::client::{ANCHOR_GONE, Client, Dial, Ends, Error, broken, taken};
use crate::ops::Op;
use crate::passwords::NewPassword;
use archive::{Archive, directory};
use dav::{Item, Kind};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Incoming};
use hyper::{Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;

/// For an answer, and between two pieces of a letter: a disk may be slow, but not this slow.
const STALL: Duration = Duration::from_secs(30);
/// Before the VM is asked again when it had no memory to read something for us, and for how long.
const BUSY: Duration = Duration::from_secs(1);
const BUSY_MOST: Duration = Duration::from_secs(120);
/// How often the letters are listed. The first reads nearly all, so the others take no time.
const LISTINGS: u8 = 5;
/// Ids on a page. Beyond 5000 Stalwart cuts it without a word.
const PAGE: usize = 500;
/// Letters and folders asked about at once: the answer must fit into the 1 MiB of a call.
const BATCH: usize = 50;
const MAX_FOLDERS: usize = 1000;
/// Longer than Stalwart lets a name be, 255 characters.
const MAX_FOLDER_NAME: usize = 1024;
/// Over the VM's own limit of 40 MiB, with room for what it adds on arrival. No event or contact is
/// near it.
const MAX_LETTER: u64 = 48 << 20;

/// What an export may come to.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// With events and contacts. Held in memory by id, about 40 bytes each, or by place, about 60.
    pub letters: usize,
    /// Of the archive.
    pub bytes: u64,
    /// For all of it, the sink's included. The password ends after [`crate::EXPORT_LIFE`].
    pub time: Duration,
}

/// What a whole archive has in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub letters: u64,
    /// Of the letters alone.
    pub letter_bytes: u64,
    pub folders: u64,
    pub calendars: u64,
    /// Files in them: an event with all its repetitions, or a task.
    pub events: u64,
    pub address_books: u64,
    pub contacts: u64,
}

/// Why there is no whole archive. Holds nothing the VM chose.
#[derive(Debug)]
pub enum ExportError {
    Server(Error),
    /// It never came to a listing with nothing missing; so many letters were, the last time, or so
    /// many events or contacts were missing or new.
    Unsettled(u64),
    /// More of these than the [`Limits`] allow.
    TooMuch(&'static str),
    TimeUp,
    /// The archive couldn't be put away.
    Sink(anyhow::Error),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Server(e) => write!(f, "{e}"),
            Self::Unsettled(missing) => write!(
                f,
                "the mailbox changes too fast, or something in it can't be read: \
                 {missing} missing or new after {LISTINGS} listings"
            ),
            Self::TooMuch(what) => write!(f, "too many {what} for one export"),
            Self::TimeUp => write!(f, "not done in time"),
            Self::Sink(e) => write!(f, "the archive can't be put away: {e:#}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<Error> for ExportError {
    fn from(e: Error) -> Self {
        Self::Server(e)
    }
}

/// The way into one mailbox. Never the host's own account, which could do more than read.
pub struct Reader<D> {
    client: Client<D>,
    address: String,
    account: String,
}

impl<D: Dial> Reader<D> {
    /// The mailbox `address`, whose account `account` is, with its export password.
    pub fn new(dial: D, address: &str, account: &str, password: &NewPassword) -> Self {
        Self {
            client: Client::signed_in(dial, address, password.expose(), STALL),
            address: address.into(),
            account: account.into(),
        }
    }
}

/// Read all of a mailbox into `sink`. **On any error, and if this is dropped, what `sink` got is no
/// archive.** Dropped, it leaves nothing running.
pub async fn export<D: Dial, S: Sink>(
    reader: &Reader<D>,
    limits: Limits,
    sink: &mut S,
) -> Result<Counts, ExportError> {
    if !plain(&reader.account, 64) {
        return Err(broken("an account's id that is none").into());
    }
    let run = Run {
        reader,
        archive: Archive::new(sink, limits.bytes),
        most: limits.letters,
        letters: HashMap::new(),
        items: HashMap::new(),
        folders: BTreeMap::new(),
        counts: Counts::default(),
        batches: 0,
    };
    let done = tokio::time::timeout(limits.time, run.whole()).await;
    done.unwrap_or(Err(ExportError::TimeUp))
}

/// An id the VM gave, before it goes into a path or a request.
fn plain(id: &str, most: usize) -> bool {
    let harmless = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (1..=most).contains(&id.len()) && id.bytes().all(harmless)
}

/// A letter's id: a 64-bit number, in at most 13 characters.
type Id = [u8; 16];

fn letter_id(id: &str) -> Result<Id, Error> {
    if !plain(id, 16) {
        return Err(broken("a letter's id that is none"));
    }
    let mut out = [0; 16];
    out[..id.len()].copy_from_slice(id.as_bytes());
    Ok(out)
}

/// What is known of a letter, an event or a contact.
#[derive(Default)]
struct Seen {
    /// The last listing that named it, from 1.
    listing: u8,
    /// It is in the archive.
    kept: bool,
}

struct Folder {
    number: usize,
    dir: String,
    name: String,
    parent: Option<String>,
    role: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FolderSaid {
    id: String,
    name: String,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LetterSaid {
    id: String,
    blob_id: String,
    size: u64,
    mailbox_ids: BTreeMap<String, bool>,
    #[serde(default)]
    keywords: BTreeMap<String, bool>,
    received_at: String,
}

/// One folder in `folders.json`.
#[derive(Serialize)]
struct FolderEntry<'a> {
    folder: usize,
    directory: &'a str,
    name: &'a str,
    parent: Option<usize>,
    role: Option<&'a str>,
}

/// One letter in `flags/….json`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LetterEntry {
    file: String,
    folders: Vec<usize>,
    keywords: Vec<String>,
    received_at: String,
    size: u64,
}

#[derive(Serialize)]
struct Complete {
    format: u8,
    #[serde(flatten)]
    counts: Counts,
}

struct Run<'a, D, S> {
    reader: &'a Reader<D>,
    archive: Archive<'a, S>,
    most: usize,
    letters: HashMap<Id, Seen>,
    items: HashMap<Item, Seen>,
    /// By the VM's id. One that goes meanwhile stays: letters in the archive name it.
    folders: BTreeMap<String, Folder>,
    counts: Counts,
    batches: u32,
}

impl<D: Dial, S: Sink> Run<'_, D, S> {
    async fn whole(mut self) -> Result<Counts, ExportError> {
        let mut missing = 0;
        for listing in 1..=LISTINGS {
            self.list_folders().await?;
            let settled;
            (settled, missing) = self.list_letters(listing).await?;
            if settled && missing == 0 {
                self.collections(Kind::Calendars).await?;
                self.collections(Kind::Contacts).await?;
                return self.close().await;
            }
        }
        Err(ExportError::Unsettled(missing))
    }

    /// `complete.json` after everything else.
    async fn close(mut self) -> Result<Counts, ExportError> {
        self.counts.folders = self.folders.len() as u64;
        let number = |id: &String| self.folders.get(id).map(|f| f.number);
        let mut all: Vec<_> = self.folders.values().collect();
        all.sort_by_key(|f| f.number);
        let entry = |f: &&'_ Folder| (f.number, f.parent.as_ref().and_then(number));
        let parents: Vec<_> = all.iter().map(entry).collect();
        let entries: Vec<_> = (all.iter().zip(parents))
            .map(|(f, (folder, parent))| FolderEntry {
                folder,
                directory: &f.dir,
                name: &f.name,
                parent,
                role: f.role.as_deref(),
            })
            .collect();
        self.archive.json("folders.json", &entries).await?;
        let complete = Complete {
            format: 1,
            counts: self.counts,
        };
        self.archive.finish("complete.json", &complete).await?;
        Ok(self.counts)
    }

    async fn list_folders(&mut self) -> Result<(), ExportError> {
        let account = &self.reader.account;
        let (mut ids, mut seen) = (Vec::new(), HashSet::new());
        loop {
            let page = self.page(Op::FolderIds(account, ids.len())).await?;
            let before = ids.len();
            for id in page {
                if !plain(&id, 64) {
                    return Err(broken("a folder's id that is none").into());
                }
                if seen.insert(id.clone()) {
                    ids.push(id);
                }
            }
            if ids.len() > MAX_FOLDERS {
                return Err(ExportError::TooMuch("folders"));
            }
            if ids.len() == before {
                break;
            }
        }
        for ids in ids.chunks(BATCH) {
            let list: Vec<FolderSaid> = self
                .objects(Op::Folders(account, ids), ids, |f: &FolderSaid| &f.id)
                .await?;
            for said in list {
                let long = |s: &Option<String>| s.as_ref().is_some_and(|s| s.len() > 64);
                if said.name.len() > MAX_FOLDER_NAME || long(&said.parent_id) || long(&said.role) {
                    return Err(broken("a folder not as expected").into());
                }
                let next = self.folders.len() + 1;
                let folder = self.folders.entry(said.id).or_insert_with(|| Folder {
                    number: next,
                    dir: directory(next, &said.name),
                    name: String::new(),
                    parent: None,
                    role: None,
                });
                (folder.name, folder.parent, folder.role) = (said.name, said.parent_id, said.role);
            }
            if self.folders.len() > MAX_FOLDERS {
                return Err(ExportError::TooMuch("folders"));
            }
        }
        Ok(())
    }

    /// For one more of anything that is held in memory.
    fn room(&self) -> Result<(), ExportError> {
        match self.letters.len() + self.items.len() > self.most {
            true => Err(ExportError::TooMuch("letters, events and contacts")),
            false => Ok(()),
        }
    }

    /// Go through all letters there are, and take those that aren't in the archive. Whether it got
    /// to the end, and how many it couldn't take.
    async fn list_letters(&mut self, listing: u8) -> Result<(bool, u64), ExportError> {
        let (mut after, mut missing) = (None::<String>, 0);
        loop {
            let op = Op::LetterIds(&self.reader.account, PAGE, after.as_deref());
            let page = match self.page(op).await {
                // The last one we saw is gone, and with it our place in the list.
                Err(Error::Refused(why)) if after.is_some() && why.ends_with(ANCHOR_GONE) => {
                    return Ok((false, missing));
                }
                page => page?,
            };
            if page.is_empty() {
                return Ok((true, missing));
            }
            if page.len() > PAGE {
                return Err(broken("a longer page than was asked for").into());
            }
            let (mut any, mut wanted) = (false, Vec::new());
            for id in &page {
                let seen = self.letters.entry(letter_id(id)?).or_default();
                if seen.listing != listing {
                    (seen.listing, any) = (listing, true);
                    if !seen.kept {
                        wanted.push(id.clone());
                    }
                }
            }
            self.room()?;
            // Without an end, and it doesn't count as one.
            if !any {
                return Err(broken("the list of letters goes in circles").into());
            }
            for ids in wanted.chunks(BATCH) {
                missing += self.take(ids).await?;
            }
            after = page.into_iter().next_back();
        }
    }

    /// Put these letters into the archive, and what is known of them. How many couldn't be.
    async fn take(&mut self, ids: &[String]) -> Result<u64, ExportError> {
        let op = Op::Letters(&self.reader.account, ids);
        let list: Vec<LetterSaid> = self.objects(op, ids, |l: &LetterSaid| &l.id).await?;
        let mut entries = Vec::new();
        for said in list {
            let id = letter_id(&said.id)?;
            if let Some(entry) = self.letter(said).await? {
                self.letters.entry(id).or_default().kept = true;
                entries.push(entry);
            }
        }
        if !entries.is_empty() {
            self.batches += 1;
            let path = format!("flags/{:06}.json", self.batches);
            self.archive.json(&path, &entries).await?;
        }
        Ok((ids.len() - entries.len()) as u64)
    }

    /// Put one letter into the archive. `None` if it is gone, or in a folder we don't know yet.
    async fn letter(&mut self, said: LetterSaid) -> Result<Option<LetterEntry>, ExportError> {
        let date = |b: u8| b.is_ascii_digit() || b"-:.+TZ".contains(&b);
        if !plain(&said.blob_id, 200)
            || said.received_at.len() > 40
            || !said.received_at.bytes().all(date)
        {
            return Err(broken("a letter not as expected").into());
        }
        if said.size > MAX_LETTER {
            return Err(broken("a letter larger than any can be").into());
        }
        let ids = said.mailbox_ids.iter().filter(|(_, is)| **is);
        let Some(mut folders) = ids
            .map(|(id, _)| self.folders.get(id))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        folders.sort_by_key(|f| f.number);
        let folders_dir = folders.first().map_or("0000", |f| f.dir.as_str());
        let file = format!("mail/{folders_dir}/{:09}.eml", self.counts.letters + 1);
        let folders = folders.iter().map(|f| f.number).collect();

        let Some((body, _ends)) = self.open(&said).await? else {
            return Ok(None);
        };
        self.pour(&file, said.size, body).await?;
        self.counts.letters += 1;
        self.counts.letter_bytes += said.size;
        let set = said.keywords.into_iter().filter(|(_, is)| *is);
        Ok(Some(LetterEntry {
            file,
            folders,
            keywords: set.map(|(k, _)| k).collect(),
            received_at: said.received_at,
            size: said.size,
        }))
    }

    /// `body` into the archive, as a file of `size` bytes.
    async fn pour(&mut self, file: &str, size: u64, mut body: Incoming) -> Result<(), ExportError> {
        self.archive.begin(file, size).await?;
        loop {
            let piece = tokio::time::timeout(STALL, body.frame()).await;
            let piece = piece.map_err(|_| broken("a file stopped coming"))?;
            let Some(piece) = piece else { break };
            let piece = piece.map_err(|_| broken("a file broke off"))?;
            if let Ok(piece) = piece.into_data() {
                self.archive.body(piece).await?;
            }
        }
        self.archive.end().await
    }

    /// The answer to `request`, which only reads, about `what`. The VM says 503 while the large
    /// letters that others read and send take all the memory it has for them: soon there is some again.
    async fn ask(
        &self,
        request: Request<Full<Bytes>>,
        what: &str,
    ) -> Result<(Response<Incoming>, Ends), Error> {
        let until = Instant::now() + BUSY_MOST;
        loop {
            let answer =
                tokio::time::timeout(STALL, self.reader.client.send(request.clone())).await;
            let (response, ends) =
                answer.map_err(|_| broken(format_args!("no answer about {what} in time")))??;
            if response.status() != StatusCode::SERVICE_UNAVAILABLE || Instant::now() >= until {
                return Ok((response, ends));
            }
            drop((response, ends));
            tokio::time::sleep(BUSY).await;
        }
    }

    /// The letter's bytes, announced with the length it has; `None` if it isn't there.
    async fn open(&self, said: &LetterSaid) -> Result<Option<(Incoming, Ends)>, Error> {
        let path = format!("/jmap/download/{}/{}/l", self.reader.account, said.blob_id);
        let req = Request::get(path).body(Full::new(Bytes::new()));
        let (response, ends) = self.ask(req.map_err(broken)?, "a letter").await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(None),
            other => return Err(broken(format_args!("a letter: HTTP {}", other.as_u16()))),
        }
        let body = response.into_body();
        if body.size_hint().exact() != Some(said.size) {
            return Err(broken("a letter of another length than announced"));
        }
        Ok(Some((body, ends)))
    }

    async fn page(&self, op: Op<'_>) -> Result<Vec<String>, Error> {
        let mut answer = self.reader.client.call(op).await?;
        serde_json::from_value(taken(&mut answer, "/ids")).map_err(|_| broken("no ids"))
    }

    /// The answer about `ids`: each once at most, and no other. Some may be missing.
    async fn objects<T: serde::de::DeserializeOwned>(
        &self,
        op: Op<'_>,
        ids: &[String],
        id: impl Fn(&T) -> &String,
    ) -> Result<Vec<T>, Error> {
        let mut answer = self.reader.client.call(op).await?;
        let Value::Array(list) = taken(&mut answer, "/list") else {
            return Err(broken("no list"));
        };
        let mut asked: HashSet<&String> = ids.iter().collect();
        let mut out = Vec::new();
        for object in list {
            // The error could quote what it didn't like.
            let object = serde_json::from_value(object).map_err(|_| broken("not as expected"))?;
            if !asked.remove(id(&object)) {
                return Err(broken("an answer about something else"));
            }
            out.push(object);
        }
        Ok(out)
    }
}
