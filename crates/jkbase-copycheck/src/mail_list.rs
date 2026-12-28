//! What a mailbox holds, listed page by page.
//!
//! **An answer may be too large in three ways**, all met alike ([`Server::call_unless_large`]): the
//! server says so of too many ids; it has no memory for the answer, which it calls "unavailable" as
//! any fault of its own, so that its log must have why; or it gives more than [`MOST_SAID`]. Then
//! half as many are asked for, down to one, and after each page given twice as many. Lists of ids
//! are asked for in the same way. So whatever a server answers, a kind of which it lists N takes at
//! most 4N + 22 questions, 2N + 14 of them for the ids: each page given is one thing or more, and
//! makes room for one refusal. No server ends the lists of ids for us: one that never does is ended
//! by the host, with the VM, as is one that doesn't answer.
//!
//! **One thing too large by itself** is there, was read with the whole store, and wasn't looked at.
//! It is counted, the words say so, and the copy isn't said to be seen whole. It can't end the
//! check: an event anybody may send as an invitation could then keep a mailbox from ever being
//! confirmed. For what has a body, the check does end: see `letters`.
//!
//! **Why each kind ends**, by the largest the server takes (512 KiB for an event, a contact or an
//! invitation; it reserves six times what it stored, of its 64 MiB):
//! - letters, queued letters, files, filter scripts: ids of a fixed length, whatever they name.
//! - `CalendarEvent`, `ContactCard`: refused for memory by the page, by itself only if stored at
//!   over 10 MiB, as one of nothing but tiny values may be. The answer is a title or a name.
//! - `CalendarEventNotification`: the server counts no memory for these. It is asked for the
//!   comment, which it takes from the whole of the notice, and not for the event, which would
//!   give all of it back. A comment is below 512 KiB, six times that in JSON, so by itself it is
//!   never too large, and a first page of [`NOTICES`] is what the VM has memory for.
//! - `Mailbox`, `EmailSubmission`: a name, a time.
//! - `Identity`, `VacationResponse`: not by page. One for each address of a mailbox, and one.

use super::*;
use crate::http::Said;

/// What one answer of the server may be.
pub(super) const MOST_SAID: u64 = 64 << 20;
/// The server's own limits on one page.
pub(super) const IDS: usize = 5000;
pub(super) const LETTERS: usize = 500;
const NOTICES: usize = 100;
/// What else a mailbox holds, each with something the server must decode the whole of it to answer,
/// and how many are asked for first. Listing them reads the calendars and address books they are in.
pub(super) const DECODED: [(&str, &str, usize); 5] = [
    ("Mailbox", "name", LETTERS),
    ("CalendarEvent", "title", LETTERS),
    ("CalendarEventNotification", "comment", NOTICES),
    ("ContactCard", "name", LETTERS),
    ("EmailSubmission", "sendAt", LETTERS),
];
/// As [`DECODED`], of an account's few that the server gives all at once and has no query for. It
/// makes an identity where there is none. `ParticipantIdentity` isn't here: of those the server
/// shows whoever asks its own, whatever the account asked for.
pub(super) const AT_ONCE: [(&str, &str); 2] =
    [("Identity", "name"), ("VacationResponse", "subject")];
pub(super) const TOO_LARGE: &str = "it holds something too large for the mail server to list";
/// How the server's log names an answer it had no memory for.
const NO_MEMORY: &[u8] = b"limit.memory-budget";

/// Of the things of one kind that are listed.
#[derive(Default)]
pub(super) struct Listed {
    /// Not held.
    pub unheld: usize,
    /// Held, and not given out even alone.
    pub too_large: usize,
}

impl Server {
    /// Every object of one kind, page by page, `most` at first: nothing changes meanwhile.
    pub(super) fn each(
        &self,
        kind: &str,
        of: &Value,
        asked: &[&str],
        most: usize,
        look: &mut dyn FnMut(&Value) -> Result<(), Stop>,
    ) -> Result<Listed, Stop> {
        let (mut place, mut page, mut listed) = (0, most, Listed::default());
        let mut most_ids = IDS;
        let method = format!("{kind}/get");
        loop {
            let ids = self.ids(&format!("{kind}/query"), of.clone(), place, &mut most_ids)?;
            if ids.is_empty() {
                return Ok(listed);
            }
            place += ids.len();
            let mut left = &ids[..];
            while !left.is_empty() {
                let (now, rest) = left.split_at(page.min(left.len()));
                let mut args = of.clone();
                args["ids"] = json!(now);
                args["properties"] = json!(asked);
                match self.call_unless_large(&method, &args)? {
                    None if now.len() > 1 => {
                        page = now.len() / 2;
                        continue;
                    }
                    None => listed.too_large += 1,
                    Some(said) => {
                        let list = said["list"].as_array().ok_or_else(odd)?;
                        let named: HashSet<&str> =
                            list.iter().filter_map(|l| l["id"].as_str()).collect();
                        listed.unheld +=
                            now.iter().filter(|id| !named.contains(id.as_str())).count();
                        list.iter().try_for_each(&mut *look)?;
                        page = (page * 2).min(most);
                    }
                }
                left = rest;
            }
        }
    }

    /// One page of a query's ids, from `place` on; none after the last. `most` are asked for, and
    /// it is left as what to ask for next.
    pub(super) fn ids(
        &self,
        method: &str,
        mut args: Value,
        place: usize,
        most: &mut usize,
    ) -> Result<Vec<String>, Stop> {
        args["position"] = json!(place);
        while *most > 0 {
            args["limit"] = json!(*most);
            if let Some(said) = self.call_unless_large(method, &args)? {
                *most = (*most * 2).min(IDS);
                let ids = said["ids"].as_array().ok_or_else(odd)?;
                let id = |v: &Value| v.as_str().map(String::from).ok_or_else(odd);
                return ids.iter().map(id).collect();
            }
            *most /= 2;
        }
        Err(unsure(TOO_LARGE))
    }

    pub(super) fn post(&self, method: &str, args: &Value) -> Result<Said> {
        let using = [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission",
            "urn:ietf:params:jmap:sieve",
            "urn:ietf:params:jmap:vacationresponse",
            "urn:ietf:params:jmap:calendars",
            "urn:ietf:params:jmap:contacts",
            "urn:ietf:params:jmap:filenode",
            "urn:stalwart:jmap",
        ];
        let body = json!({ "using": using, "methodCalls": [[method, args, "0"]] });
        http::ask(self.at, AUTH, "POST", "/jmap/", &body.to_string())
    }

    pub(super) fn call(&self, method: &str, args: &Value) -> Result<Value, Stop> {
        self.call_unless_large(method, args)?
            .ok_or_else(|| unsure(TOO_LARGE))
    }

    /// `None` if the answer is more than the server gives at once, or than is read here.
    fn call_unless_large(&self, method: &str, args: &Value) -> Result<Option<Value>, Stop> {
        let said = self.post(method, args).context("asking the mail server")?;
        // Counted, as not every answer says how long it is.
        let mut body = said.body.take(self.most_said + 1);
        let mut v: Value = serde_json::from_reader(&mut body).unwrap_or_default();
        let large = body.limit() == 0;
        // By index, what isn't there would be a panic to take.
        let mut take = |at| v.pointer_mut(at).map(Value::take).unwrap_or_default();
        let (name, answer) = (take("/methodResponses/0/0"), take("/methodResponses/0/1"));
        if !large && said.code == 200 && name == method {
            return Ok(Some(answer));
        }
        if let Some(found) = self.found() {
            return Err(found);
        }
        match answer["type"].as_str() {
            _ if said.code != 200 => self.why_not(false),
            _ if large => Ok(None),
            Some("requestTooLarge") => Ok(None),
            said => self.why_not(said == Some("serverUnavailable")),
        }
    }

    /// Why something couldn't be listed: `None` if it was for memory, where that `may_be`. The
    /// server writes its log beside its answers, not before.
    fn why_not(&self, may_be: bool) -> Result<Option<Value>, Stop> {
        let end = Instant::now() + LATE;
        loop {
            if let Some(found) = self.found() {
                return Err(found);
            }
            if may_be && self.had_no_memory()? {
                return Ok(None);
            }
            if Instant::now() >= end {
                return Err(unsure("the mail server couldn't list something it holds"));
            }
            std::thread::sleep(PAUSE);
        }
    }

    /// Whether its log has one more answer it had no memory for than was looked for here: it has
    /// a line for each.
    pub(super) fn had_no_memory(&self) -> Result<bool> {
        let mut f = File::open(&self.log).context("the mail server's log")?;
        f.seek(SeekFrom::Start(self.refusals.get()))?;
        let mut text = Vec::new();
        f.take(MOST_LIST).read_to_end(&mut text)?;
        let at = text.windows(NO_MEMORY.len()).position(|w| w == NO_MEMORY);
        if let Some(at) = at {
            let next = self.refusals.get() + (at + NO_MEMORY.len()) as u64;
            self.refusals.set(next);
        }
        Ok(at.is_some())
    }
}
