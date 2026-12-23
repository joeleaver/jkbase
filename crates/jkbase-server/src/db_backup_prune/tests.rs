use super::*;
use crate::db_backup_check::tests::Kept;
use jkbase_control::store::{BackupStatus, FileFound, PlacedBackup};

const HOUR_MS: u64 = 60 * 60 * 1000;

impl Kept {
    async fn prune(&self) {
        prune(&self.store, &self.files, "p").await;
    }

    fn mark(&self, id: &str, found: FileFound) {
        let row = self.row(id);
        let marked = self.store.record_db_backup_check(&row, now_ms(), found);
        assert!(marked.unwrap());
    }

    /// `n` backups, all marked, oldest first; each file holds what `bytes` says.
    fn marked(&self, n: usize, bytes: &[u8]) -> Vec<String> {
        let ids: Vec<_> = (0..n).map(|_| self.add_after_the_last(b"tar")).collect();
        for id in &ids {
            std::fs::write(self.file(id), bytes).unwrap();
            self.mark(id, FileFound::OtherBytes);
        }
        ids
    }

    /// One made a moment later, so that their order is known.
    fn add_after_the_last(&self, bytes: &[u8]) -> String {
        std::thread::sleep(std::time::Duration::from_millis(2));
        self.add(bytes, true)
    }

    fn listed(&self) -> usize {
        self.store.list_db_backups("p").unwrap().len()
    }
}

/// Its folder is away for one round, then back as it was: a mount that was late, say.
#[tokio::test]
async fn a_folder_away_for_a_while_costs_no_backup() {
    for (root, begun_anew) in [(false, false), (true, false), (false, true)] {
        let mut k = Kept::new();
        let ids: Vec<_> = (0..14).map(|_| k.add_after_the_last(b"tar")).collect();
        let dir = k.dir.path().join(match root {
            true => "db-backups",
            false => "db-backups/p",
        });
        let aside = k.dir.path().join("aside");
        std::fs::rename(&dir, &aside).unwrap();
        // A backup made meanwhile begins a new folder, in which all the others are missing.
        let made = begun_anew.then(|| {
            std::fs::create_dir(&dir).unwrap();
            k.add_after_the_last(b"new")
        });
        // Long after the files last changed, which their return leaves as it is.
        let now = now_ms() + HOUR_MS;
        k.round(now).await;
        for id in &ids {
            assert_eq!(k.row(id).is_damaged(), begun_anew);
        }
        k.prune().await;
        // Its new one is the 15th: the oldest has had its time.
        let left = ids.len() - usize::from(begun_anew);
        assert_eq!(k.listed(), left + usize::from(begun_anew));

        if let Some(id) = &made {
            std::fs::rename(k.file(id), aside.join(format!("{id}.tar"))).unwrap();
            std::fs::remove_dir(&dir).unwrap();
        }
        std::fs::rename(&aside, &dir).unwrap();
        // Before the next round, too.
        k.prune().await;
        k.round(now + HOUR_MS).await;
        k.prune().await;
        for id in &ids[ids.len() - left..] {
            assert!(k.row(id).is_good() && k.file(id).exists());
        }
    }
}

#[tokio::test]
async fn a_marked_backup_that_reads_well_is_kept_and_its_mark_goes() {
    let k = Kept::new();
    let ids = k.marked(8, b"tar");
    k.prune().await;
    assert!(k.row(&ids[0]).is_good());
    // Only one is read each time, and no other goes for that.
    assert!(k.row(&ids[1]).is_damaged());
    k.prune().await;
    assert_eq!(k.listed(), 8);
    assert!(k.row(&ids[1]).is_good());

    // Good, but past a good one's time.
    let k = Kept::new();
    let old = k.marked(8, b"tar");
    let new: Vec<_> = (0..14).map(|_| k.add_after_the_last(b"tar")).collect();
    k.prune().await;
    assert!(k.store.get_db_backup("p", &old[0]).unwrap().is_none());
    assert!(!k.file(&old[0]).exists());
    assert_eq!(k.listed(), 21);
    assert!(new.iter().all(|id| k.row(id).is_good()));
}

#[tokio::test]
async fn one_still_damaged_goes_with_its_file() {
    let k = Kept::new();
    let ids = k.marked(8, b"tax");
    for left in [7, 6, 6] {
        k.prune().await;
        assert_eq!(k.listed(), left);
    }
    assert!(!k.file(&ids[1]).exists() && k.file(&ids[2]).exists());
}

/// Put back between the look and the deletion, as while another is read; then the folder goes in
/// between.
#[tokio::test]
async fn one_put_back_after_it_was_looked_at_stays() {
    let k = Kept::new();
    let ids: Vec<_> = (0..16).map(|_| k.add_after_the_last(b"tar")).collect();
    let aside = k.dir.path().join("aside");
    std::fs::rename(k.file(&ids[0]), &aside).unwrap();
    std::fs::remove_file(k.file(&ids[1])).unwrap();
    k.mark(&ids[0], FileFound::GoneOrResized);
    k.mark(&ids[1], FileFound::GoneOrResized);
    let past = async || past_bound(&k.store, &k.files, "p").await;
    let seen = past().await;
    assert_eq!(seen.len(), 2);
    std::fs::rename(&aside, k.file(&ids[0])).unwrap();
    delete(&k.store, &k.files, seen).await;
    assert!(k.file(&ids[0]).exists() && k.row(&ids[0]).is_damaged());
    assert!(k.store.get_db_backup("p", &ids[1]).unwrap().is_none());

    // Gone among others, then all are.
    std::fs::remove_file(k.file(&ids[0])).unwrap();
    let seen = past().await;
    assert_eq!(seen.len(), 1);
    std::fs::rename(k.dir.path().join("db-backups/p"), &aside).unwrap();
    delete(&k.store, &k.files, seen).await;
    assert!(k.row(&ids[0]).is_damaged());
}

/// Have the file of `id` not even open, but be one that could be deleted.
fn unopenable(k: &Kept, id: &str) {
    std::fs::remove_file(k.file(id)).unwrap();
    std::os::unix::fs::symlink(k.file(id), k.file(id)).unwrap();
}

/// Have the file of `id` open, and no read of it work.
fn unreadable(k: &Kept, id: &str) {
    let file = k.file(id);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let len = file.metadata().unwrap().len();
    k.store.complete_db_backup("p", id, len, "aa", "").unwrap();
    k.mark(id, FileFound::OtherBytes);
}

/// And it keeps no other from being looked at, until there are so many that no more are made.
#[tokio::test]
async fn one_that_cannot_be_read_stays_up_to_the_cap() {
    let k = Kept::new();
    let ids = k.marked(9, b"tax");
    unreadable(&k, &ids[0]);
    unopenable(&k, &ids[1]);
    k.prune().await;
    assert!(k.row(&ids[0]).is_damaged() && k.row(&ids[1]).is_damaged());
    assert!(k.store.get_db_backup("p", &ids[2]).unwrap().is_none());

    let k = Kept::new();
    for id in k.marked(Store::MAX_DB_BACKUPS_PER_PROJECT, b"tax") {
        unopenable(&k, &id);
    }
    k.prune().await;
    assert_eq!(k.listed(), Store::MAX_DB_BACKUPS_PER_PROJECT);
    let full = k.store.create_db_backup_auto("p", "t").unwrap_err();
    assert!(full.to_string().contains("backup limit reached"), "{full}");
}

/// Else its file would be there with nothing to say so, and more with every backup.
#[tokio::test]
async fn one_whose_file_cannot_be_deleted_stays_listed() {
    let k = Kept::new();
    let ids: Vec<_> = (0..15).map(|_| k.add_after_the_last(b"tar")).collect();
    // Unlinking a directory fails.
    std::fs::remove_file(k.file(&ids[0])).unwrap();
    std::fs::create_dir(k.file(&ids[0])).unwrap();
    k.prune().await;
    assert_eq!(k.listed(), 15);
    std::fs::remove_dir(k.file(&ids[0])).unwrap();
    k.prune().await;
    assert_eq!(k.listed(), 14);
}

/// Of what `restore-db` was cut off placing, the server deletes only what holds nothing.
#[tokio::test]
async fn pruning_keeps_an_unfinished_placed_backup_that_is_whole() {
    let k = Kept::new();
    let generation = k.store.project_generation("p").unwrap().unwrap();
    for backup_id in ["whole", "none"] {
        k.store
            .place_db_backup(PlacedBackup {
                project_id: "p",
                generation: &generation,
                backup_id,
                record: backup_id,
                taken_unix: 1,
                size_bytes: 1,
                summary: "",
            })
            .unwrap();
    }
    std::fs::write(k.file("whole"), b"x").unwrap();
    k.prune().await;
    assert_eq!(k.listed(), 1);
    assert_eq!(k.row("whole").status, BackupStatus::Pending);
    assert!(k.file("whole").exists());
}
