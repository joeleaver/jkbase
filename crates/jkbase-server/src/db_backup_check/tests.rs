use super::*;
use jkbase_control::store::{Project, ProjectState};
use std::path::PathBuf;

const FAST: u64 = 1 << 40;

pub(crate) struct Kept {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) store: Store,
    pub(crate) files: BackupStore,
    unread: HashMap<String, u64>,
}

impl Kept {
    /// A project with no backups.
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        let project = Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        };
        store.create_project(&project).unwrap();
        std::fs::create_dir_all(dir.path().join("db-backups/p")).unwrap();
        Self {
            files: BackupStore::new(dir.path()),
            dir,
            store,
            unread: HashMap::new(),
        }
    }

    /// A backup of `bytes`, with their checksum or without.
    pub(crate) fn add(&self, bytes: &[u8], sha: bool) -> String {
        let id = self
            .store
            .create_db_backup_auto("p", "t")
            .unwrap()
            .backup_id;
        std::fs::write(self.file(&id), bytes).unwrap();
        let len = bytes.len() as u64;
        if sha {
            let sha = format!("{:x}", Sha256::digest(bytes));
            self.store
                .complete_db_backup("p", &id, len, &sha, "")
                .unwrap();
        } else {
            self.store
                .set_db_backup_status("p", &id, BackupStatus::Complete, len, "")
                .unwrap();
        }
        id
    }

    pub(crate) fn file(&self, id: &str) -> PathBuf {
        self.files.committed_path("p", id).unwrap()
    }

    pub(crate) fn row(&self, id: &str) -> DbBackup {
        self.store.get_db_backup("p", id).unwrap().unwrap()
    }

    pub(crate) async fn round(&mut self, at: u64) {
        round(&self.store, &self.files, &mut self.unread, || at, FAST)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_file_gone_or_cut_short_is_known_within_the_hour() {
    let mut k = Kept::new();
    let all = [true, false].map(|sha| [(); 3].map(|()| k.add(b"tar", sha)));
    for [_, short, gone] in &all {
        std::fs::write(k.file(short), b"ta").unwrap();
        std::fs::remove_file(k.file(gone)).unwrap();
    }
    k.round(now_ms()).await;
    for [good, short, gone] in &all {
        assert!(k.row(good).is_good());
        assert!(k.row(short).is_damaged() && k.row(gone).is_damaged());
    }
    // Put back, they are good again.
    for [_, short, gone] in &all {
        std::fs::write(k.file(short), b"tar").unwrap();
        std::fs::write(k.file(gone), b"tar").unwrap();
    }
    k.round(now_ms()).await;
    for id in all.iter().flatten() {
        assert!(k.row(id).is_good());
    }
}

#[tokio::test]
async fn other_bytes_are_found_in_a_week_and_only_a_changed_file_is_read_again() {
    let mut k = Kept::new();
    let (id, old) = (k.add(b"tar", true), k.add(b"tar", false));
    for id in [&id, &old] {
        std::fs::write(k.file(id), b"tax").unwrap();
    }
    let now = now_ms();
    k.round(now).await;
    assert!(k.row(&id).is_good(), "its length says nothing");
    let found = now + BYTES_EVERY_MS + 1;
    k.round(found).await;
    assert_eq!(k.row(&id).damaged_at_ms, Some(found));
    assert_eq!(k.row(&id).checked_at_ms, Some(found));
    assert!(k.row(&old).is_good() && k.row(&old).is_unchecked());

    // Of the right length, and so no proof.
    k.round(found + 1).await;
    assert!(k.row(&id).is_damaged());
    assert_eq!(k.row(&id).checked_at_ms, Some(found), "it is not read");
    k.round(found + BYTES_EVERY_MS).await;
    assert!(k.row(&id).is_damaged());

    // Asked for: the off-host job read it otherwise.
    let id = k.add(b"tar", true);
    std::fs::write(k.file(&id), b"tax").unwrap();
    k.store.recheck_db_backup("p", &id).unwrap();
    k.round(now).await;
    assert!(k.row(&id).is_damaged());
}

#[tokio::test]
async fn a_read_that_fails_proves_nothing_and_is_tried_again_in_a_day() {
    let mut k = Kept::new();
    let id = k.add(b"tar", true);
    // It opens, and no read of it works.
    std::fs::remove_file(k.file(&id)).unwrap();
    std::fs::create_dir(k.file(&id)).unwrap();
    let len = k.file(&id).metadata().unwrap().len();
    let sha = format!("{:x}", Sha256::digest(b"tar"));
    k.store.complete_db_backup("p", &id, len, &sha, "").unwrap();
    k.store.recheck_db_backup("p", &id).unwrap();
    let now = now_ms();
    k.round(now).await;
    assert!(k.row(&id).is_good());
    assert_eq!(k.row(&id).checked_at_ms, None, "nor is it checked");
    assert_eq!(k.unread.get(&id), Some(&now));
    k.round(now + RETRY_MS - 1).await;
    assert_eq!(k.unread.get(&id), Some(&now), "not yet");
    k.round(now + RETRY_MS).await;
    assert_eq!(k.unread.get(&id), Some(&(now + RETRY_MS)));
}

#[test]
fn when_bytes_are_due() {
    let k = Kept::new();
    let mut row = k.row(&k.add(b"tar", true));
    let at = 1000 * DAY_MS;
    row.checked_at_ms = Some(at);
    assert!(!bytes_due(&row, Some(at + 5), at + BYTES_EVERY_MS - 1));
    assert!(bytes_due(&row, None, at + BYTES_EVERY_MS));
    assert!(
        bytes_due(&row, None, at - BYTES_EVERY_MS),
        "the clock was off"
    );
    row.damaged_at_ms = Some(at);
    assert!(!bytes_due(&row, None, at + 1));
    assert!(!bytes_due(&row, Some(at - DAY_MS), at + 1));
    assert!(bytes_due(&row, Some(at + 1), at + 2));
    row.checked_at_ms = None;
    assert!(bytes_due(&row, None, at));
    row.sha256 = None;
    assert!(
        !bytes_due(&row, None, at),
        "there is nothing to hold them against"
    );
}

/// What a restore sends is the file that was checked, from its start.
#[tokio::test]
async fn a_sound_file_is_handed_over_open_at_its_start() {
    let k = Kept::new();
    let row = k.row(&k.add(b"tar", true));
    for how in [Look::Length, Look::Bytes, Look::Slowly(FAST)] {
        let Found::Sound(mut f) = look(&k.files, &row, how).await.unwrap() else {
            panic!("{how:?}");
        };
        let mut got = Vec::new();
        f.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"tar");
    }
    assert!(k.dir.path().exists());
}

#[tokio::test(start_paused = true)]
async fn a_round_reads_no_faster_than_told() {
    let k = Kept::new();
    let row = k.row(&k.add(&vec![7; 1 << 20], true));
    let start = tokio::time::Instant::now();
    look(&k.files, &row, Look::Slowly(1 << 18)).await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(4));
}

/// Whichever of its folders is missing, or if it is empty. One file missing among others is gone.
#[tokio::test]
async fn files_that_are_all_away_are_not_damaged() {
    let mut k = Kept::new();
    let ids = [k.add(b"tar", true), k.add(b"tar", false)];
    let marked = k.add(b"tar", true);
    k.store
        .record_db_backup_check(&k.row(&marked), 5, FileFound::GoneOrResized)
        .unwrap();
    for id in ids.iter().chain([&marked]) {
        std::fs::remove_file(k.file(id)).unwrap();
    }
    for gone in ["", "db-backups/p", "db-backups"] {
        if !gone.is_empty() {
            std::fs::remove_dir(k.dir.path().join(gone)).unwrap();
        }
        k.round(now_ms()).await;
        assert!(ids.iter().all(|id| k.row(id).is_good()), "{gone}");
        assert!(k.row(&marked).is_damaged());
        let found = look(&k.files, &k.row(&ids[0]), Look::Bytes).await;
        assert!(matches!(found.unwrap(), Found::Away(_)));
        assert!(k.unread.is_empty(), "back, it is read at once");
    }
    std::fs::create_dir_all(k.dir.path().join("db-backups/p")).unwrap();
    std::fs::write(k.file(&ids[0]), b"tar").unwrap();
    k.round(now_ms()).await;
    assert!(k.row(&ids[0]).is_good() && k.row(&ids[1]).is_damaged());
}

/// The first of each two reads gets other bytes than are on the disk by the second.
#[tokio::test(start_paused = true)]
async fn other_bytes_read_once_prove_nothing() {
    let k = Kept::new();
    let good = vec![7; 512 << 10];
    let row = k.row(&k.add(&good, true));
    let file = k.file(&row.backup_id);
    let mut bad = good.clone();
    bad[0] ^= 1;
    std::fs::write(&file, &bad).unwrap();
    // It reads a quarter of a MiB, then waits a second.
    let mend = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(&file, &good).unwrap();
    };
    let (found, ()) = tokio::join!(look(&k.files, &row, Look::Slowly(256 << 10)), mend);
    assert!(matches!(found.unwrap(), Found::Sound(_)));
}

#[tokio::test]
async fn a_row_that_cannot_be_read_and_a_panic_cost_no_other_its_check() {
    let mut k = Kept::new();
    let ids = [(); 4].map(|()| k.add(b"tar", true));
    for id in &ids {
        std::fs::write(k.file(id), b"ta").unwrap();
    }
    // In the order they are looked at.
    let order = k.store.db_backup_ids().unwrap();
    let order: Vec<_> = order.into_iter().map(|(_, id)| id).collect();
    k.store.break_db_backup_row(&order[0]);
    let asked = std::cell::Cell::new(0);
    let clock = || {
        asked.set(asked.get() + 1);
        assert_ne!(asked.get(), 1, "a panic at the first that is looked at");
        now_ms()
    };
    round(&k.store, &k.files, &mut k.unread, clock, FAST)
        .await
        .unwrap();
    assert!(!k.row(&order[1]).is_damaged());
    assert!(k.row(&order[2]).is_damaged() && k.row(&order[3]).is_damaged());
}

#[test]
fn the_checker_starts_over_after_a_panic() {
    let mut runs = 0;
    outlive_panics(|| {
        runs += 1;
        assert_eq!(runs, 3);
    });
    assert_eq!(runs, 3);
}
