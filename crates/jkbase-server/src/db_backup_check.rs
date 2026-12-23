//! Whether a local managed-DB backup still is what was stored: asked before each restore, before a
//! damaged one is deleted (`db_backup_prune`), and of every backup from time to time, so that a
//! damaged one is known while others are left to restore.
//!
//! - **A file proves its damage, a failed read doesn't**: one that is gone, of another length, or
//!   of other bytes, twice read from the disk. After an error the row stays as it is.
//! - **All files of a project gone at once prove nothing of any**: their folder is away, not mounted
//!   yet or moved, and may come back. That is a fault of the machine, for the log
//!   ([`Found::Away`]).
//! - **A backup without a checksum** (from before they were kept) can only be missed or be of
//!   another length.
//! - **A mark isn't for ever**: a file put back, or read well after all, clears it. One that was
//!   gone, or of another length, is read as soon as it is as long as it should be, whatever its
//!   times say: a folder that comes back leaves them as they were.
//! - **The round costs tenants nothing**: its thread is served by the disk only when nobody else
//!   asks, it reads one file at a time at [`RATE`], and leaves nothing in the page cache.
//! - **One bad backup hides no other**: a row that can't be read, or a panic, costs that one's check.

use crate::db_backup_store::BackupStore;
use crate::db_ops::now_ms;
use anyhow::{Context, Result};
use futures_util::FutureExt;
use jkbase_control::store::{BackupStatus, DbBackup, FileFound, Store};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::{error, info, warn};

/// How often every file's being there and length are looked at.
const TICK: Duration = Duration::from_secs(60 * 60);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// How often a file is read whole. With 14 nights kept, two or three times in its life.
const BYTES_EVERY_MS: u64 = 7 * DAY_MS;
/// After a read that failed, the next try.
const RETRY_MS: u64 = DAY_MS;
/// Bytes a second: a tenth of what a hard disk reads, and still terabytes a week.
const RATE: u64 = 8 << 20;
/// A file's change time comes from a coarser clock than ours.
const CLOCK_SLACK_MS: u64 = 1000;

/// How closely a file is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    /// That it is there, and its length.
    Length,
    /// Its bytes too, as fast as they come: somebody waits.
    Bytes,
    /// Its bytes too, off the disk itself, at so many a second.
    Slowly(u64),
}

#[derive(Debug)]
pub(crate) enum Found {
    /// Nothing is wrong with it as far as was looked. At its start.
    Sound(File),
    Damaged(Damage),
    /// Neither it nor any other of its project's is there. Why, for the log.
    Away(String),
}

/// How a file isn't what was stored.
#[derive(Debug)]
pub(crate) struct Damage {
    found: FileFound,
    /// For the log.
    pub(crate) why: String,
}

impl Found {
    fn misfit(why: String) -> Self {
        let found = FileFound::GoneOrResized;
        Self::Damaged(Damage { found, why })
    }
}

/// Look at `backup`'s file. An error says nothing of the file.
pub(crate) async fn look(files: &BackupStore, backup: &DbBackup, how: Look) -> Result<Found> {
    let opened = files.open_read(&backup.project_id, &backup.backup_id).await;
    let mut file = match opened {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => {
            return Ok(match files.committed(&backup.project_id).await {
                // It came back as we looked.
                Ok(there) if there.contains(&backup.backup_id) => {
                    Found::Away("its file comes and goes".into())
                }
                Ok(there) if !there.is_empty() => Found::misfit("its file is gone".into()),
                Ok(_) => Found::Away("no backup file is in the project's folder".into()),
                Err(e) => Found::Away(format!("{e:#}")),
            });
        }
        Err(e) => return Err(e),
    };
    let is = file.metadata().await.context("look at the backup")?.len();
    // A row that has a checksum has the length; older ones may not.
    if is != backup.size_bytes && (backup.size_bytes > 0 || backup.sha256.is_some()) {
        let was = backup.size_bytes;
        return Ok(Found::misfit(format!("{is} bytes long, stored as {was}")));
    }
    let (Some(stored), true) = (&backup.sha256, how != Look::Length) else {
        return Ok(Found::Sound(file));
    };
    // The second time off the disk in any case: what the first got may be memory's fault.
    for again in [false, true] {
        let rate = match how {
            Look::Slowly(rate) => Some(rate),
            _ => None,
        };
        if again || rate.is_some() {
            forget_cached(&file);
        }
        if sha256(&mut file, rate).await.context("read the backup")? == *stored {
            file.rewind().await.context("rewind the backup")?;
            return Ok(Found::Sound(file));
        }
    }
    Ok(Found::Damaged(Damage {
        found: FileFound::OtherBytes,
        why: "its bytes are not those stored".into(),
    }))
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Of all of `file`, hex. At `rate` bytes a second, if given, and then nothing stays cached.
async fn sha256(file: &mut File, rate: Option<u64>) -> std::io::Result<String> {
    file.seek(SeekFrom::Start(0)).await?;
    let start = tokio::time::Instant::now();
    let mut buf = vec![0u8; 256 * 1024];
    let (mut sha, mut total) = (Sha256::new(), 0u64);
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        total += n as u64;
        if let Some(rate) = rate {
            forget_cached(file);
            let due = Duration::from_secs_f64(total as f64 / rate as f64);
            tokio::time::sleep_until(start + due).await;
        }
    }
    Ok(sha.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Have the next read of `file` come from the disk. Best effort: only that is lost.
fn forget_cached(file: &File) {
    // SAFETY: a plain syscall on a descriptor that is open, no pointers.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

/// Put on record what a look begun at `at_ms` found of `backup`'s file.
pub(crate) fn record(store: &Store, backup: &DbBackup, at_ms: u64, damaged: Option<&Damage>) {
    // One without a checksum has nothing to note but a change.
    if backup.is_damaged() == damaged.is_some() && backup.sha256.is_none() {
        return;
    }
    let (project, id) = (&backup.project_id, &backup.backup_id);
    let found = damaged.map_or(FileFound::Good, |d| d.found);
    match store.record_db_backup_check(backup, at_ms, found) {
        Ok(true) => match damaged {
            Some(Damage { why, .. }) if !backup.is_damaged() => {
                error!(%project, backup = %id, why, "a managed-db backup is damaged: it can't be restored any more")
            }
            None if backup.is_damaged() => {
                info!(%project, backup = %id, "a managed-db backup marked damaged is good again")
            }
            _ => {}
        },
        // Nothing new; or deleted, or stored anew, meanwhile.
        Ok(false) => {}
        Err(e) => {
            warn!(%project, backup = %id, error = %e, "what a check of a managed-db backup found is not on record")
        }
    }
}

/// Check all backups, over and over, on a thread that yields the machine to tenants.
pub(crate) fn start(store: Store, files: Arc<BackupStore>) -> std::io::Result<()> {
    let run = move || {
        if let Err(e) = crate::offsite::priority::lower_this_thread() {
            warn!(error = %e, "couldn't lower the priority of the thread that checks db backups");
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build();
        match rt {
            // It sleeps before each round, so one that always panics doesn't spin.
            Ok(rt) => outlive_panics(|| rt.block_on(rounds(&store, &files))),
            Err(e) => error!(error = %e, "db backups are not checked: no runtime"),
        }
    };
    std::thread::Builder::new()
        .name("db-backup-check".into())
        .spawn(run)
        .map(|_| ())
}

/// Run `run` until it returns.
fn outlive_panics(mut run: impl FnMut()) {
    while catch_unwind(AssertUnwindSafe(&mut run)).is_err() {
        error!("checking db backups failed in the server; it starts over");
    }
}

async fn rounds(store: &Store, files: &BackupStore) {
    let mut unread = HashMap::new();
    loop {
        tokio::time::sleep(TICK).await;
        if let Err(e) = round(store, files, &mut unread, now_ms, RATE).await {
            warn!(error = %e, "db backups: not all could be checked; the next round is in an hour");
        }
    }
}

/// Look at every backup once. `unread`: when reading one last failed, by its id.
async fn round(
    store: &Store,
    files: &BackupStore,
    unread: &mut HashMap<String, u64>,
    clock: impl Fn() -> u64,
    rate: u64,
) -> Result<()> {
    unread.retain(|_, at| clock().abs_diff(*at) < RETRY_MS);
    // The project whose files are away: once told is enough.
    let mut away = None;
    for (project, id) in store.db_backup_ids()? {
        if away.as_ref() == Some(&project) {
            continue;
        }
        let one = check(store, files, (&project, &id), unread, &clock, rate);
        match AssertUnwindSafe(one).catch_unwind().await {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(why))) => {
                error!(%project, why, "the managed-db backups of a project are not where they were stored: is their disk mounted? None is marked damaged for that, and none can be restored until they are back");
                away = Some(project);
            }
            Ok(Err(e)) => {
                warn!(%project, backup = %id, error = %format!("{e:#}"),
                    "a managed-db backup could not be read, which says nothing of it; tried again later");
            }
            Err(_) => {
                unread.insert(id.clone(), now_ms());
                error!(%project, backup = %id, "checking a managed-db backup failed in the server; the others are checked");
            }
        }
    }
    Ok(())
}

/// Look at one backup, and put on record what is found. `Some`, and nothing on record, if all of
/// its project's files are away.
async fn check(
    store: &Store,
    files: &BackupStore,
    (project, id): (&str, &str),
    unread: &mut HashMap<String, u64>,
    clock: &impl Fn() -> u64,
    rate: u64,
) -> Result<Option<String>> {
    // As it is by now: those before it may have taken hours.
    let row = store.get_db_backup(project, id).context("its record")?;
    let Some(row) = row.filter(|r| r.status == BackupStatus::Complete) else {
        return Ok(None);
    };
    let at = clock();
    let read = !unread.contains_key(id) && bytes_due(&row, changed_ms(files, &row).await, at);
    let how = match read {
        true => Look::Slowly(rate),
        false => Look::Length,
    };
    match look(files, &row, how).await {
        Ok(Found::Damaged(damage)) => {
            if damage.found == FileFound::GoneOrResized {
                // What comes back is another file.
                unread.remove(id);
            }
            record(store, &row, at, Some(&damage));
        }
        // Its length alone clears only one that nothing more is known of.
        Ok(Found::Sound(_)) if read || row.is_unchecked() => record(store, &row, at, None),
        Ok(Found::Sound(_)) => {}
        Ok(Found::Away(why)) => return Ok(Some(why)),
        Err(e) => {
            unread.insert(id.to_string(), at);
            return Err(e);
        }
    }
    Ok(None)
}

/// Whether `backup`'s file, last `changed` then, is to be read whole at `now`: a week after it last
/// was, when one found to be of other bytes was changed since, or when that is not on record: one
/// that was gone or of another length ([`look`] reads none that still is).
fn bytes_due(backup: &DbBackup, changed: Option<u64>, now: u64) -> bool {
    let Some(at) = backup.checked_at_ms else {
        return backup.sha256.is_some();
    };
    let put_back = || changed.is_some_and(|c| c + CLOCK_SLACK_MS >= at);
    now.abs_diff(at) >= BYTES_EVERY_MS || (backup.is_damaged() && put_back())
}

/// When `backup`'s file, or its name, last changed.
pub(crate) async fn changed_ms(files: &BackupStore, backup: &DbBackup) -> Option<u64> {
    let path = files
        .committed_path(&backup.project_id, &backup.backup_id)
        .ok()?;
    let meta = tokio::fs::metadata(path).await.ok()?;
    let ms = meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000;
    u64::try_from(ms).ok()
}

#[cfg(test)]
pub(crate) mod tests;
