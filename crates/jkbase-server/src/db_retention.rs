//! Which of a project's local managed-DB backups stay, and when the next nightly one is due.
//! Pure decisions over the catalogue's rows; `db_ops` acts on them.
//!
//! **A backup placed by `restore-db`** ([`DbBackup::off_host`]) is kept until it is restored, then
//! ages like the rest, from that day. Meanwhile the project's new, empty database is backed up
//! every night: had the placed one counted, those would push the lost data out. That holds from
//! the moment its file is whole, though its row isn't finished yet: the off-host copy may be gone
//! by then. There is at most one per off-host copy (its id is made of the copy's), and
//! `restore-db --discard` or the project's end removes it.

use jkbase_control::store::{BackupStatus, DbBackup, Store};
use std::cmp::Reverse;

/// Retained COMPLETE backups per project (retention bound; the store cap
/// [`Store::MAX_DB_BACKUPS_PER_PROJECT`] is the backstop).
const KEEP: usize = 14;
/// Retained Failed rows per project — enough for the nightly loop's failure backoff to see the
/// last failure time (so a persistently-failing project retries once per interval, not per tick),
/// and for the owner to see recent failures, without letting Failed rows wedge the cap.
const FAILED_KEEP: usize = 3;
/// The age at which a managed DB is due for an automatic backup.
const INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// The backups to delete: Complete and Failed ones past their bound, and what a crash left
/// `Pending`. An in-flight one is never deleted out from under its running pull. `has_file`: its
/// file, which only a whole one gets, is there.
pub(crate) fn to_prune(
    mut backups: Vec<DbBackup>,
    now_ms: u64,
    has_file: impl Fn(&DbBackup) -> bool,
) -> Vec<DbBackup> {
    backups.sort_by_key(|b| Reverse(b.retained_from_ms()));
    let (mut complete, mut failed) = (0, 0);
    backups.retain(|b| {
        let keep = match b.status {
            BackupStatus::Complete if b.is_waiting() => true,
            BackupStatus::Complete => {
                complete += 1;
                complete <= KEEP
            }
            // `restore-db` runs only while the server doesn't, so it was cut off.
            BackupStatus::Pending if b.off_host.is_some() => has_file(b),
            BackupStatus::Pending => {
                now_ms.saturating_sub(b.created_at_ms) < Store::BACKUP_STALE_MS
            }
            // Keep the newest few Failed rows so the nightly backoff can see the last failure;
            // drop the rest so they can't wedge the cap.
            BackupStatus::Failed => {
                failed += 1;
                failed <= FAILED_KEEP
            }
        };
        !keep
    });
    backups
}

/// Whether a nightly backup is due: the last attempt that ended is a day old, or there is none.
/// A placed backup is no attempt: it says nothing of the database the project has now.
pub(crate) fn nightly_due(backups: &[DbBackup], now_ms: u64) -> bool {
    let ended = backups
        .iter()
        .filter(|b| b.off_host.is_none() && b.status != BackupStatus::Pending);
    match ended.map(|b| b.created_at_ms).max() {
        Some(last) => now_ms.saturating_sub(last) >= INTERVAL_MS,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::OffHostCopy;

    const DAY: u64 = INTERVAL_MS;
    const NOW: u64 = 1000 * DAY;

    fn taken_here(id: &str, created_at_ms: u64, status: BackupStatus) -> DbBackup {
        DbBackup {
            backup_id: id.into(),
            project_id: "p".into(),
            tenant_id: "t".into(),
            created_at_ms,
            size_bytes: 1,
            object_key: format!("p/{id}.tar"),
            manifest_summary: String::new(),
            status,
            off_host: None,
        }
    }

    fn placed(id: &str, created_at_ms: u64, restored_at_ms: Option<u64>) -> DbBackup {
        DbBackup {
            off_host: Some(OffHostCopy {
                record: format!("record-{id}"),
                restored_at_ms,
            }),
            ..taken_here(id, created_at_ms, BackupStatus::Complete)
        }
    }

    fn pruned(of: &[DbBackup]) -> Vec<String> {
        let mut ids: Vec<_> = to_prune(of.to_vec(), NOW, |b| b.backup_id != "cut")
            .into_iter()
            .map(|b| b.backup_id)
            .collect();
        ids.sort();
        ids
    }

    fn nights(n: u64) -> Vec<DbBackup> {
        let night = |i| taken_here(&format!("n{i:02}"), NOW - i * DAY, BackupStatus::Complete);
        (0..n).map(night).collect()
    }

    #[test]
    fn a_placed_backup_waits_however_many_nights_pass() {
        let mut all = nights(14);
        all.push(placed("lost", NOW - 100 * DAY, None));
        // Nor does it cost the new database one of its own.
        assert_eq!(pruned(&all), [] as [&str; 0]);
        all.extend(nights(16).split_off(14));
        assert_eq!(pruned(&all), ["n14", "n15"]);
    }

    #[test]
    fn once_restored_it_ages_from_that_day() {
        let restored = NOW - 5 * DAY - 1;
        let mut all = nights(14);
        all.push(placed("lost", NOW - 100 * DAY, Some(restored)));
        assert_eq!(pruned(&all), ["n13"]);
        let mut all = nights(6);
        all.extend((0..8).map(|i| taken_here(&format!("m{i}"), NOW - i, BackupStatus::Complete)));
        all.push(placed("lost", NOW - 100 * DAY, Some(restored)));
        assert_eq!(pruned(&all), ["lost"]);
    }

    #[test]
    fn what_was_cut_off_goes_and_what_runs_stays() {
        let mut cut = placed("cut", NOW, None);
        cut.status = BackupStatus::Pending;
        // Its file is whole: only its row was left to finish.
        let mut whole = placed("whole", NOW - 100 * DAY, None);
        whole.status = BackupStatus::Pending;
        let stale = NOW - Store::BACKUP_STALE_MS;
        let all = [
            cut,
            whole,
            taken_here("runs", stale + 1, BackupStatus::Pending),
            taken_here("stale", stale, BackupStatus::Pending),
            taken_here("f0", NOW, BackupStatus::Failed),
            taken_here("f1", NOW - 1, BackupStatus::Failed),
            taken_here("f2", NOW - 2, BackupStatus::Failed),
            taken_here("f3", NOW - 3, BackupStatus::Failed),
        ];
        assert_eq!(pruned(&all), ["cut", "f3", "stale"]);
        assert_eq!(pruned(&[]), [] as [&str; 0]);
    }

    #[test]
    fn a_nightly_backup_is_due_whatever_was_placed() {
        assert!(nightly_due(&[], NOW));
        for restored in [None, Some(NOW)] {
            assert!(nightly_due(&[placed("lost", NOW - 1, restored)], NOW));
        }
        let last = |at, status| [taken_here("a", at, status)];
        for ended in [BackupStatus::Complete, BackupStatus::Failed] {
            assert!(!nightly_due(&last(NOW - DAY + 1, ended), NOW));
            assert!(nightly_due(&last(NOW - DAY, ended), NOW));
        }
        assert!(nightly_due(&last(NOW, BackupStatus::Pending), NOW));
    }
}
