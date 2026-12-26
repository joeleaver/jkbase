//! A WebDAV `multistatus` answer (RFC 4918 §14.16), as far as an export needs one: hrefs, statuses,
//! what is a collection, its name, and the token of the next page.
//!
//! The answer is the VM's, so its length is limited before it comes here, and its depth and
//! declarations here. No DTD, and no entity but the five XML has. What isn't understood is an error
//! where it could stand for something that is missing.

use crate::client::{Error, broken};
use quick_xml::NsReader;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use quick_xml::name::{Namespace, ResolveResult};

/// Stalwart needs 6.
const MAX_DEPTH: usize = 16;
/// Of namespaces, all that are in force at once; Stalwart needs 5. Looking one up goes through them.
const MAX_DECLARATIONS: usize = 32;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Multistatus {
    pub entries: Vec<Entry>,
    /// Where the next page begins (RFC 6578).
    pub token: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Entry {
    pub href: String,
    /// Said of the thing itself, instead of properties.
    pub status: Option<u16>,
    pub collection: bool,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Multistatus,
    Response,
    Href,
    Propstat,
    Prop,
    Status,
    ResourceType,
    Collection,
    DisplayName,
    SyncToken,
    Other,
}
use Tag::*;

impl Tag {
    fn of(namespace: ResolveResult<'_>, name: &str) -> Self {
        if namespace != ResolveResult::Bound(Namespace("DAV:")) {
            return Other;
        }
        match name {
            "multistatus" => Multistatus,
            "response" => Response,
            "href" => Href,
            "propstat" => Propstat,
            "prop" => Prop,
            "status" => Status,
            "resourcetype" => ResourceType,
            "collection" => Collection,
            "displayname" => DisplayName,
            "sync-token" => SyncToken,
            _ => Other,
        }
    }
}

/// One `response`, while it is read.
#[derive(Default)]
struct Open {
    hrefs: Vec<String>,
    status: Option<u16>,
    /// It has a `propstat` that was understood.
    known: bool,
    collection: bool,
    name: Option<String>,
}

/// One `propstat`: its status comes after what it is about.
#[derive(Default)]
struct Found {
    status: Option<u16>,
    collection: bool,
    name: Option<String>,
}

#[derive(Default)]
struct Parser {
    stack: Vec<Tag>,
    /// Of the element that is open, if it is one whose text counts.
    text: Option<String>,
    open: Open,
    found: Found,
    out: Multistatus,
}

fn wrong() -> Error {
    broken("a list that isn't one")
}

pub(super) fn parse(answer: &[u8]) -> Result<Multistatus, Error> {
    let answer = std::str::from_utf8(answer).map_err(|_| wrong())?;
    let mut reader = NsReader::from_str(answer);
    reader.config_mut().expand_empty_elements = true;
    let resolver = reader.resolver_mut();
    resolver.set_max_namespace_bindings(MAX_DECLARATIONS);
    let (mut parser, mut begun) = (Parser::default(), false);
    loop {
        // Its own error could quote the answer.
        let (namespace, event) = reader.read_resolved_event().map_err(|_| wrong())?;
        match event {
            Event::Start(e) => {
                let tag = Tag::of(namespace, e.local_name().as_ref());
                // One `multistatus`, and all else in it.
                if parser.stack.is_empty() && (begun || tag != Multistatus) {
                    return Err(wrong());
                }
                begun = true;
                parser.start(tag)?;
            }
            Event::End(_) => parser.end()?,
            Event::Text(t) => parser.add(&t.xml10_content())?,
            Event::CData(t) => parser.add(&t.xml10_content())?,
            Event::GeneralRef(r) => match r.resolve_char_ref().map_err(|_| wrong())? {
                Some(c) => parser.add(c.encode_utf8(&mut [0; 4]))?,
                None => parser.add(resolve_predefined_entity(&r).ok_or_else(wrong)?)?,
            },
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Eof if begun && parser.stack.is_empty() => return Ok(parser.out),
            // The end too early, a DTD, or an instruction to some program.
            _ => return Err(wrong()),
        }
    }
}

impl Parser {
    fn start(&mut self, tag: Tag) -> Result<(), Error> {
        if self.text.is_some() || self.stack.len() >= MAX_DEPTH {
            return Err(wrong());
        }
        self.stack.push(tag);
        match self.stack[..] {
            [Multistatus, Response] => self.open = Open::default(),
            [Multistatus, Response, Propstat] => self.found = Found::default(),
            [
                Multistatus,
                Response,
                Propstat,
                Prop,
                ResourceType,
                Collection,
            ] => {
                self.found.collection = true;
            }
            [Multistatus, SyncToken]
            | [Multistatus, Response, Href | Status]
            | [Multistatus, Response, Propstat, Status]
            | [Multistatus, Response, Propstat, Prop, DisplayName] => {
                self.text = Some(String::new());
            }
            _ => {}
        }
        Ok(())
    }

    fn add(&mut self, text: &str) -> Result<(), Error> {
        if let Some(sofar) = &mut self.text {
            sofar.push_str(text);
        } else if self.stack.is_empty() && !text.trim().is_empty() {
            return Err(wrong());
        }
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        let text = self.text.take().unwrap_or_default();
        match self.stack[..] {
            [Multistatus, SyncToken] => self.out.token = Some(text.trim().into()),
            [Multistatus, Response, Href] => self.open.hrefs.push(text.trim().into()),
            [Multistatus, Response, Status] => self.open.status = Some(status(&text)?),
            [Multistatus, Response, Propstat, Status] => self.found.status = Some(status(&text)?),
            [Multistatus, Response, Propstat, Prop, DisplayName] => self.found.name = Some(text),
            [Multistatus, Response, Propstat] => {
                let found = std::mem::take(&mut self.found);
                match found.status {
                    Some(200) => {
                        self.open.collection |= found.collection;
                        self.open.name = found.name.or(self.open.name.take());
                    }
                    // It has no such property.
                    Some(404) => {}
                    _ => return Err(broken("a list with something it can't tell")),
                }
                self.open.known = true;
            }
            [Multistatus, Response] => self.entry()?,
            _ => {}
        }
        self.stack.pop();
        Ok(())
    }

    fn entry(&mut self) -> Result<(), Error> {
        let open = std::mem::take(&mut self.open);
        // Several hrefs may share a status, but not properties.
        if open.known == open.status.is_some()
            || open.hrefs.is_empty()
            || (open.known && open.hrefs.len() > 1)
        {
            return Err(wrong());
        }
        let mut name = open.name;
        self.out
            .entries
            .extend(open.hrefs.into_iter().map(|href| Entry {
                href,
                status: open.status,
                collection: open.collection,
                name: name.take(),
            }));
        Ok(())
    }
}

/// `HTTP/1.1 200 OK`
fn status(line: &str) -> Result<u16, Error> {
    let mut words = line.split_ascii_whitespace();
    let http = words.next().is_some_and(|w| w.starts_with("HTTP/"));
    let code = words.next().filter(|w| http && w.len() == 3);
    code.and_then(|w| w.parse().ok()).ok_or_else(wrong)
}

#[cfg(test)]
#[path = "tests/multistatus.rs"]
mod tests;
