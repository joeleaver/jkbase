//! The ids of other messages that a message names in `In-Reply-To` and `References`, and the other
//! half of their pairs put in place (docs/managed-mailboxes-design.md §6.4). The pairs are the
//! server's ([`jkbase_common::mail_letter_ids`]); only the edge reads mail (P0-MBX-8).
//!
//! **Whatever goes wrong, the message goes as it is.** The server is asked once, and not for long;
//! an id it doesn't know stays, and so does one whose other half would make its line too long.
//!
//! **The headers are a stranger's.** Nothing is unfolded or understood: an id is what stands between
//! two brackets on one line. Exactly those bytes are replaced, by an id that can end neither the
//! brackets nor the line, so no other field can come of it. At most [`MAX_PLACES`] are, each by at
//! most [`MAX_LETTER_ID`] bytes and a host.

use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Range;
use std::time::Duration;

use jkbase_common::mail_letter_ids::*;

use crate::inbound::auth::split_fields;
use crate::inbound::mailbox::headers::name;
use crate::policy::PolicyError;

/// How long a message waits for the answer.
pub(crate) const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// Each id once in either header.
const MAX_PLACES: usize = 2 * MAX_LETTER_IDS;
/// RFC 5322's longest line, without its end.
const MAX_LINE: usize = 998;
/// What the provider's `Message-ID`s end in, after a word for the region.
const PROVIDER_HOST: &str = ".amazonses.com";

/// The host of the provider's `Message-ID`s in `region`.
pub(crate) fn provider_host(region: &str) -> String {
    let word = match region {
        "us-east-1" => "email",
        other => other,
    };
    format!("{word}{PROVIDER_HOST}")
}

/// The provider's own id in a `Message-ID` that looks like one of its, from any region: which ones
/// are ours, the server knows.
pub(crate) fn provider_part(id: &str) -> Option<String> {
    let (own, host) = id.rsplit_once('@')?;
    let word = host.len().checked_sub(PROVIDER_HOST.len())?;
    let theirs = host
        .get(word..)
        .is_some_and(|h| h.eq_ignore_ascii_case(PROVIDER_HOST));
    (theirs && is_provider_id(own)).then(|| own.to_string())
}

/// The ids named in a header block, as they are to be asked about.
#[derive(Debug, Default)]
pub(crate) struct Named {
    /// Different ones, the most telling first.
    pub ids: Vec<String>,
    /// Where each stands, between its brackets, and which of `ids` it is.
    places: Vec<(Range<usize>, usize)>,
}

impl Named {
    /// Those in `head` that `asked` has a name for. If there are too many: `In-Reply-To` before
    /// `References`, and of those the last ones, which are the nearest.
    pub fn find(head: &[u8], asked: impl Fn(&str) -> Option<String>) -> Self {
        let (mut replied, mut references) = (Vec::new(), Vec::new());
        let mut at = 0;
        for field in split_fields(head).0 {
            let Some(name) = name(field) else {
                at += field.len();
                continue;
            };
            if name.eq_ignore_ascii_case(b"in-reply-to") {
                bracketed(field, at, &mut replied);
            } else if name.eq_ignore_ascii_case(b"references") {
                bracketed(field, at, &mut references);
            }
            at += field.len();
        }
        let mut out = Self::default();
        for place in replied.into_iter().chain(references.into_iter().rev()) {
            let id = std::str::from_utf8(&head[place.clone()]).ok();
            let Some(id) = id.filter(|i| is_letter_id(i)).and_then(&asked) else {
                continue;
            };
            let n = match out.ids.iter().position(|i| *i == id) {
                Some(n) => n,
                None if out.ids.len() == MAX_LETTER_IDS => continue,
                None => {
                    out.ids.push(id);
                    out.ids.len() - 1
                }
            };
            out.places.push((place, n));
            if out.places.len() == MAX_PLACES {
                break;
            }
        }
        out.places.sort_by_key(|(place, _)| place.start);
        out
    }

    /// `head` with `other` of each id in its place; `None` if nothing changes.
    pub fn replaced(&self, head: &[u8], other: impl Fn(&str) -> Option<String>) -> Option<Vec<u8>> {
        let others: Vec<Option<String>> = self.ids.iter().map(|i| other(i)).collect();
        let others: Vec<_> = others
            .into_iter()
            .map(|o| o.filter(|o| is_letter_id(o)))
            .collect();
        let mut out = Vec::with_capacity(head.len());
        let mut done = 0;
        // The line that the last place was on: where it ends, and how long it is by now.
        let (mut line_end, mut line_len) = (0, 0);
        for (place, n) in &self.places {
            let Some(new) = &others[*n] else { continue };
            if place.start >= line_end {
                let start = find(&head[done..place.start], true).map_or(done, |i| done + i + 2);
                line_end = find(&head[place.end..], false).map_or(head.len(), |i| place.end + i);
                line_len = line_end - start;
            }
            let len = line_len - place.len() + new.len();
            if new.as_bytes() == &head[place.clone()] || (len > MAX_LINE && len > line_len) {
                continue;
            }
            line_len = len;
            out.extend_from_slice(&head[done..place.start]);
            out.extend_from_slice(new.as_bytes());
            done = place.end;
        }
        if done == 0 {
            return None;
        }
        out.extend_from_slice(&head[done..]);
        Some(out)
    }
}

/// The first line end in `bytes`, or the `last`.
fn find(bytes: &[u8], last: bool) -> Option<usize> {
    let mut pairs = bytes.windows(2);
    match last {
        true => pairs.rposition(|w| w == b"\r\n"),
        false => pairs.position(|w| w == b"\r\n"),
    }
}

/// What stands between brackets in `field`, which starts at `at`.
fn bracketed(field: &[u8], at: usize, out: &mut Vec<Range<usize>>) {
    let mut open = None;
    for (i, b) in field.iter().enumerate() {
        match b {
            b'<' => open = Some(at + i + 1),
            b'>' => out.extend(open.take().map(|start| start..at + i)),
            _ => {}
        }
    }
}

/// The length of a message's header block, if it has an end.
pub(crate) fn head_len(message: &[u8]) -> Option<usize> {
    let mut four = message.windows(4);
    four.position(|w| w == b"\r\n\r\n").map(|i| i + 2)
}

/// The server's answer, or none at all: no failure is worth keeping mail for.
pub(crate) async fn answer(
    whose: &str,
    asked: impl Future<Output = Result<BTreeMap<String, String>, PolicyError>>,
) -> BTreeMap<String, String> {
    let why = match tokio::time::timeout(ANSWER_WITHIN, asked).await {
        Ok(Ok(ids)) => return ids,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "no answer in time".to_string(),
    };
    tracing::warn!(%whose, %why, "mail: message ids not looked up; it goes as it is");
    BTreeMap::new()
}

#[cfg(test)]
#[path = "letter_ids_tests.rs"]
mod tests;
