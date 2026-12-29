use super::*;

const STORE: Files = Files {
    manifest: true,
    table: true,
};
const NEW: Files = Files {
    manifest: true,
    table: false,
};

fn put(log: &mut Vec<u8>, version: u64, kind: u8, key: &[u8], value: &[u8]) {
    let mut b = version.to_be_bytes().to_vec();
    b.push(kind);
    b.extend((key.len() as u32).to_be_bytes());
    b.extend((value.len() as u32).to_be_bytes());
    b.extend([key, value].concat());
    log.extend(crc32fast::hash(&b).to_be_bytes());
    log.extend(b);
}

fn commit(log: &mut Vec<u8>, version: u64, bytes: usize) {
    put(log, version, 1, b"a key", &vec![version as u8; bytes]);
    put(log, version, 2, b"another", b"");
    put(log, version, COMMIT, b"", &2u64.to_be_bytes());
}

/// Commits of `bytes` each from `first` on, and where each ends; the first of those is the head's.
fn log(first: u64, commits: u64, bytes: usize) -> (Vec<u8>, Vec<usize>) {
    let mut log = b"RHYPWAL\x01".to_vec();
    let mut ends = vec![log.len()];
    for n in first..first + commits {
        commit(&mut log, n, bytes);
        ends.push(log.len());
    }
    (log, ends)
}

fn why(r: Result<Log, Stop>) -> &'static str {
    match r {
        Ok(Log::Whole) => "whole",
        Ok(Log::Cut(_)) => "cut",
        Err(Stop::Bad(_)) => "bad",
        Err(Stop::CouldNotTell(_)) => "unsure",
    }
}

fn said(log: &[u8]) -> &'static str {
    why(judge(Some(log), STORE))
}

#[test]
fn a_log_cut_off_is_whole_only_at_a_commits_end() {
    let (whole, ends) = log(1, 3, 300);
    for len in START..=whole.len() {
        let end = ends.iter().rev().find(|e| **e <= len).unwrap();
        let is = match len - end {
            0 => Log::Whole,
            n => Log::Cut(n),
        };
        let judged = judge(Some(&whole[..len]), STORE).ok().unwrap();
        assert_eq!(judged, is, "{len} bytes");
    }
}

/// Any part of the last group may have landed: page by page here, as zeros or an older log's.
#[test]
fn whatever_landed_of_the_group_in_flight_is_never_bad() {
    let (old, _) = log(1, 400, 5000);
    for (commits, bytes) in [(60, 16 << 10), (1, 3 << 20), (1, 700)] {
        let (synced, _) = log(1000, 300, 9000);
        let mut all = synced.clone();
        for n in 0..commits {
            commit(&mut all, 1300 + n, bytes);
        }
        for seed in (1..60u32).step_by(13) {
            let mut seen = all.clone();
            for (page, b) in seen.chunks_mut(4096).enumerate() {
                let at = page * 4096;
                let from = synced.len().saturating_sub(at).min(b.len());
                let r = (page as u32 + 1).wrapping_mul(seed.wrapping_mul(2_654_435_761)) >> 28;
                match r {
                    0..4 => b[from..].fill(0),
                    4..8 if at + b.len() <= old.len() => {
                        let end = at + b.len();
                        b[from..].copy_from_slice(&old[at + from..end]);
                    }
                    _ => {}
                }
            }
            let is = said(&seen);
            let honest = ["cut", "unsure"].contains(&is);
            assert!(honest || seen == all, "{commits} of {bytes}: {is}");
            let cut = synced.len() + (all.len() - synced.len()) * seed as usize / 60;
            assert_ne!(said(&seen[..cut]), "bad", "{commits} of {bytes}, cut");
        }
    }
}

#[test]
fn damage_further_back_than_one_group_is_bad() {
    let (whole, ends) = log(5, 400, 10_000);
    let last = whole.len() - GROUP - 20_100;
    for at in (START..last).step_by(99_991) {
        let mut log = whole.clone();
        log[at] ^= 0x40;
        assert_eq!(said(&log), "bad", "byte {at}");
    }
    // Lost, not altered; zeroed; and a whole record gone, so that only the count is wrong.
    let gone = [&whole[..ends[1]], &whole[ends[1] + 90..]].concat();
    assert_eq!(said(&gone), "bad");
    let mut zeroed = whole.clone();
    zeroed[4096..12288].fill(0);
    assert_eq!(said(&zeroed), "bad");
    let short = [&whole[..ends[1]], &whole[ends[2] - 29 - 28..]].concat();
    assert_eq!(said(&short), "bad");
}

#[test]
fn damage_with_commits_behind_it_is_never_good() {
    let (whole, ends) = log(5, 400, 10_000);
    // What is lost counts from the start of the damaged commit, up to one before the byte.
    let some = (whole.len() - GROUP + 10_100..whole.len()).step_by(99_991);
    // And one in each of the last two.
    for at in some.chain([ends[398] + 5000, ends[399] + 5000]) {
        let mut log = whole.clone();
        log[at] ^= 0x40;
        // Of the last commit too, as long as its footer is whole.
        let last = at >= ends[400] - 29;
        assert_eq!(said(&log), if last { "cut" } else { "unsure" }, "byte {at}");
        // With a torn end as well.
        if at < ends[399] {
            assert_eq!(said(&log[..log.len() - 50]), "unsure", "byte {at}");
        }
    }
    let mut end = whole.clone();
    end[ends[399]..].fill(0);
    assert_eq!(said(&end), "cut");
    let mut torn = whole.clone();
    *torn.last_mut().unwrap() ^= 1;
    assert_eq!(said(&torn), "cut");
    // Behind the torn write an older log's commits show through, whole.
    let mut old = whole[..ends[399] + 500].to_vec();
    old.extend(&log(2, 3, 300).0[START..]);
    assert_eq!(said(&old), "cut");
    // One commit's end alone landed.
    let mut footer = whole.clone();
    footer[ends[399]..ends[400] - 29].fill(0);
    assert_eq!(said(&footer), "unsure");
    // More rubbish than a group of several can be; and damage further back, with a torn end.
    end.extend(vec![0; GROUP]);
    assert_eq!(said(&end), "unsure");
    let mut early = whole.clone();
    early[5000] ^= 0x40;
    assert_eq!(said(&early[..early.len() - 50]), "unsure");
}

/// A letter may hold what looks like commits, and be in flight.
#[test]
fn commits_within_a_torn_letter_prove_nothing() {
    let (mut log_, _) = log(1, 2, 300);
    let at = log_.len();
    let mut letter = vec![b'x'; 3 << 20];
    let (fake, _) = log(50, 9, 300);
    letter.extend(&fake[START..]);
    put(&mut log_, 3, 1, b"a letter", &letter);
    put(&mut log_, 3, COMMIT, b"", &1u64.to_be_bytes());
    assert_eq!(said(&log_), "whole");
    log_[at + 5000..at + 9000].fill(0);
    assert_eq!(said(&log_), "unsure");
}

#[test]
fn a_store_that_was_in_use_has_a_log_and_a_list_of_tables() {
    for log in [None, Some(&b""[..]), Some(b"RHYP"), Some(&[0; 8])] {
        assert_eq!(why(judge(log, STORE)), "bad");
        assert_eq!(why(judge(log, NEW)), "unsure");
    }
    let (whole, _) = log(1, 2, 300);
    assert_eq!(why(judge(Some(b"RHYPWAL\x01"), NEW)), "whole");
    assert_eq!(why(judge(Some(&whole), NEW)), "whole");
    let unlisted = Files {
        manifest: false,
        table: false,
    };
    assert_eq!(why(judge(Some(&whole), unlisted)), "bad");
    assert_eq!(why(judge(None, unlisted)), "unsure");
    let mut headless = whole.clone();
    headless[0] = 0;
    assert_eq!(why(judge(Some(&headless), NEW)), "bad");
}

#[test]
fn a_later_format_or_record_is_not_told() {
    let (mut whole, _) = log(1, 2, 300);
    put(&mut whole, 7, 9, b"of tomorrow", b"");
    assert_eq!(said(&whole), "unsure");
    whole[7] = 2;
    assert_eq!(said(&whole), "unsure");
}

#[test]
fn an_end_made_to_be_slow_is_given_up() {
    let (mut log, _) = log(1, 1, 300);
    log.extend(vec![1; GROUP]);
    for _ in 0..100 {
        put(&mut log, 9, COMMIT, b"", &0u64.to_be_bytes());
        // The head of a long record that isn't one.
        log.extend([[1; 13].as_slice(), &[0, 0, 0, 0, 0, 0, 1, 0], &[1; 300]].concat());
    }
    assert_eq!(why(judge_within(Some(&log), STORE, 1 << 10)), "unsure");
    assert_eq!(said(&log), "unsure");
}
