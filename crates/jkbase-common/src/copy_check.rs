//! What passes between the backup keeper, the unit that starts its check VM, and the guest in it
//! (docs/cold-storage-tier-design.md, "How a copy is opened").
//!
//! The guest parses bytes a tenant wrote, so it may end up the tenant's: its [`Answer`] is a
//! fixed-size block, read by hand, and says something about the one copy that VM was given.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// The guest reads and writes whole sectors.
pub const SECTOR: u64 = 512;
/// The answer drive, whole.
pub const ANSWER_LEN: usize = 4096;
/// One part in the question: its file id and the digest of its [`PartFacts`].
pub const PART_LEN: usize = 48;
/// Where the guest finds each drive, in the order the starter attaches them.
pub const DEV_COPY: &str = "/dev/vdb";
pub const DEV_QUESTION: &str = "/dev/vdc";
pub const DEV_ANSWER: &str = "/dev/vdd";
pub const DEV_SCRATCH: &str = "/dev/vde";
/// Only for a database and a mail VM's disk: the layers its engine or mail server runs from.
pub const DEV_BASE: &str = "/dev/vdf";
pub const DEV_ENGINE: &str = "/dev/vdg";

const QUESTION_MAGIC: &[u8; 8] = b"JKCHKQ02";
const ANSWER_MAGIC: &[u8; 8] = b"JKCHKA01";
const QUESTION_HEAD: usize = 512;
/// Answer: magic, verdict, length of the reason, the reason.
const WHY_AT: usize = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ControlStore,
    Files,
    Database,
    /// An app's data disk, whose drive the guest may write.
    Disk,
    /// A mail VM's data disk, likewise. `every`: read each letter in it, not some.
    Mail {
        every: bool,
    },
}

/// The head of the question drive; [`Self::parts`] entries of [`PART_LEN`] follow it, sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Question {
    pub kind: Kind,
    /// The copy's exact length: a drive only comes in sectors.
    pub len: u64,
    /// The swap sequence a files index must hold.
    pub index_seq: Option<u64>,
    pub parts: u64,
}

impl Question {
    pub fn encode(&self) -> [u8; QUESTION_HEAD] {
        let mut b = [0; QUESTION_HEAD];
        b[..8].copy_from_slice(QUESTION_MAGIC);
        b[8] = match self.kind {
            Kind::ControlStore => 1,
            Kind::Files => 2,
            Kind::Database => 3,
            Kind::Disk => 4,
            Kind::Mail { every: false } => 5,
            Kind::Mail { every: true } => 6,
        };
        b[9] = self.index_seq.is_some() as u8;
        b[16..24].copy_from_slice(&self.len.to_le_bytes());
        b[24..32].copy_from_slice(&self.index_seq.unwrap_or(0).to_le_bytes());
        b[32..40].copy_from_slice(&self.parts.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; QUESTION_HEAD]) -> Option<Self> {
        let n = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"));
        if &b[..8] != QUESTION_MAGIC {
            return None;
        }
        Some(Self {
            kind: match b[8] {
                1 => Kind::ControlStore,
                2 => Kind::Files,
                3 => Kind::Database,
                4 => Kind::Disk,
                n @ (5 | 6) => Kind::Mail { every: n == 6 },
                _ => return None,
            },
            len: n(16),
            index_seq: (b[9] == 1).then(|| n(24)),
            parts: n(32),
        })
    }
}

/// All that a copy's index and its part lists must say alike of one part. A restore takes the key
/// and the place of a part from a list and everything else from the index, and refuses the copy
/// if they differ: it and the check compare these same facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartFacts<'a> {
    /// Hex, as the index has it.
    pub file_id: Cow<'a, str>,
    pub version_id: &'a str,
    pub sealed_size: u64,
    pub sealed_sha256: &'a str,
    pub inner_size: u64,
    pub encoding: &'a str,
    pub data_size: u64,
    pub data_sha256: &'a str,
}

impl PartFacts<'_> {
    /// What stands for them in a question. Every field is behind its length, so no two sets of
    /// facts are the same bytes.
    pub fn digest(&self) -> [u8; 32] {
        let Self {
            file_id,
            version_id,
            sealed_size,
            sealed_sha256,
            inner_size,
            encoding,
            data_size,
            data_sha256,
        } = self;
        let mut h = Sha256::new();
        for text in [
            file_id.as_ref(),
            version_id,
            sealed_sha256,
            encoding,
            data_sha256,
        ] {
            h.update((text.len() as u64).to_le_bytes());
            h.update(text);
        }
        for n in [sealed_size, inner_size, data_size] {
            h.update(n.to_le_bytes());
        }
        h.finalize().into()
    }
}

pub fn encode_part(id: &[u8; 16], facts: &[u8; 32]) -> [u8; PART_LEN] {
    let mut b = [0; PART_LEN];
    b[..16].copy_from_slice(id);
    b[16..].copy_from_slice(facts);
    b
}

/// The facts' digest of part `id` in `table`, the sorted entries of a question.
pub fn part_facts(table: &[u8], id: &[u8; 16]) -> Option<[u8; 32]> {
    let entry = |i: usize| &table[i * PART_LEN..(i + 1) * PART_LEN];
    let (mut lo, mut hi) = (0, table.len() / PART_LEN);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match entry(mid)[..16].cmp(id) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                return entry(mid)[16..].try_into().ok();
            }
        }
    }
    None
}

/// What is said of a copy that is good.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Good {
    /// What was looked at, where good alone would say too much. May be empty. A keeper from before
    /// there were such words takes any as no answer.
    pub what: String,
    /// The end of a mail store's log is unreadable. How much was behind it nothing in the copy
    /// tells. A keeper from before this was told takes it as no answer.
    pub newest_may_be_missing: bool,
    /// The whole of a mail store was read, and its calendars, contacts and files listed as its
    /// letters. If not, a good mail copy is one whose mail was. A keeper from before takes it as no
    /// answer.
    pub whole_store: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Good(Good),
    Bad(String),
    CouldNotTell(String),
}

impl Answer {
    pub fn encode(&self) -> [u8; ANSWER_LEN] {
        let (verdict, why) = match self {
            Answer::Good(g) => {
                let verdict = match (g.newest_may_be_missing, g.whole_store) {
                    (false, false) => 1,
                    (true, false) => 4,
                    (false, true) => 5,
                    (true, true) => 6,
                };
                (verdict, g.what.as_str())
            }
            Answer::Bad(why) => (2, why.as_str()),
            Answer::CouldNotTell(why) => (3, why.as_str()),
        };
        let mut b = [0; ANSWER_LEN];
        let n = why.floor_char_boundary(ANSWER_LEN - WHY_AT);
        b[..8].copy_from_slice(ANSWER_MAGIC);
        b[8] = verdict;
        b[9..WHY_AT].copy_from_slice(&(n as u16).to_le_bytes());
        b[WHY_AT..WHY_AT + n].copy_from_slice(&why.as_bytes()[..n]);
        b
    }

    /// `None` unless `b` is exactly an answer, unused bytes zero. A drive nobody wrote is none.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != ANSWER_LEN || &b[..8] != ANSWER_MAGIC {
            return None;
        }
        let n = u16::from_le_bytes([b[9], b[10]]) as usize;
        let why = std::str::from_utf8(b.get(WHY_AT..WHY_AT + n)?).ok()?;
        if b[WHY_AT + n..].iter().any(|x| *x != 0) {
            return None;
        }
        match b[8] {
            n @ (1 | 4 | 5 | 6) if !why.contains('\0') => Some(Answer::Good(Good {
                what: why.into(),
                newest_may_be_missing: matches!(n, 4 | 6),
                whole_store: matches!(n, 5 | 6),
            })),
            2 => Some(Answer::Bad(why.into())),
            3 => Some(Answer::CouldNotTell(why.into())),
            _ => None,
        }
    }
}

/// The seconds a check of a disk of `len` bytes may take in all. The guest goes by them too, to end
/// an e2fsck that hangs before the VM's own time is up.
pub const fn disk_secs(len: u64) -> u64 {
    600 + len / (2 << 20)
}

/// The keeper to the starter: one JSON line, with four descriptors in this order: the copy and
/// the question, read-only; the answer and the scratch disk, writable. A disk's copy is writable
/// too: replaying its journal changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub mem_mib: u32,
    pub seconds: u64,
    /// Attach the database engine's layers.
    pub database: bool,
    /// The copy is a data disk, an app's or a mail VM's: let the guest write to its drive. A keeper
    /// older than its starter doesn't say, and has no disks.
    #[serde(default)]
    pub disk: bool,
    /// Attach the mail server's layers. A starter older than its keeper doesn't, and the guest
    /// then can't tell.
    #[serde(default)]
    pub mail: bool,
}

/// How the VM ended, not what it found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    /// By itself. Whether the guest answered is for the answer drive to say.
    Exited,
    TimedOut,
    /// It never ran, or Firecracker died.
    Failed(String),
}

/// The starter back: one JSON line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub end: End,
    /// The last of its console, at most [`CONSOLE_MAX`] bytes. Untrusted.
    pub console: String,
}

pub const CONSOLE_MAX: usize = 1024;
/// No honest reply is longer, however its console was escaped.
pub const REPLY_MAX: usize = 16 << 10;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_survives_the_trip() {
        for index_seq in [None, Some(0), Some(u64::MAX)] {
            for kind in [
                Kind::ControlStore,
                Kind::Files,
                Kind::Database,
                Kind::Disk,
                Kind::Mail { every: false },
                Kind::Mail { every: true },
            ] {
                let q = Question {
                    kind,
                    len: 4097,
                    index_seq,
                    parts: 3,
                };
                assert_eq!(Question::decode(&q.encode()), Some(q));
            }
        }
        assert_eq!(Question::decode(&[0; 512]), None);
    }

    #[test]
    fn an_older_keepers_order_has_no_disk() {
        let old = r#"{"mem_mib":512,"seconds":60,"database":true}"#;
        let order: Order = serde_json::from_str(old).unwrap();
        assert!(order.database && !order.disk && !order.mail);
    }

    #[test]
    fn a_part_is_found_by_its_id_alone() {
        let table: Vec<u8> = (0..5u8)
            .flat_map(|i| encode_part(&[i * 2; 16], &[i + 100; 32]))
            .collect();
        for i in 0..5u8 {
            assert_eq!(part_facts(&table, &[i * 2; 16]), Some([i + 100; 32]));
            assert_eq!(part_facts(&table, &[i * 2 + 1; 16]), None);
        }
        assert_eq!(part_facts(&[], &[0; 16]), None);
    }

    #[test]
    fn every_fact_of_a_part_changes_its_digest() {
        let facts = PartFacts {
            file_id: "ab".into(),
            version_id: "v",
            sealed_size: 1,
            sealed_sha256: "s",
            inner_size: 2,
            encoding: "zstd",
            data_size: 3,
            data_sha256: "d",
        };
        type Change = fn(&mut PartFacts<'static>);
        let changes: [Change; 10] = [
            |_| {},
            |f| f.file_id = "a".into(),
            |f| f.version_id = "w",
            |f| f.sealed_size = 9,
            |f| f.sealed_sha256 = "t",
            |f| f.inner_size = 9,
            |f| f.encoding = "none",
            |f| f.data_size = 9,
            |f| f.data_sha256 = "e",
            // The same letters, cut elsewhere.
            |f| (f.file_id, f.version_id) = ("a".into(), "bv"),
        ];
        let digests: std::collections::HashSet<_> = changes
            .iter()
            .map(|change| {
                let mut f = facts.clone();
                change(&mut f);
                f.digest()
            })
            .collect();
        assert_eq!(digests.len(), changes.len());
    }

    #[test]
    fn only_a_whole_answer_is_one() {
        let long = "é".repeat(ANSWER_LEN);
        for a in [
            Answer::Good(Good::default()),
            Answer::Good(Good {
                what: "mail listed".into(),
                newest_may_be_missing: false,
                whole_store: false,
            }),
            Answer::Good(Good {
                what: "mail listed".into(),
                newest_may_be_missing: false,
                whole_store: true,
            }),
            Answer::Good(Good {
                what: "mail listed".into(),
                newest_may_be_missing: true,
                whole_store: false,
            }),
            Answer::Good(Good {
                what: "mail listed".into(),
                newest_may_be_missing: true,
                whole_store: true,
            }),
            Answer::Bad("torn".into()),
            Answer::CouldNotTell(String::new()),
        ] {
            assert_eq!(Answer::decode(&a.encode()), Some(a));
        }
        let Some(Answer::Bad(cut)) = Answer::decode(&Answer::Bad(long).encode()) else {
            panic!("a long reason is cut, not refused");
        };
        assert!(cut.len() <= ANSWER_LEN && cut.chars().all(|c| c == 'é'));

        let good = Answer::Good(Good::default()).encode();
        assert_eq!(Answer::decode(&[0; ANSWER_LEN]), None);
        assert_eq!(Answer::decode(&good[..ANSWER_LEN - 1]), None);
        for (at, v) in [(0, b'X'), (8, 0), (8, 9), (9, 1), (10, 0xff), (4095, 1)] {
            let mut b = good;
            b[at] = v;
            assert_eq!(Answer::decode(&b), None, "byte {at} = {v}");
        }
    }
}
