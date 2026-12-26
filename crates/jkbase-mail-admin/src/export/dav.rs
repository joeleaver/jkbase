//! The mailbox's calendars and address books, over CalDAV and CardDAV: JMAP gives them only
//! converted. `PROPFIND` names the collections, `REPORT sync-collection` (RFC 6578) what is in one,
//! since a `PROPFIND` ends at 2000, and `GET` brings each event and contact.
//!
//! **An href is the VM's.** It is taken apart into the names in it, and a request goes only to a path
//! made of our own prefix and those names, so to this mailbox's own collections. Collections of
//! others that are listed beside them, because they are shared, are left out.
//!
//! An event has no id that stays when it is moved, so one may slip from a calendar that isn't read
//! yet into one that was. Hence the end is a listing that brings nothing new, and never the first:
//! where that finds nothing, something may have moved behind it.

use super::archive::directory;
use super::{
    Dial, ExportError, LISTINGS, MAX_FOLDER_NAME, MAX_FOLDERS, MAX_LETTER, Run, STALL, Sink,
};
use crate::client::{Error, MAX_ANSWER, broken};
use crate::export::multistatus::{Multistatus, parse};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Bytes};
use hyper::header::CONTENT_TYPE;
use hyper::{Method, Request, StatusCode};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// One name in a path, encoded. Clients choose them, and Stalwart has no limit of its own.
const MAX_NAME: usize = 4096;
/// Events on a page: with two of the longest names each, and little to escape, it still fits into
/// `MAX_ANSWER`.
pub(super) const ITEMS_PAGE: usize = 100;
const MAX_TOKEN: usize = 1024;
/// All but what RFC 3986 calls unreserved.
const RESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const COLLECTIONS: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <D:propfind xmlns:D=\"DAV:\"><D:prop><D:resourcetype/><D:displayname/></D:prop></D:propfind>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Calendars,
    Contacts,
}

impl Kind {
    fn root(self) -> &'static str {
        match self {
            Self::Calendars => "/dav/cal/",
            Self::Contacts => "/dav/card/",
        }
    }

    /// Of the archive.
    fn dir(self) -> &'static str {
        match self {
            Self::Calendars => "calendars",
            Self::Contacts => "contacts",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Calendars => "ics",
            Self::Contacts => "vcf",
        }
    }

    /// Too many of its collections.
    fn many(self) -> &'static str {
        match self {
            Self::Calendars => "calendars",
            Self::Contacts => "address books",
        }
    }
}

/// An event or contact, by its place. A digest since a place may have hundreds of bytes.
pub(super) type Item = [u8; 32];

fn item(kind: Kind, collection: usize, name: &str) -> Item {
    let mut hash = Sha256::new();
    hash.update([kind as u8]);
    hash.update((collection as u64).to_be_bytes());
    hash.update(name);
    hash.finalize().into()
}

/// A calendar or address book.
struct Collection {
    number: usize,
    dir: String,
    name: String,
}

/// The same in `calendars.json` and `contacts.json`.
#[derive(Serialize)]
struct CollectionEntry<'a> {
    number: usize,
    directory: &'a str,
    name: &'a str,
}

/// What an href names, in the VM's own spelling.
#[derive(Debug, PartialEq, Eq)]
enum Place<'a> {
    /// What holds the mailbox's collections.
    Home,
    Collection(&'a str),
    Item(&'a str, &'a str),
    /// Of another account.
    Elsewhere,
}

/// `None` if it is no path of this kind at all.
fn place<'a>(kind: Kind, address: &str, href: &'a str) -> Option<Place<'a>> {
    let path = href.strip_prefix(kind.root())?;
    let mut names = path.strip_suffix('/').unwrap_or(path).split('/');
    let account = names.next().filter(|n| harmless(n))?;
    let rest = [names.next(), names.next()];
    if names.next().is_some() || !rest.iter().flatten().all(|n| harmless(n)) {
        return None;
    }
    if !(percent_decode_str(account).decode_utf8()).is_ok_and(|a| a.eq_ignore_ascii_case(address)) {
        return Some(Place::Elsewhere);
    }
    Some(match rest {
        [Some(collection), Some(item)] => Place::Item(collection, item),
        [Some(collection), None] => Place::Collection(collection),
        _ => Place::Home,
    })
}

/// A name that is one part of a path, however often it is decoded on the way.
fn harmless(name: &str) -> bool {
    let bytes = name.as_bytes();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%".contains(&b);
    let hex = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_hexdigit);
    let mut escapes = bytes.iter().enumerate().filter(|(_, b)| **b == b'%');
    let decoded: Vec<u8> = percent_decode_str(name).collect();
    (1..=MAX_NAME).contains(&name.len())
        && bytes.iter().all(|b| plain(*b))
        && escapes.all(|(at, _)| hex(at + 1) && hex(at + 2))
        && !decoded.iter().any(|b| *b == b'/' || b.is_ascii_control())
        && !matches!(&decoded[..], b"." | b"..")
}

fn page_of(token: &str) -> String {
    let token = quick_xml::escape::escape(token);
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:sync-collection xmlns:D=\"DAV:\">\
         <D:sync-token>{token}</D:sync-token><D:sync-level>1</D:sync-level>\
         <D:limit><D:nresults>{ITEMS_PAGE}</D:nresults></D:limit>\
         <D:prop><D:resourcetype/></D:prop></D:sync-collection>"
    )
}

impl<D: Dial, S: Sink> Run<'_, D, S> {
    /// All collections of this kind and what is in them, and then their names.
    pub(super) async fn collections(&mut self, kind: Kind) -> Result<(), ExportError> {
        let mut known = BTreeMap::new();
        let mut open = 0;
        for listing in 1..=LISTINGS {
            open = 0;
            for name in self.list_collections(kind, &mut known).await? {
                let number = known[&name].number;
                let dir = known[&name].dir.clone();
                let into = (kind, name.as_str(), number, dir.as_str());
                open += self.list_items(into, listing).await?;
            }
            if open == 0 && listing > 1 {
                return self.names(kind, known).await;
            }
        }
        Err(ExportError::Unsettled(open))
    }

    async fn names(
        &mut self,
        kind: Kind,
        known: BTreeMap<String, Collection>,
    ) -> Result<(), ExportError> {
        let count = known.len() as u64;
        match kind {
            Kind::Calendars => self.counts.calendars = count,
            Kind::Contacts => self.counts.address_books = count,
        }
        let mut all: Vec<_> = known.values().collect();
        all.sort_by_key(|c| c.number);
        let entries: Vec<_> = (all.iter())
            .map(|c| CollectionEntry {
                number: c.number,
                directory: &c.dir,
                name: &c.name,
            })
            .collect();
        let path = format!("{}.json", kind.dir());
        self.archive.json(&path, &entries).await
    }

    fn home(&self, kind: Kind) -> String {
        let address = utf8_percent_encode(&self.reader.address, RESERVED);
        format!("{}{address}/", kind.root())
    }

    /// The collections there are now, in the VM's spelling. One that goes later stays `known`: what
    /// was in it may be in the archive.
    async fn list_collections(
        &self,
        kind: Kind,
        known: &mut BTreeMap<String, Collection>,
    ) -> Result<BTreeSet<String>, ExportError> {
        let home = self.home(kind);
        let answer = self.multistatus("PROPFIND", &home, COLLECTIONS.into());
        let answer = answer.await?;
        let answer = answer.ok_or_else(|| broken("no calendars or contacts at all"))?;
        let (mut now, mut whole) = (BTreeSet::new(), false);
        for entry in answer.entries {
            let place = place(kind, &self.reader.address, &entry.href);
            let place = place.ok_or_else(|| broken("a calendar at no place of one"))?;
            let name = match (place, entry.status) {
                (Place::Elsewhere, _) => continue,
                (_, Some(507)) => return Err(ExportError::TooMuch(kind.many())),
                // Gone while it was listed.
                (Place::Collection(_), Some(404)) => continue,
                (Place::Home, None) => {
                    whole = true;
                    continue;
                }
                (Place::Collection(name), None) if entry.collection => name,
                _ => return Err(broken("a list of calendars not as expected").into()),
            };
            let shown = entry.name.filter(|n| !n.trim().is_empty());
            let shown =
                shown.unwrap_or_else(|| percent_decode_str(name).decode_utf8_lossy().into_owned());
            if shown.len() > MAX_FOLDER_NAME {
                return Err(broken("a calendar's name that is too long").into());
            }
            let number = known.len() + 1;
            let collection = known.entry(name.into()).or_insert_with(|| Collection {
                number,
                dir: directory(number, &shown),
                name: String::new(),
            });
            collection.name = shown;
            now.insert(name.to_string());
            if known.len() > MAX_FOLDERS {
                return Err(ExportError::TooMuch(kind.many()));
            }
        }
        // Without it nothing says that the others weren't left out for being another's.
        if !whole {
            return Err(broken("a list of calendars that isn't the mailbox's").into());
        }
        Ok(now)
    }

    /// Go through one collection and take what isn't in the archive. How much of it was new, or
    /// couldn't be taken.
    async fn list_items(
        &mut self,
        (kind, collection, number, dir): (Kind, &str, usize, &str),
        listing: u8,
    ) -> Result<u64, ExportError> {
        let path = format!("{}{collection}/", self.home(kind));
        let (mut token, mut open) = (String::new(), 0);
        loop {
            let page = self.multistatus("REPORT", &path, page_of(&token)).await?;
            let Some(page) = page else {
                // It went since it was listed, and what was in it may be elsewhere now.
                return Ok(open + 1);
            };
            let (mut any, mut more, mut wanted) = (false, false, Vec::new());
            for entry in page.entries {
                let place = place(kind, &self.reader.address, &entry.href);
                let name = match (place, entry.status) {
                    (Some(Place::Collection(c)), Some(507)) if c == collection => {
                        more = true;
                        continue;
                    }
                    (Some(Place::Collection(c)), None) if c == collection => continue,
                    (Some(Place::Item(c, _)), Some(404)) if c == collection => continue,
                    (Some(Place::Item(c, name)), None) if c == collection && !entry.collection => {
                        name
                    }
                    _ => return Err(broken("what is in a calendar, not as expected").into()),
                };
                let id = item(kind, number, name);
                let seen = self.items.entry(id).or_default();
                if seen.listing != listing {
                    (seen.listing, any) = (listing, true);
                    if !seen.kept {
                        wanted.push((id, format!("{path}{name}")));
                    }
                }
            }
            self.room()?;
            for (id, path) in wanted {
                open += 1;
                if self.item(kind, dir, &path).await? {
                    self.items.entry(id).or_default().kept = true;
                }
            }
            if !more {
                return Ok(open);
            }
            let next = page.token.filter(|t| (1..=MAX_TOKEN).contains(&t.len()));
            token = next.ok_or_else(|| broken("a page of a calendar without a next one"))?;
            // Without an end, and it doesn't count as one.
            if !any {
                return Err(broken("the list of a calendar goes in circles").into());
            }
        }
    }

    /// Put one event or contact into the archive. `false` if it is gone.
    async fn item(&mut self, kind: Kind, dir: &str, path: &str) -> Result<bool, ExportError> {
        let request = Request::get(path).body(Full::new(Bytes::new()));
        let answer = self.reader.client.send(request.map_err(broken)?);
        let answer = tokio::time::timeout(STALL, answer).await;
        let (response, _ends) =
            answer.map_err(|_| broken("no answer about an event or contact"))??;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(false),
            other => return Err(refused(other).into()),
        }
        let body = response.into_body();
        // Its size wasn't announced before: what the VM lists is that of another version of vCard.
        let size = body.size_hint().exact().filter(|s| *s <= MAX_LETTER);
        let size =
            size.ok_or_else(|| broken("an event or contact without a length, or too large"))?;
        let number = 1 + *self.count(kind);
        let (top, extension) = (kind.dir(), kind.extension());
        let file = format!("{top}/{dir}/{number:09}.{extension}");
        self.pour(&file, size, body).await?;
        *self.count(kind) = number;
        Ok(true)
    }

    fn count(&mut self, kind: Kind) -> &mut u64 {
        match kind {
            Kind::Calendars => &mut self.counts.events,
            Kind::Contacts => &mut self.counts.contacts,
        }
    }

    /// `None` if there is nothing at `path`.
    async fn multistatus(
        &self,
        method: &str,
        path: &str,
        body: String,
    ) -> Result<Option<Multistatus>, Error> {
        let request = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).map_err(broken)?)
            .uri(path)
            .header(CONTENT_TYPE, "application/xml; charset=utf-8")
            // A report's own body says how deep it goes.
            .header("depth", if method == "PROPFIND" { "1" } else { "0" })
            .body(Full::new(Bytes::from(body)))
            .map_err(broken)?;
        let answer = async {
            let (response, _ends) = self.reader.client.send(request).await?;
            match response.status() {
                StatusCode::MULTI_STATUS => {}
                StatusCode::NOT_FOUND => return Ok(None),
                other => return Err(refused(other)),
            }
            let answer = Limited::new(response.into_body(), MAX_ANSWER)
                .collect()
                .await;
            let answer = answer.map_err(|_| broken("a list that broke off or is too large"))?;
            parse(&answer.to_bytes()).map(Some)
        };
        let answer = tokio::time::timeout(STALL, answer).await;
        answer.unwrap_or_else(|_| Err(broken("no list of calendars or contacts in time")))
    }
}

/// What an HTTP status means that is none we go on with.
fn refused(status: StatusCode) -> Error {
    match status {
        StatusCode::FORBIDDEN => Error::Refused("calendars and contacts: forbidden".into()),
        other => broken(format_args!(
            "calendars or contacts: HTTP {}",
            other.as_u16()
        )),
    }
}

#[cfg(test)]
#[path = "tests/dav_places.rs"]
mod tests;
