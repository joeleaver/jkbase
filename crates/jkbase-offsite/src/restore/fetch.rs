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
use super::super::part_lists::file_ref;
use super::pick::Picked;
use super::room::{Estimate, Free, Need, Room};
use super::{Opener, Sources};
use anyhow::{Context, Result, bail, ensure};
use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, TryStreamExt};
use jkbase_backup::record::open_record;
use jkbase_backup::{
    CopyRecord, Error as BackupError, FileRef, FileRole, fetch_disk_image, fetch_envelope,
    fetch_file, fetch_part_list,
};
use jkbase_control::store::{CopySchedule, DataKeyState, Store};
use jkbase_objectstore::{
    BackupCopyReader, CheckedCopy, ObjectStore, SentSegment, check_backup_copy,
};
use jkbase_pace::ReadLimit;
use jkbase_s3::S3Client;
use jkbase_seal::{DataKey, ObjectId, SealError};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Most parts fetched at once: each is on disk sealed until it is opened, beside what it opened to.
const FETCHES: usize = 8;
const PAGE: usize = 1024;
/// Tries per file: a million-part restore must not start over for one dropped connection.
const TRIES: u32 = 4;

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

/// Lost is what `--allow-missing` drops objects for, so only two answers are: the provider says
/// it has no such key or version (a 404 for the bucket, or from something in between, doesn't
/// say that), or it sent the whole file, every time, and its hash or seal is wrong.
fn judge(e: BackupError) -> Failed {
    match e {
        BackupError::S3(ref s3)
            if s3.status().is_some_and(|s| s.as_u16() == 404)
                && matches!(s3.code(), Some("NoSuchKey" | "NoSuchVersion")) =>
        {
            Failed::Lost("gone from the backup bucket".into())
        }
        BackupError::Mismatch { why, .. } => Failed::Lost(format!("damaged: {why}")),
        BackupError::BadRecord(why) => Failed::Lost(format!("damaged: {why}")),
        BackupError::Seal(SealError::Io(e)) => Failed::Abort(e.into()),
        BackupError::Seal(e) => Failed::Lost(format!("damaged: {e}")),
        // Its text is the provider's, whatever it says: only what kind it is goes further.
        BackupError::S3(jkbase_s3::Error::Api { status, code, .. }) => {
            let known = code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric());
            let code = if known { code.as_str() } else { "" };
            Failed::Abort(anyhow::anyhow!("the provider answered {status} {code}"))
        }
        e => Failed::Abort(e.into()),
    }
}

/// Run `f` until it gives a verdict, or the provider (`s3`) failed [`TRIES`] times.
async fn tries<T, F>(s3: &S3Client, mut f: impl FnMut() -> F) -> Result<T, Failed>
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
            // Perhaps one bad read of a good file.
            BackupError::Seal(SealError::Io(_)) => false,
            BackupError::Mismatch { .. } | BackupError::Seal(_) => true,
            _ => false,
        };
        if !passing || n == TRIES {
            return Err(judge(e));
        }
        tokio::time::sleep(s3.first_wait() * (1 << n)).await;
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
/// `disk` says what is free where `st` is.
pub(super) async fn fetch(
    control: &Store,
    from: &Sources<'_>,
    opener: &Opener,
    picked: &Picked,
    st: &Staging,
    disk: &dyn Fn(&Path) -> Result<Free>,
) -> Result<Fetched> {
    let own = match picked.copy.schedule {
        CopySchedule::Nightly => from.nightly,
        CopySchedule::Hourly => from
            .hourly
            .context("an hourly copy, and the backup config has no [hourly] section")?,
    };
    let (main, record, key) = open_copy(control, own, opener, picked).await?;
    let copy = st.scratch.join("index.redb");
    let room = Room::new(disk, &st.root)?;
    fetch_main(own, &main, &st.scratch, &copy, room, "index").await?;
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
    // The index grows by up to its size when its rows are rewritten for another incarnation; the
    // lists need its parts by file id beside it, at most as large again.
    let index = main.data_size;
    let by_file = if key.is_some() { 0 } else { index };
    room.keeping(index.saturating_add(by_file))
        .ensure(still_needed(&parts, st, room.block)?)?;
    let room = room.keeping(index);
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
                fetch_parts(from.nightly, st, room, files, &mut lost).await?;
            }
        }
        (None, Some(record)) => by_lists(from, record, &parts, st, room, &mut lost).await?,
        (None, None) => bail!("no key opens this copy"),
    }
    drop(parts);
    room.not_low()?;
    std::fs::rename(&copy, ObjectStore::index_path(&st.root)).context("staging the index")?;
    Ok(Fetched {
        checked,
        lost,
        same_key: key.is_some(),
    })
}

/// Fetch the copy's main file, `what` it is, to `dst` by way of `scratch`: whole, and checked
/// against its hash. Readable only by us, as is all in `scratch`.
pub(crate) async fn fetch_main(
    own: &S3Client,
    main: &FileRef,
    scratch: &Path,
    dst: &Path,
    room: Room<'_>,
    what: &str,
) -> Result<()> {
    let fetch = || fetch_file(own, main, scratch, dst);
    whole(own, main, room, what, fetch).await
}

/// As [`fetch_main`], for a disk image: its zeros become holes, but there must be room for all of it.
pub(crate) async fn fetch_disk(
    own: &S3Client,
    main: &FileRef,
    scratch: &Path,
    dst: &Path,
    room: Room<'_>,
) -> Result<()> {
    let fetch = || fetch_disk_image(own, main, scratch, dst);
    whole(own, main, room, "disk image", fetch).await
}

/// `fetch` the file `main`, `what` it is, while there is room for it.
async fn whole<F>(
    s3: &S3Client,
    main: &FileRef,
    room: Room<'_>,
    what: &str,
    fetch: impl FnMut() -> F,
) -> Result<()>
where
    F: Future<Output = jkbase_backup::Result<()>>,
{
    room.ensure(room.to_fetch(main.data_size, main.sealed_size))?;
    tokio::select! {
        done = tries(s3, fetch) => done.map_err(needed(what)),
        low = room.watch() => Err(low),
    }
}

/// The copy's main file, its record (with the recovery key) and the data key that seals its
/// files (when it is the project's present one).
pub(crate) async fn open_copy(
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
            let sealed = tries(own, || {
                fetch_envelope(own, &row.record.name, &row.record.version_id)
            })
            .await
            .map_err(needed("record"))?;
            let record = open_record(identity, &sealed)
                .context("opening the copy's record (is this the recovery key?)")?;
            let main = record.main().context("a record with no main file")?.clone();
            let as_recorded = record.item == picked.item
                && record.kind == picked.kind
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
    room: Room<'_>,
    lost: &mut BTreeMap<String, String>,
) -> Result<()> {
    let (by_file, _) = parts.order_by_file(
        &st.scratch.join("by-file.redb"),
        &HashSet::new(),
        &ReadLimit::none(),
    )?;
    // Each list validates only on its own: a file named by two is for us to refuse.
    let mut seen: HashSet<ObjectId> = record.files.iter().map(|f| f.id).collect();
    let mut lists_lost = 0;
    for l in record.files.iter().filter(|f| f.role != FileRole::Main) {
        ensure!(
            l.role == FileRole::PartList,
            "a files record names a loose part"
        );
        // Its size is the record's word, and anyone can seal a record.
        room.ensure(room.to_fetch(0, l.sealed_size))?;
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
                ensure!(
                    f.role == FileRole::Part && f.facts() == p.sent.facts(),
                    "the copy's index and lists disagree on file {}",
                    f.id
                );
                files.push((p.segment, f.clone()));
            }
            fetch_parts(from.nightly, st, room, files, lost).await?;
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
        match tries(hourly, || fetch_part_list(hourly, l, scratch)).await {
            Err(Failed::Lost(_)) => {}
            r => return r,
        }
    }
    tries(from.nightly, || fetch_part_list(from.nightly, l, scratch)).await
}

/// Fetch `files` into the staged root, as many at once as the disk has room for ([`FETCHES`] at
/// most). An error drops what is in flight; whole parts stay for a rerun.
async fn fetch_parts(
    s3: &S3Client,
    st: &Staging,
    room: Room<'_>,
    files: Vec<(String, FileRef)>,
    lost: &mut BTreeMap<String, String>,
) -> Result<()> {
    // Looked for first: a part already staged needs no room, and a damaged one gives its back.
    let missing: Vec<_> = futures_util::stream::iter(files)
        .map(|(segment, f)| async move {
            let there = holds(&ObjectStore::segment_path(&st.root, &segment)?, &f).await?;
            anyhow::Ok((!there).then_some((segment, f)))
        })
        .buffer_unordered(FETCHES)
        .try_collect()
        .await?;
    let mut running = FuturesUnordered::new();
    // Counted whole though part of it is written: that only makes the next one wait.
    let mut in_flight = Need::default();
    let mut todo = missing.into_iter().flatten().peekable();
    loop {
        if let Some((_, f)) = todo.peek()
            && running.len() < FETCHES
        {
            let need = room.to_fetch(f.data_size, f.sealed_size);
            if running.is_empty() {
                room.ensure(need)?;
            }
            if running.is_empty() || room.has(in_flight.plus(need))? {
                let (segment, f) = todo.next().context("peeked")?;
                in_flight = in_flight.plus(need);
                running.push(async move {
                    let r = fetch_part(s3, st, &segment, &f).await;
                    (segment, f.id, need, r)
                });
                continue;
            }
        }
        let (segment, id, need, r) = tokio::select! {
            done = running.next() => match done {
                Some(done) => done,
                None => return Ok(()),
            },
            low = room.watch() => return Err(low),
        };
        in_flight = in_flight.minus(need);
        match r {
            Ok(()) => {}
            Err(Failed::Lost(why)) => drop(lost.insert(segment, why)),
            Err(Failed::Abort(e)) => return Err(e.context(format!("fetching part {id}"))),
        }
    }
}

/// Part `f` at its segment's place in the staged root, whole. It is opened in scratch and moved
/// from there: the pieces of one cut off must not end up in the restored store.
async fn fetch_part(s3: &S3Client, st: &Staging, segment: &str, f: &FileRef) -> Result<(), Failed> {
    let abort = |e: anyhow::Error| Failed::Abort(e);
    let dst = ObjectStore::segment_path(&st.root, segment).map_err(|e| abort(e.into()))?;
    let opened = st.scratch.join(segment);
    tries(s3, || fetch_file(s3, f, &st.scratch, &opened)).await?;
    if let Some(fan) = dst.parent() {
        std::fs::create_dir_all(fan).map_err(|e| abort(e.into()))?;
    }
    std::fs::rename(&opened, &dst).map_err(|e| abort(e.into()))
}

/// Whether `dst` is already `f`'s data. Anything else there is removed.
async fn holds(dst: &Path, f: &FileRef) -> Result<bool> {
    let there = same(dst, f).await?;
    if there == Some(false) {
        std::fs::remove_file(dst)?;
    }
    Ok(there == Some(true))
}

/// Whether the file at `dst` is `f`'s data; `None`: there is no file.
pub(crate) async fn same(dst: &Path, f: &FileRef) -> Result<Option<bool>> {
    let (dst, size, sha) = (dst.to_path_buf(), f.data_size, f.data_sha256.clone());
    tokio::task::spawn_blocking(move || {
        let mut file = match std::fs::File::open(&dst) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if file.metadata()?.len() != size {
            return Ok(Some(false));
        }
        let mut h = Sha256::new();
        std::io::copy(&mut file, &mut h)?;
        let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok(Some(got == sha))
    })
    .await?
}

/// What the parts not yet staged need. One staged at its full size counts as there: should it
/// prove damaged it is fetched again, if there is room then.
pub(super) fn still_needed(parts: &BackupCopyReader, st: &Staging, block: u64) -> Result<Need> {
    let mut sum = Estimate::default();
    let mut after: Option<String> = None;
    loop {
        let page = parts.parts(after.as_deref(), PAGE)?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        for p in &page {
            let staged = std::fs::metadata(ObjectStore::segment_path(&st.root, &p.segment)?);
            if !staged.is_ok_and(|m| m.len() == p.sent.data_size) {
                sum.add(p.sent.data_size, p.sent.sealed_size, block);
            }
        }
    }
    Ok(sum.total())
}
