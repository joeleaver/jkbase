//! The edge protocol's question about `Message-ID`s (docs/managed-mailboxes-design.md §6.4). The
//! provider gives every letter an id of its own, so replies name one that the writer's mail program
//! has never seen. The server keeps the pairs; the edge, which alone reads mail, asks for those that
//! a message's `In-Reply-To` and `References` name, and puts the other id in place.
//!
//! No answer is needed for a message to go: without one it goes as it is.

use crate::mail_inbound::MailboxTarget;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PATH_LETTER_IDS: &str = "/v1/letter-ids";

/// Different ids looked up for one message.
pub const MAX_LETTER_IDS: usize = 50;
/// The longest that is paired or looked up. Longer ones are allowed in mail, and stay as they are.
pub const MAX_LETTER_ID: usize = 256;

/// Whose message it is. The server finds the project by it: the edge can't name one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LetterIdsFor {
    /// A letter on its way out: its writer's ids are asked about, and answered with the provider's.
    Letter { send_id: String },
    /// Mail for this mailbox: the provider's ids, answered with those the writer's program chose.
    Mailbox(MailboxTarget),
}

/// Ids are without brackets, and the provider's without its host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterIdsRequest {
    pub of: LetterIdsFor,
    pub ids: Vec<String>,
}

/// The other half of every id that the project has a pair of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterIdsResponse {
    pub ids: BTreeMap<String, String>,
}

/// Whether `id` (without brackets) is one we pair: it can stand between brackets on one line of a
/// header, and nothing in it ends either.
pub fn is_letter_id(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_graphic() && !matches!(b, b'<' | b'>');
    (1..=MAX_LETTER_ID).contains(&id.len()) && id.contains('@') && id.bytes().all(plain)
}

/// Whether `id` is one the provider may have given: what stands before the `@` of its `Message-ID`.
pub fn is_provider_id(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    (1..=MAX_LETTER_ID).contains(&id.len()) && id.bytes().all(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_can_be_an_id() {
        let long = |n: usize| format!("{}@b", "a".repeat(n - 2));
        for ok in ["a@b", "x!y=1@[192.0.2.1]", "\"q\"@b", &long(MAX_LETTER_ID)] {
            assert!(is_letter_id(ok), "{ok}");
        }
        let too_long = long(MAX_LETTER_ID + 1);
        for bad in [
            "", "a", "a b@c", "a@b>", "<a@b", "a\r@b", "a\n@b", "a\t@b", "ä@b", "a\0@b", &too_long,
        ] {
            assert!(!is_letter_id(bad), "{bad:?}");
        }
        assert!(is_provider_id("010d0193-ab_c.d-000000"));
        for bad in [
            "",
            "a@b",
            "a:b",
            "a b",
            "a|b",
            &"a".repeat(MAX_LETTER_ID + 1),
        ] {
            assert!(!is_provider_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_wire() {
        let of = LetterIdsFor::Letter {
            send_id: "snd_1".into(),
        };
        let ids = vec!["a@b".into()];
        let r = serde_json::to_string(&LetterIdsRequest { of, ids }).unwrap();
        assert_eq!(r, r#"{"of":{"letter":{"send_id":"snd_1"}},"ids":["a@b"]}"#);
    }
}
