//! Bringing one copy into staging: record, index, part lists, parts. Nothing here is trusted
//! until checked, and nothing here touches live data.
//!
//! **What vouches for the bytes.** The catalogue row (ours) names the record's exact version and
//! the index file's hash; the index names each part's; so a swapped file is refused whoever wrote
//! it. Records are sealed to public keys, so opening one proves nothing by itself: a copy of the
//! project as it is now must also be sealed under the project's own data key (P0-RST-2).
//!
//! **Which key opens the parts.** With that data key, each part's key derives from its file id
//! and the part lists aren't needed. A deleted project's data key went with it, so only the lists,
//! opened with the recovery key, hold its files' keys.

use super::super::copy_job::{catalogue_file, record_schedule};
use super::super::files_send::sent_segment;
use super::super::part_lists::file_ref;
use super::pick::Picked;
use super::{Opener, Sources};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, TryStreamExt};
use jkbase_backup::record::open_record;
use jkbase_backup::{
    CopyRecord, Error as BackupError, FileRef, FileRole, ItemKind, fetch_envelope, fetch_file,
    fetch_part_list,
};
use jkbase_control::store::{CopySchedule, DataKeyState, Store};
use jkbase_objectstore::{
    BackupCopyReader, CheckedCopy, ObjectStore, SentSegment, ViewPart, check_backup_copy,
};
use jkbase_s3::S3Client;
use jkbase_seal::{DataKey, ObjectId, SealError};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Parts fetched at once. Each is at most a multipart part (5 GiB) on disk twice.
const FETCHES: usize = 8;
const PAGE: usize = 1024;
/// Tries per file: a million-part restore must not start over for one dropped connection.
const TRIES: u32 = 4;
/// Left free beyond what the parts need: the index, scratch copies, the control store.
const SPARE_BYTES: u64 = 1 << 30;

/// Where one restore builds: `root` becomes the project's object store.
pub(super) struct Staging {
    pub(super) root: PathBuf,
    /// Sealed downloads and the index under check. Emptied at every start.
    pub(super) scratch: PathBuf,
}

pub(super) struct Fetched {
    pub(super) checked: CheckedCopy,
    /// Parts the provider no longer holds, or holds damaged: segment id and why.
    pub(super) lost: BTreeMap<String, String>,
    /// The parts are sealed under the project's present data key, so its index may go on naming
    /// them.
    pub(super) same_key: bool,
}

/// Why a file didn't arrive.
enum Failed {
    /// Asked and answered: the provider doesn't hold what the copy names.
    Lost(String),
    /// Anything else (a refused key, the network, our disk) says nothing about the copy.
    Abort(anyhow::Error),
}

fn judge(e: BackupError) -> Failed {
    use jkbase_s3::Error as S3;
    match e {
        BackupError::S3(S3::Api { ref status, .. }) if status.as_u16() == 404 => {
            Failed::Lost("gone from the backup bucket".into())
        }
        BackupError::S3(S3::Protocol(why)) => Failed::Lost(format!("damaged: {why}")),
        BackupError::Mismatch { why, .. } => Failed::Lost(format!("damaged: {why}")),
        BackupError::BadRecord(why) => Failed::Lost(format!("damaged: {why}")),
        BackupError::Seal(SealError::Io(e)) => Failed::Abort(e.into()),
        BackupError::Seal(e) => Failed::Lost(format!("damaged: {e}")),
        e => Failed::Abort(e.into()),
    }
}

/// Run `f` until it gives a verdict, or the provider failed [`TRIES`] times.
async fn tries<T, F>(mut f: impl FnMut() -> F) -> Result<T, Failed>
where
    F: Future<Output = jkbase_backup::Result<T>>,
{
    let mut n = 1;
    loop {
        let e = match f().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let passing = match &e {
            BackupError::S3(jkbase_s3::Error::Http(_) | jkbase_s3::Error::Protocol(_)) => true,
            BackupError::S3(jkbase_s3::Error::Api { status, .. }) => {
                status.is_server_error() || status.as_u16() == 429
            }
            _ => false,
        };
        if !passing || n == TRIES {
            return Err(judge(e));
        }
        tokio::time::sleep(Duration::from_millis(250 << n)).await;
        n += 1;
    }
}

/// A file the restore can't do without.
fn needed(what: &str) -> impl Fn(Failed) -> anyhow::Error + '_ {
    move |f| match f {
        Failed::Lost(why) => anyhow::anyhow!("the copy's {what}: {why}; pick another copy"),
        Failed::Abort(e) => e.context(format!("fetching the copy's {what}")),
    }
}

/// Fetch and check the picked copy into `st`, reusing parts an earlier run of it left there.
pub(super) async fn fetch(
    control: &Store,
    from: &Sources<'_>,
    opener: &Opener,
    picked: &Picked,
    st: &Staging,
) -> Result<Fetched> {
    let own = match picked.copy.schedule {
        CopySchedule::Nightly => from.nightly,
        CopySchedule::Hourly => from
            .hourly
            .context("an hourly copy, and the backup config has no [hourly] section")?,
    };
    let (main, record, key) = open_copy(control, own, opener, picked).await?;
    let copy = st.scratch.join("index.redb");
    // Sealed and opened both on disk at once.
    room_for(st, main.data_size.saturating_add(main.sealed_size))?;
    tries(|| fetch_file(own, &main, &st.scratch, &copy))
        .await
        .map_err(needed("index"))?;
    let seq = picked
        .copy
        .index_seq
        .context("a files copy with no sequence")?;
    let path = copy.clone();
    let checked = tokio::task::spawn_blocking(move || check_backup_copy(&path, seq))
        .await
        .context("the copy's index broke its reader")?
        .context("the copy's index is not one this server writes; pick another copy")?;

    let mut lost = BTreeMap::new();
    let parts = BackupCopyReader::open(&copy)?;
    check_space(&parts, st, checked.part_bytes)?;
    match (&key, &record) {
        (Some(key), _) => {
            let mut after: Option<String> = None;
            loop {
                let page = parts.parts(after.as_deref(), PAGE)?;
                let Some(last) = page.last() else { break };
                after = Some(last.segment.clone());
                let mut files = Vec::with_capacity(page.len());
                for p in page {
                    let f = file_ref(key, &p.sent, FileRole::Part)
                        .context("the copy's index names a part no sender made")?;
                    files.push((p.segment, f));
                }
                fetch_parts(from.nightly, st, files, &mut lost).await?;
            }
        }
        (None, Some(record)) => by_lists(from, record, &parts, st, &mut lost).await?,
        (None, None) => bail!("no key opens this copy"),
    }
    drop(parts);
    std::fs::rename(&copy, ObjectStore::index_path(&st.root)).context("staging the index")?;
    Ok(Fetched {
        checked,
        lost,
        same_key: key.is_some(),
    })
}

/// The copy's index file, its record (with the recovery key) and the data key that seals its
/// parts (when it is the project's present one).
async fn open_copy(
    control: &Store,
    own: &S3Client,
    opener: &Opener,
    picked: &Picked,
) -> Result<(FileRef, Option<CopyRecord>, Option<DataKey>)> {
    let (pid, generation) = (&picked.project.id, &picked.project.generation);
    match opener {
        Opener::Host(host) => {
            ensure!(
                picked.same_project,
                "that copy is of a deleted project {pid}, whose data key is gone: \
                 only the recovery key opens it"
            );
            let main = picked.copy.main.as_ref().context(
                "the catalogue holds too little of that copy to open it with the host key: \
                 use the recovery key",
            )?;
            let DataKeyState::Confirmed { key, .. } =
                control.project_data_key(pid, generation, host)?
            else {
                bail!("project {pid} has no confirmed data key");
            };
            let sent = SentSegment {
                file_id: main.file_id.clone(),
                version_id: main.version_id.clone(),
                sealed_size: main.sealed_size,
                sealed_sha256: main.sealed_sha256.clone(),
                inner_size: main.inner_size,
                encoding: main.encoding.clone(),
                data_size: main.data_size,
                data_sha256: main.data_sha256.clone(),
                list: None,
            };
            Ok((file_ref(&key, &sent, FileRole::Main)?, None, Some(key)))
        }
        Opener::Recovery(identity) => {
            let row = &picked.copy;
            let sealed = tries(|| fetch_envelope(own, &row.record.name, &row.record.version_id))
                .await
                .map_err(needed("record"))?;
            let record = open_record(identity, &sealed)
                .context("opening the copy's record (is this the recovery key?)")?;
            let main = record.main().context("a record with no index")?.clone();
            let as_recorded = record.item == picked.item
                && record.kind == ItemKind::Files
                && record.schedule == record_schedule(row.schedule)
                && record.index_seq == row.index_seq
                && record.taken_unix == row.taken_unix
                && row
                    .main
                    .as_ref()
                    .is_none_or(|m| *m == catalogue_file(&main));
            ensure!(
                as_recorded,
                "the record is not the one the catalogue describes"
            );
            let key = match control.recover_project_data_key(pid, identity)? {
                Some(k) if picked.same_project && k.project_generation == *generation => {
                    ensure!(
                        k.key.object_key(&main.id) == main.key,
                        "the copy isn't sealed under project {pid}'s data key"
                    );
                    Some(k.key)
                }
                _ => None,
            };
            Ok((main, Some(record), key))
        }
    }
}

/// Fetch the parts by the keys in the record's lists, one list at a time.
async fn by_lists(
    from: &Sources<'_>,
    record: &CopyRecord,
    parts: &BackupCopyReader,
    st: &Staging,
    lost: &mut BTreeMap<String, String>,
) -> Result<()> {
    let (by_file, _) = parts.order_by_file(&st.scratch.join("by-file.redb"), &HashSet::new())?;
    // Each list validates only on its own: a file named by two is for us to refuse.
    let mut seen: HashSet<ObjectId> = record.files.iter().map(|f| f.id).collect();
    let mut lists_lost = 0;
    for l in record.files.iter().filter(|f| f.role != FileRole::Main) {
        ensure!(
            l.role == FileRole::PartList,
            "a files record names a loose part"
        );
        let entries = match fetch_list(from, record.schedule, l, &st.scratch).await {
            Ok(e) => e,
            Err(Failed::Lost(_)) => {
                lists_lost += 1;
                continue;
            }
            Err(e) => return Err(needed("part list")(e)),
        };
        for chunk in entries.chunks(PAGE) {
            let mut files = Vec::with_capacity(chunk.len());
            for f in chunk {
                ensure!(seen.insert(f.id), "the copy lists file {} twice", f.id);
                // A list outlives some of its parts: a later copy may name only the rest.
                let Some(p) = by_file.get(&f.id.to_hex())? else {
                    continue;
                };
                let listed = ViewPart {
                    segment: p.segment.clone(),
                    sent: SentSegment {
                        list: p.sent.list.clone(),
                        ..sent_segment(f)
                    },
                };
                ensure!(
                    f.role == FileRole::Part && listed == p,
                    "the copy's index and lists disagree on file {}",
                    f.id
                );
                files.push((p.segment, f.clone()));
            }
            fetch_parts(from.nightly, st, files, lost).await?;
        }
    }
    let mut after: Option<String> = None;
    loop {
        let page = parts.parts(after.as_deref(), PAGE)?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        for p in page {
            if ObjectId::from_hex(&p.sent.file_id).is_ok_and(|id| seen.contains(&id)) {
                continue;
            }
            ensure!(
                lists_lost > 0,
                "no list of the copy names file {}",
                p.sent.file_id
            );
            lost.insert(p.segment, "its part list is gone or damaged".into());
        }
    }
    Ok(())
}

/// An hourly copy's own lists are in its bucket; those it shares with a nightly one, there.
async fn fetch_list(
    from: &Sources<'_>,
    schedule: jkbase_backup::CopySchedule,
    l: &FileRef,
    scratch: &Path,
) -> Result<Vec<FileRef>, Failed> {
    if schedule == jkbase_backup::CopySchedule::Hourly
        && let Some(hourly) = from.hourly
    {
        match tries(|| fetch_part_list(hourly, l, scratch)).await {
            Err(Failed::Lost(_)) => {}
            r => return r,
        }
    }
    tries(|| fetch_part_list(from.nightly, l, scratch)).await
}

async fn fetch_parts(
    s3: &S3Client,
    st: &Staging,
    files: Vec<(String, FileRef)>,
    lost: &mut BTreeMap<String, String>,
) -> Result<()> {
    let done: Vec<_> = futures_util::stream::iter(files)
        .map(|(segment, f)| async move {
            match fetch_part(s3, st, &segment, &f).await {
                Ok(()) => Ok(None),
                Err(Failed::Lost(why)) => Ok(Some((segment, why))),
                Err(Failed::Abort(e)) => Err(e.context(format!("fetching part {}", f.id))),
            }
        })
        .buffer_unordered(FETCHES)
        .try_collect()
        .await?;
    lost.extend(done.into_iter().flatten());
    Ok(())
}

/// Part `f` at its segment's place in the staged root, whole: `fetch_file` puts it there only
/// once its hash matched, and one already there is hashed again.
async fn fetch_part(s3: &S3Client, st: &Staging, segment: &str, f: &FileRef) -> Result<(), Failed> {
    let abort = |e: anyhow::Error| Failed::Abort(e);
    let dst = ObjectStore::segment_path(&st.root, segment).map_err(|e| abort(e.into()))?;
    if holds(&dst, f).await.map_err(abort)? {
        return Ok(());
    }
    if let Some(fan) = dst.parent() {
        std::fs::create_dir_all(fan).map_err(|e| abort(e.into()))?;
    }
    tries(|| fetch_file(s3, f, &st.scratch, &dst)).await
}

/// Whether `dst` is already `f`'s data. Anything else there is removed.
async fn holds(dst: &Path, f: &FileRef) -> Result<bool> {
    let (dst, size, sha) = (dst.to_path_buf(), f.data_size, f.data_sha256.clone());
    tokio::task::spawn_blocking(move || {
        let mut file = match std::fs::File::open(&dst) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if file.metadata()?.len() == size {
            let mut h = Sha256::new();
            std::io::copy(&mut file, &mut h)?;
            let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if got == sha {
                return Ok(true);
            }
        }
        std::fs::remove_file(&dst)?;
        Ok(false)
    })
    .await?
}

/// Refuse before the first part if they can't all fit: a full disk stops every project.
pub(super) fn check_space(parts: &BackupCopyReader, st: &Staging, need: u64) -> Result<()> {
    let mut have = 0u64;
    let mut after: Option<String> = None;
    loop {
        let page = parts.parts(after.as_deref(), PAGE)?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        for p in &page {
            if let Ok(m) = std::fs::metadata(ObjectStore::segment_path(&st.root, &p.segment)?) {
                have += m.len();
            }
        }
    }
    room_for(st, need.saturating_sub(have))
}

fn room_for(st: &Staging, bytes: u64) -> Result<()> {
    let free = crate::build_disk_budget::statvfs_free_bytes(&st.root)?;
    let need = bytes.saturating_add(SPARE_BYTES);
    ensure!(
        free >= need,
        "the restore needs {need} bytes free, there are {free}"
    );
    Ok(())
}
