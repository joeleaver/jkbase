//! Reports as files the server picks up: `<seq>.report`, appearing whole, the newest
//! [`KEPT`] kept for a server that was down.

use crate::steps::step;
use anyhow::{Context, Result};
use jkbase_backup::report::{KeeperReport, ReportKey};
use std::path::{Path, PathBuf};

const KEPT: usize = 14;

fn name(seq: u64) -> String {
    format!("{seq:020}.report")
}

/// Every report in `dir`, oldest first.
fn reports(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    step("list the reports")?;
    let mut all = Vec::new();
    for e in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let path = e?.path();
        let seq = path
            .file_name()
            .and_then(|n| n.to_str()?.strip_suffix(".report")?.parse::<u64>().ok());
        if let Some(seq) = seq {
            all.push((seq, path));
        }
    }
    all.sort_unstable();
    Ok(all)
}

/// The number for the next report: above every one before, also if the notes that counted them
/// are lost. The time serves when even the reports are: no more than one a second is made.
pub fn next_seq(dir: &Path, last: u64, now: u64) -> Result<u64> {
    let newest = reports(dir)?.last().map_or(0, |(seq, _)| *seq);
    Ok((last + 1).max(newest + 1).max(now))
}

/// The last report, if there is one. What it is `deleting` may have gone, nobody having
/// said since whether it did.
pub fn last(dir: &Path, key: &ReportKey) -> Result<Option<KeeperReport>> {
    let Some((_, newest)) = reports(dir)?.pop() else {
        return Ok(None);
    };
    let read = || {
        step("read the last report")?;
        let bytes = std::fs::read(&newest)?;
        anyhow::Ok(Some(KeeperReport::verify(&key.verifier(), &bytes)?))
    };
    read().with_context(|| newest.display().to_string())
}

/// Drop all but the newest, one short of [`KEPT`], and what a killed run left half written.
pub fn prune(dir: &Path) -> Result<()> {
    let all = reports(dir)?;
    let old = all.into_iter().rev().skip(KEPT - 1).map(|(_, path)| path);
    let mut drop: Vec<PathBuf> = old.collect();
    for e in std::fs::read_dir(dir)? {
        let path = e?.path();
        if path.extension().is_some_and(|x| x == "new") {
            drop.push(path);
        }
    }
    for path in drop {
        step("remove an old report")?;
        std::fs::remove_file(&path).with_context(|| path.display().to_string())?;
    }
    Ok(())
}

/// Sign and put down `r`: when this returns, the server will find it, whatever happens to this
/// machine. Readable by the directory's group.
pub fn put(dir: &Path, key: &ReportKey, r: &KeeperReport) -> Result<()> {
    step("sign a report")?;
    let bytes = r.sign(key)?;
    crate::notes::replace(&dir.join(name(r.seq)), 0o640, &bytes).context("writing the report")
}

/// Take away report `seq`, if it is there, a later one having said all it did.
pub fn replaced(dir: &Path, seq: u64) -> Result<()> {
    step("remove the first report")?;
    match std::fs::remove_file(dir.join(name(seq))) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_backup::report::{Deletion, Versions};

    #[test]
    fn numbers_only_go_up_and_old_reports_go() {
        let d = tempfile::tempdir().unwrap();
        let key = ReportKey::generate();
        let mut last = 0;
        for i in 0..20 {
            // The clock stands still, then goes back; the notes are lost halfway.
            let known = if i == 10 { 0 } else { last };
            let seq = next_seq(d.path(), known, 1000 - i).unwrap();
            assert!(seq > last);
            last = seq;
            let others = vec![format!("t/{i}@v")];
            let r = KeeperReport {
                format: KeeperReport::FORMAT,
                seq,
                bucket: "b".into(),
                run_unix: 1000,
                deletion: Deletion::Off,
                verdicts: vec![],
                gone: Default::default(),
                gone_copies: vec![],
                gone_hourly: Default::default(),
                gone_others: vec![],
                deleting: Versions {
                    others: others.clone(),
                    ..Versions::default()
                },
                listed: None,
                kept: None,
                alerts: vec![],
                large_deletion: None,
            };
            std::fs::write(d.path().join("5.new"), "half").unwrap();
            prune(d.path()).unwrap();
            put(d.path(), &key, &r).unwrap();
            let bytes = std::fs::read(d.path().join(name(seq))).unwrap();
            assert_eq!(KeeperReport::verify(&key.verifier(), &bytes).unwrap(), r);
            let last = super::last(d.path(), &key).unwrap().unwrap();
            assert_eq!(last.deleting.others, others);
        }
        assert!(super::last(d.path(), &ReportKey::generate()).is_err());
        let kept = reports(d.path()).unwrap();
        assert_eq!(kept.len(), KEPT);
        assert_eq!(kept.last().unwrap().0, last);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), KEPT);
    }
}
