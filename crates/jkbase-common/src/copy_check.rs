//! What passes between the backup keeper, the unit that starts its check VM, and the guest in it
//! (docs/cold-storage-tier-design.md, "How a copy is opened").
//!
//! The guest parses bytes a tenant wrote, so it may end up the tenant's: its [`Answer`] is a
//! fixed-size block, read by hand, and says something about the one copy that VM was given.

use serde::{Deserialize, Serialize};

/// The guest reads and writes whole sectors.
pub const SECTOR: u64 = 512;
/// The answer drive, whole.
pub const ANSWER_LEN: usize = 4096;
/// One part in the question: its file id and opened size.
pub const PART_LEN: usize = 24;
/// Where the guest finds each drive, in the order the starter attaches them.
pub const DEV_COPY: &str = "/dev/vdb";
pub const DEV_QUESTION: &str = "/dev/vdc";
pub const DEV_ANSWER: &str = "/dev/vdd";
pub const DEV_SCRATCH: &str = "/dev/vde";
/// Only for a database: the layers its engine runs from.
pub const DEV_BASE: &str = "/dev/vdf";
pub const DEV_ENGINE: &str = "/dev/vdg";

const QUESTION_MAGIC: &[u8; 8] = b"JKCHKQ01";
const ANSWER_MAGIC: &[u8; 8] = b"JKCHKA01";
const QUESTION_HEAD: usize = 512;
/// Answer: magic, verdict, length of the reason, the reason.
const WHY_AT: usize = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ControlStore,
    Files,
    Database,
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
                _ => return None,
            },
            len: n(16),
            index_seq: (b[9] == 1).then(|| n(24)),
            parts: n(32),
        })
    }
}

pub fn encode_part(id: &[u8; 16], size: u64) -> [u8; PART_LEN] {
    let mut b = [0; PART_LEN];
    b[..16].copy_from_slice(id);
    b[16..].copy_from_slice(&size.to_le_bytes());
    b
}

/// The size of part `id` in `table`, the sorted entries of a question.
pub fn part_size(table: &[u8], id: &[u8; 16]) -> Option<u64> {
    let entry = |i: usize| &table[i * PART_LEN..(i + 1) * PART_LEN];
    let (mut lo, mut hi) = (0, table.len() / PART_LEN);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match entry(mid)[..16].cmp(id) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                return Some(u64::from_le_bytes(entry(mid)[16..].try_into().ok()?));
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Good,
    Bad(String),
    CouldNotTell(String),
}

impl Answer {
    pub fn encode(&self) -> [u8; ANSWER_LEN] {
        let (verdict, why) = match self {
            Answer::Good => (1, ""),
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
            1 if n == 0 => Some(Answer::Good),
            2 => Some(Answer::Bad(why.into())),
            3 => Some(Answer::CouldNotTell(why.into())),
            _ => None,
        }
    }
}

/// The keeper to the starter: one JSON line, with four descriptors in this order: the copy and
/// the question, read-only; the answer and the scratch disk, writable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub mem_mib: u32,
    pub seconds: u64,
    /// Attach the database engine's layers.
    pub database: bool,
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
            for kind in [Kind::ControlStore, Kind::Files, Kind::Database] {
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
    fn a_part_is_found_by_its_id_alone() {
        let table: Vec<u8> = (0..5u8)
            .flat_map(|i| encode_part(&[i * 2; 16], i as u64 + 100))
            .collect();
        for i in 0..5u8 {
            assert_eq!(part_size(&table, &[i * 2; 16]), Some(i as u64 + 100));
            assert_eq!(part_size(&table, &[i * 2 + 1; 16]), None);
        }
        assert_eq!(part_size(&[], &[0; 16]), None);
    }

    #[test]
    fn only_a_whole_answer_is_one() {
        let long = "é".repeat(ANSWER_LEN);
        for a in [
            Answer::Good,
            Answer::Bad("torn".into()),
            Answer::CouldNotTell(String::new()),
        ] {
            assert_eq!(Answer::decode(&a.encode()), Some(a));
        }
        let Some(Answer::Bad(cut)) = Answer::decode(&Answer::Bad(long).encode()) else {
            panic!("a long reason is cut, not refused");
        };
        assert!(cut.len() <= ANSWER_LEN && cut.chars().all(|c| c == 'é'));

        let good = Answer::Good.encode();
        assert_eq!(Answer::decode(&[0; ANSWER_LEN]), None);
        assert_eq!(Answer::decode(&good[..ANSWER_LEN - 1]), None);
        for (at, v) in [(0, b'X'), (8, 0), (8, 9), (9, 1), (10, 0xff), (4095, 1)] {
            let mut b = good;
            b[at] = v;
            assert_eq!(Answer::decode(&b), None, "byte {at} = {v}");
        }
    }
}
