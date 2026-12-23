//! Reports as files the server picks up: `<seq>.report`, appearing whole, the newest
//! [`KEPT`] kept for a server that was down.

use anyhow::{Context, Result};
use jkbase_backup::report::{KeeperReport, ReportKey};
use std::path::{Path, PathBuf};

const KEPT: usize = 14;

fn name(seq: u64) -> String {
    format!("{seq:020}.report")
}

/// Every report in `dir`, oldest first.
fn reports(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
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

/// Whether a report like `r` can be signed and written: tried, and nothing left behind.
pub fn rehearse(dir: &Path, key: &ReportKey, r: &KeeperReport) -> Result<()> {
    let bytes = r.sign(key)?;
    let path = dir.join("rehearsal");
    let wrote = crate::notes::write_synced(&path, 0o600, &bytes);
    // Also after a failure: what a full disk took is in the way.
    let removed = std::fs::remove_file(&path);
    wrote.and(removed).context("trying to write a report")
}

/// Sign and put down `r`, then drop all but the newest. Readable by the directory's group.
pub fn put(dir: &Path, key: &ReportKey, r: &KeeperReport) -> Result<PathBuf> {
    let path = dir.join(name(r.seq));
    crate::notes::replace(&path, 0o640, &r.sign(key)?).context("writing the report")?;
    let all = reports(dir)?;
    for (_, old) in all.iter().rev().skip(KEPT) {
        std::fs::remove_file(old).with_context(|| old.display().to_string())?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_backup::report::Deletion;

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
            let r = KeeperReport {
                format: KeeperReport::FORMAT,
                seq,
                bucket: "b".into(),
                run_unix: 1000,
                deletion: Deletion::Off,
                verdicts: vec![],
                gone: Default::default(),
                gone_copies: vec![],
                listed: None,
                alerts: vec![],
                large_deletion: None,
            };
            let path = put(d.path(), &key, &r).unwrap();
            let bytes = std::fs::read(path).unwrap();
            assert_eq!(KeeperReport::verify(&key.verifier(), &bytes).unwrap(), r);
        }
        let kept = reports(d.path()).unwrap();
        assert_eq!(kept.len(), KEPT);
        assert_eq!(kept.last().unwrap().0, last);
    }
}
