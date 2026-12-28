//! The log reader of the keeper's check beside the engine's own recovery: both have to stop at the
//! same byte, or a check would call lost what is served, or served what is lost.
//! `tools/keeper-check-log.sh` builds it, with the engine at the revision the mail server has.

mod judge {
    #[derive(Debug)]
    pub enum Stop {
        Bad(String),
        CouldNotTell(String),
    }
}
#[allow(dead_code)]
mod mail_log;

use bytes::Bytes;
use rand::{Rng, SeedableRng, rngs::StdRng};
use rhypedb_storage::wal::Wal;
use std::path::Path;

/// A log by the engine, of commits of all sizes, some holding whole logs as their values.
fn log(dir: &Path, rng: &mut StdRng, inner: &[u8]) -> Vec<u8> {
    let at = dir.join("made");
    let _ = std::fs::remove_file(&at);
    let mut wal = Wal::open(&at).unwrap();
    let mut version = rng.random_range(1..1000);
    for _ in 0..rng.random_range(1..40) {
        let puts: Vec<(Bytes, Option<Bytes>)> = (0..rng.random_range(1..6))
            .map(|k: u8| {
                let value = match rng.random_range(0..8) {
                    0 => return (Bytes::from(vec![k; 9]), None),
                    1 => inner.to_vec(),
                    _ => (0..rng.random_range(0..600))
                        .map(|_| rng.random())
                        .collect(),
                };
                (Bytes::from(vec![k; 9]), Some(Bytes::from(value)))
            })
            .collect();
        wal.append_txn(&puts, version).unwrap();
        version += rng.random_range(1..4);
    }
    wal.sync().unwrap();
    std::fs::read(&at).unwrap()
}

fn harm(log: &mut Vec<u8>, older: &[u8], rng: &mut StdRng) -> &'static str {
    let at = rng.random_range(8..log.len());
    let to = (at + rng.random_range(1..5000)).min(log.len());
    match rng.random_range(0..8) {
        0 => {
            log.truncate(at);
            "cut"
        }
        1 => {
            log[at] ^= 1 << rng.random_range(0..8);
            "a flipped bit"
        }
        2 => {
            log[at..].fill(0);
            "zeros to the end"
        }
        3 => {
            log[at..to].fill(0);
            "a hole"
        }
        4 => {
            let n = older.len().min(log.len());
            if at < n {
                log[at..n].copy_from_slice(&older[at..n]);
            }
            "an older log showing through"
        }
        5 => {
            log.drain(at..to);
            "a piece gone"
        }
        6 => {
            log.extend((0..rng.random_range(1..3000)).map(|_| rng.random::<u8>()));
            "rubbish behind it"
        }
        _ => {
            let piece = log[at..to].to_vec();
            log.extend(piece);
            "a piece twice"
        }
    }
}

fn main() {
    let n: u64 = std::env::args()
        .nth(1)
        .map_or(100_000, |v| v.parse().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let mut counts = std::collections::BTreeMap::new();
    let (mut older, mut made) = (Vec::new(), Vec::new());
    for seed in 0..n {
        let mut rng = StdRng::seed_from_u64(seed);
        if seed % 50 == 0 {
            older = std::mem::take(&mut made);
            let inner = older
                .get(8..older.len().min(4000))
                .unwrap_or_default()
                .to_vec();
            made = log(dir.path(), &mut rng, &inner);
        }
        let mut harmed = made.clone();
        let mut how = harm(&mut harmed, &older, &mut rng);
        if rng.random_range(0..4) == 0 && harmed.len() > 8 {
            how = harm(&mut harmed, &older, &mut rng);
        }
        let at = dir.path().join("harmed");
        std::fs::write(&at, &harmed).unwrap();
        let ours = mail_log::run(&harmed, 8, &mut 0);
        match Wal::replay_with_valid_len(&at) {
            Ok((_, theirs)) => {
                assert!(!ours.unknown, "seed {seed}, {how}");
                assert_eq!(ours.end as u64, theirs, "seed {seed}, {how}");
            }
            Err(e) => assert!(ours.unknown, "seed {seed}, {how}: {e}"),
        }
        *counts.entry(how).or_insert(0) += 1;
    }
    println!("ok   both stop at the same byte in {n} logs: {counts:?}");
}
