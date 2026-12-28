//! The mail store's log, read before the mail server opens it.
//!
//! The server drops the log from where it stops making sense and says nothing of it: after a power
//! cut that is the end of the writes that were under way. Damage further up looks the same to it,
//! and takes every letter and account after it along. What was synced has no gap, so whole records
//! after a break are taken for damage. The copy is of a disk as after a power cut, though: writes
//! not yet synced may have reached it out of order, and leave such a gap too. That case isn't told
//! apart here.

use crate::judge::Stop;

/// As rhypedb-storage writes it (its `wal.rs`): a name, the format's number, then records.
const NAME: &[u8] = b"RHYPWAL";
const FORMAT: u8 = 1;
/// CRC-32 of all that follows, version, type, the lengths of key and value; then those two.
const HEAD: usize = 21;
const COMMIT: u8 = 3;
/// The types there are: 1 to this.
const LAST_TYPE: u8 = 4;
/// What may be summed in the search for a whole record after a break. Only bytes made for it
/// need more.
const MOST_SUMMED: u64 = 4 << 30;

struct Record {
    kind: u8,
    len: usize,
    /// What a commit says it has before it.
    count: Option<u64>,
}

/// How long the record at the start of `b` says it is, if that fits.
fn length(b: &[u8]) -> Option<usize> {
    let word = |at: usize| u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes")) as usize;
    let len = (b.len() >= HEAD).then(|| HEAD + word(13) + word(17))?;
    (len <= b.len()).then_some(len)
}

fn record(b: &[u8]) -> Option<Record> {
    let len = length(b)?;
    if crc32fast::hash(&b[4..len]).to_be_bytes() != b[..4] {
        return None;
    }
    let value = &b[len - u32::from_be_bytes(b[17..21].try_into().expect("4 bytes")) as usize..len];
    Some(Record {
        kind: b[12],
        len,
        count: value.try_into().ok().map(u64::from_be_bytes),
    })
}

/// Whether all of it that was ever whole still is.
pub fn judge(log: &[u8]) -> Result<(), Stop> {
    judge_within(log, MOST_SUMMED)
}

fn judge_within(log: &[u8], most: u64) -> Result<(), Stop> {
    let bad = |why: &str| Err(Stop::Bad(why.into()));
    let unsure = |why: &str| Err(Stop::CouldNotTell(why.into()));
    match log.strip_prefix(NAME) {
        Some([FORMAT, ..]) => {}
        Some([_, ..]) => return unsure("its log is of a format this image doesn't know"),
        _ => return bad("its log is damaged at its head"),
    }
    let mut at = NAME.len() + 1;
    let mut pending = 0;
    while let Some(r) = record(&log[at..]) {
        match r.kind {
            COMMIT if r.count != Some(pending) => {
                return bad("its log is damaged: a commit lacks some of its records");
            }
            COMMIT => pending = 0,
            1..=LAST_TYPE => pending += 1,
            _ => return unsure("its log has a record this image doesn't know"),
        }
        at += r.len;
    }
    let mut summed = 0;
    for from in at + 1..log.len() {
        let rest = &log[from..];
        let Some(len) = length(rest) else { continue };
        if !(1..=LAST_TYPE).contains(&rest[12]) {
            continue;
        }
        summed += len as u64;
        if summed > most {
            return unsure("its log ends in something that takes too long to read");
        }
        if record(rest).is_some() {
            return bad("its log is damaged: the mail server would drop what comes after");
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn put(log: &mut Vec<u8>, kind: u8, key: &[u8], value: &[u8]) {
        let mut b = 7u64.to_be_bytes().to_vec();
        b.push(kind);
        b.extend((key.len() as u32).to_be_bytes());
        b.extend((value.len() as u32).to_be_bytes());
        b.extend([key, value].concat());
        log.extend(crc32fast::hash(&b).to_be_bytes());
        log.extend(b);
    }

    /// Where its commits end, too.
    fn log(commits: usize) -> (Vec<u8>, Vec<usize>) {
        let mut log = b"RHYPWAL\x01".to_vec();
        let mut ends = vec![log.len()];
        for n in 0..commits {
            put(&mut log, 1, format!("key {n}").as_bytes(), &[n as u8; 300]);
            put(&mut log, 2, b"another", b"");
            put(&mut log, COMMIT, b"", &2u64.to_be_bytes());
            ends.push(log.len());
        }
        (log, ends)
    }

    fn why(r: Result<(), Stop>) -> (&'static str, String) {
        match r {
            Ok(()) => ("good", String::new()),
            Err(Stop::Bad(why)) => ("bad", why),
            Err(Stop::CouldNotTell(why)) => ("unsure", why),
        }
    }

    #[test]
    fn a_log_cut_off_anywhere_is_a_power_cuts() {
        let (whole, _) = log(3);
        for len in NAME.len() + 1..=whole.len() {
            assert_eq!(why(judge(&whole[..len])).0, "good", "{len} bytes");
        }
    }

    #[test]
    fn damage_with_whole_records_after_it_is_bad() {
        let (whole, ends) = log(4);
        for at in NAME.len() + 1..ends[3] {
            let mut log = whole.clone();
            log[at] ^= 0x40;
            assert_eq!(why(judge(&log)).0, "bad", "byte {at}");
        }
        // Lost, not altered.
        let gone = [&whole[..ends[1]], &whole[ends[1] + 90..]].concat();
        assert_eq!(why(judge(&gone)).0, "bad");
    }

    #[test]
    fn a_record_missing_from_a_commit_is_bad() {
        let mut log = b"RHYPWAL\x01".to_vec();
        put(&mut log, 1, b"key", b"value");
        put(&mut log, COMMIT, b"", &2u64.to_be_bytes());
        assert_eq!(why(judge(&log)).0, "bad");
    }

    #[test]
    fn a_damaged_head_is_bad_and_a_later_format_or_record_not_told() {
        let (mut whole, _) = log(2);
        assert_eq!(why(judge(b"")).0, "bad");
        assert_eq!(why(judge(&whole[..5])).0, "bad");
        put(&mut whole, 9, b"of tomorrow", b"");
        assert_eq!(why(judge(&whole)).0, "unsure");
        whole[7] = 2;
        assert_eq!(why(judge(&whole)).0, "unsure");
        whole[0] = 0;
        assert_eq!(why(judge(&whole)).0, "bad");
    }

    #[test]
    fn an_end_made_to_be_slow_is_given_up() {
        let (mut log, _) = log(1);
        // Every offset of it is the head of a long record.
        log.extend([1, 1, 0, 0].repeat(16 << 10));
        log.extend([1; 64]);
        assert_eq!(why(judge_within(&log, 1 << 10)).0, "unsure");
    }
}
