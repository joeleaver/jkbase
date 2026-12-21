//! Index copies against two in-process versioned buckets (nightly and hourly), over a real
//! object-store service and control store, with made-up data. Copies are fetched back as a
//! restore would: by the catalogue's record name, opened with the recovery key alone.

use super::*;
use crate::offsite::files_send::tests::{PROJECT, Rig, copy_parts, rig};
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::names::{OBJECTS, RECORDS};
use jkbase_backup::record::open_record;
use jkbase_backup::{fetch_envelope, fetch_file, fetch_part_list};
use jkbase_control::store::BackupCopy;
use jkbase_objectstore::StorageClass;
use jkbase_s3::StorageClass as S3Class;
use jkbase_seal::Identity;
use std::collections::BTreeSet;
use std::path::PathBuf;

struct CopyRig {
    r: Rig,
    recovery: Identity,
    hourly_s3: FakeS3,
    hourly: Option<Sender>,
    work: PathBuf,
    list_entries: usize,
}

/// The files rig, its sender sealing records to keys the test holds, and an hourly bucket
/// (configured unless `hourly` is false).
async fn copy_rig(hourly: bool) -> CopyRig {
    let mut r = rig().await;
    let (keeper, recovery) = (Identity::generate(), Identity::generate());
    let work = r.data_dir().with_file_name("work");
    let recipients = vec![keeper.to_public(), recovery.to_public()];
    r.sender = Sender::new(
        r.s3.client(),
        recipients.clone(),
        S3Class::Standard,
        work.clone(),
    )
    .unwrap();
    let hourly_s3 = FakeS3::start("jkb-hourly").await;
    let hourly = hourly.then(|| {
        Sender::new(
            hourly_s3.client(),
            recipients,
            S3Class::Standard,
            work.clone(),
        )
        .unwrap()
    });
    CopyRig {
        r,
        recovery,
        hourly_s3,
        hourly,
        work,
        list_entries: 2,
    }
}

impl CopyRig {
    fn ctx(&self) -> CopyCtx<'_> {
        CopyCtx {
            list_entries: self.list_entries,
            ..CopyCtx::new(
                &self.r.control,
                &self.r.sender,
                self.hourly.as_ref(),
                &self.work,
            )
        }
    }

    fn item(&self) -> ItemId {
        let generation = self.r.inc().generation;
        self.r
            .control
            .backup_item(PROJECT, &generation, ItemKind::Files, FILES_ITEM)
            .unwrap()
    }

    /// Put `keys` and send their files, so a copy has parts to name.
    async fn put_sent(&mut self, keys: &[&str]) {
        self.r.confirm_key();
        for k in keys {
            self.r
                .put(k, format!("body of {k}").as_bytes(), StorageClass::Standard)
                .await;
        }
        self.r.round().await;
    }

    async fn copy(&self, schedule: CopySchedule) -> Result<()> {
        let key = self.r.confirm_key();
        copy(self.ctx(), &self.r.store, &self.item(), &key, schedule).await
    }

    async fn project_copy(&self) -> Outcome {
        let keys = MoverKeys::of(&self.r.keys);
        project_copy(self.ctx(), keys, &self.r.svc, PROJECT)
            .await
            .unwrap()
    }

    fn copies(&self) -> Vec<BackupCopy> {
        self.r.control.list_backup_copies(&self.item()).unwrap()
    }

    fn bucket_names(s3: &FakeS3, prefix: &str) -> Vec<String> {
        s3.state()
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// `copy`'s record, fetched from `s3` and opened with the recovery key.
    async fn record(&self, s3: &FakeS3, copy: &BackupCopy) -> CopyRecord {
        let sealed = fetch_envelope(&s3.client(), &copy.record.name, &copy.record.version_id)
            .await
            .unwrap();
        open_record(&self.recovery, &sealed).unwrap()
    }

    /// The record's lists, fetched from `s3`: their own ids, and every entry.
    async fn lists(&self, s3: &FakeS3, rec: &CopyRecord) -> (Vec<String>, Vec<FileRef>) {
        let (mut ids, mut entries) = (Vec::new(), Vec::new());
        for f in rec.files.iter().filter(|f| f.role == FileRole::PartList) {
            ids.push(f.id.to_hex());
            entries.extend(fetch_part_list(&s3.client(), f, &self.work).await.unwrap());
        }
        (ids, entries)
    }

    /// File ids of the parts the live engine would name now.
    async fn live_part_ids(&self) -> BTreeSet<String> {
        self.r.parts().await.into_iter().map(|(_, f)| f).collect()
    }

    /// The engine's recorded list ids.
    async fn recorded_lists(&self) -> BTreeSet<String> {
        let rows = self.r.store.part_lists().await.unwrap();
        rows.into_iter().map(|(id, _)| id).collect()
    }

    /// Record names in the nightly bucket.
    fn records(&self) -> Vec<String> {
        Self::bucket_names(&self.r.s3, RECORDS)
    }

    fn assert_work_dir_empty(&self) {
        let left: Vec<_> = std::fs::read_dir(&self.work)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "staging left behind: {left:?}");
    }
}

fn ids(entries: &[FileRef]) -> BTreeSet<String> {
    entries.iter().map(|f| f.id.to_hex()).collect()
}

/// A nightly copy, fetched back by its catalogue row with the recovery key alone, is the
/// record the row describes; its lists name exactly the sent parts, each at the version the
/// provider holds; its index opens as a store root serving every key, and names exactly the
/// parts the lists do. Nothing is left in the work dir.
#[tokio::test]
async fn a_nightly_copy_restores_with_the_recovery_key() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d", "e"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    c.assert_work_dir_empty();

    let copies = c.copies();
    assert_eq!(copies.len(), 1);
    let row = &copies[0];
    assert_eq!(row.schedule, CopySchedule::Nightly);
    let rec = c.record(&c.r.s3, row).await;
    rec.validate().unwrap();
    assert_eq!(rec.item, c.item());
    assert_eq!(rec.kind, ItemKind::Files);
    assert_eq!(rec.index_seq, row.index_seq);
    assert_eq!(rec.taken_unix, row.taken_unix);
    assert_eq!(rec.schedule, jkbase_backup::CopySchedule::Nightly);

    // Five parts, two to a list: three lists, all recorded in the engine.
    let (list_ids, entries) = c.lists(&c.r.s3, &rec).await;
    assert_eq!(list_ids.len(), 3);
    assert_eq!(rec.files.len(), 4, "the index and three lists");
    assert_eq!(
        list_ids.iter().cloned().collect::<BTreeSet<_>>(),
        c.recorded_lists().await
    );
    assert_eq!(ids(&entries), c.live_part_ids().await);
    assert_eq!(entries.len(), 5);
    for f in &entries {
        assert_eq!(f.role, FileRole::Part);
        let mut st = c.r.s3.state();
        let v = st.only_version(&format!("{OBJECTS}{}", f.id.to_hex()));
        assert_eq!(v.id, f.version_id);
        assert_eq!(v.data.as_ref().unwrap().len() as u64, f.sealed_size);
    }

    // The index, restored into a root of its own.
    let main = rec.main().unwrap();
    let root = c.r.data_dir().with_file_name("restored");
    std::fs::create_dir(&root).unwrap();
    fetch_file(&c.r.s3.client(), main, &c.work, &root.join(".index.redb"))
        .await
        .unwrap();
    let restored: BTreeSet<String> = copy_parts(&root.join(".index.redb"))
        .into_iter()
        .map(|p| p.sent.file_id)
        .collect();
    assert_eq!(
        restored,
        ids(&entries),
        "the index names exactly the listed parts"
    );
    let store = ObjectStore::open(&root).unwrap();
    let page = store.list_objects("bkt", "", None, 100).await.unwrap();
    let keys: Vec<_> = page.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["a", "b", "c", "d", "e"]);
    // The engine knows the copy is off-host.
    let (seq, copied) = c.r.store.backup_copy_seq().await.unwrap();
    assert_eq!(copied, Some(seq));
}

/// A catalogue row for `item`, taken `age` seconds ago, as a copy sent then would leave.
fn backdated(c: &CopyRig, item: &ItemId, name: &str, age: u64, schedule: CopySchedule) {
    let sent = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    c.r.control
        .record_files_copy(item, sent, now_unix() - age, 1, schedule)
        .unwrap();
}

/// Mark everything the engine holds now as copied.
async fn mark_copied(c: &CopyRig) {
    let (seq, _) = c.r.store.backup_copy_seq().await.unwrap();
    c.r.store.record_backup_copied(seq).await.unwrap();
}

/// Never copied: nightly. Then hourly only once something changed since the last copy of
/// either kind and that copy is about an hour old; nightly again a day after the last
/// nightly, changed or not.
#[tokio::test]
async fn an_hourly_copy_is_due_only_after_a_change() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    let item = c.item();
    let due_now = async |c: &CopyRig| due(c.ctx(), &c.r.store, &item).await.unwrap();
    assert_eq!(
        due_now(&c).await,
        Some(CopySchedule::Nightly),
        "never copied"
    );
    backdated(&c, &item, "r/n", 2 * 3600, CopySchedule::Nightly);
    assert_eq!(
        due_now(&c).await,
        Some(CopySchedule::Hourly),
        "never marked copied"
    );
    mark_copied(&c).await;
    assert_eq!(due_now(&c).await, None, "unchanged since the last copy");
    c.r.put("b", b"new", StorageClass::Standard).await;
    assert_eq!(due_now(&c).await, Some(CopySchedule::Hourly), "a write");
    backdated(&c, &item, "r/h", 10 * 60, CopySchedule::Hourly);
    assert_eq!(due_now(&c).await, None, "the last copy is ten minutes old");

    backdated(&c, &item, "r/n-old", 30 * 3600, CopySchedule::Nightly);
    assert_eq!(
        due_now(&c).await,
        None,
        "an older nightly row is not the latest"
    );
    let d = copy_rig(true).await;
    d.r.put("a", b"x", StorageClass::Standard).await;
    let item = d.item();
    backdated(&d, &item, "r/n", 24 * 3600, CopySchedule::Nightly);
    mark_copied(&d).await;
    let due_d = due(d.ctx(), &d.r.store, &item).await.unwrap();
    assert_eq!(due_d, Some(CopySchedule::Nightly), "a day old, unchanged");
}

/// Without `[hourly]` there is never an hourly copy: not due however much changed, refused
/// if asked for, and a project turn after a fresh nightly copy and a write is skipped.
#[tokio::test]
async fn no_hourly_copies_without_an_hourly_section() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    assert_eq!(
        c.project_copy().await,
        Outcome::Copied(CopySchedule::Nightly)
    );
    let item = c.item();
    let before = c.copies();
    c.put_sent(&["b"]).await;
    // Even with the last copy hours old.
    backdated(&c, &item, "r/h", 3 * 3600, CopySchedule::Hourly);
    assert_eq!(due(c.ctx(), &c.r.store, &item).await.unwrap(), None);
    assert_eq!(c.project_copy().await, Outcome::Skipped);
    assert!(c.copy(CopySchedule::Hourly).await.is_err());
    assert_eq!(c.copies().len(), before.len() + 1, "only the backdated row");
    assert!(CopyRig::bucket_names(&c.hourly_s3, "").is_empty());
}

/// An hourly copy puts its record, index and fresh lists in the hourly bucket and nothing in
/// the nightly one; its lists name the parts in the nightly bucket; the engine records none
/// of its lists. A project turn right after is skipped: nothing changed.
#[tokio::test]
async fn an_hourly_copy_lands_in_the_hourly_bucket() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let nightly_lists = c.recorded_lists().await;
    c.put_sent(&["d"]).await;
    let nightly_before = CopyRig::bucket_names(&c.r.s3, "");
    let item = c.item();
    c.copy(CopySchedule::Hourly).await.unwrap();
    c.assert_work_dir_empty();
    assert_eq!(
        CopyRig::bucket_names(&c.r.s3, ""),
        nightly_before,
        "nightly untouched"
    );

    let row =
        c.r.control
            .latest_backup_copy(&item, Some(CopySchedule::Hourly))
            .unwrap()
            .unwrap();
    assert!(CopyRig::bucket_names(&c.hourly_s3, RECORDS).contains(&row.record.name));
    let rec = c.record(&c.hourly_s3, &row).await;
    assert_eq!(rec.schedule, jkbase_backup::CopySchedule::Hourly);
    assert_eq!(rec.index_seq, row.index_seq);
    let (list_ids, entries) = c.lists(&c.hourly_s3, &rec).await;
    assert_eq!(list_ids.len(), 2, "four parts, two to a list");
    assert!(list_ids.iter().all(|id| !nightly_lists.contains(id)));
    assert_eq!(
        c.recorded_lists().await,
        nightly_lists,
        "hourly lists aren't recorded"
    );
    assert_eq!(ids(&entries), c.live_part_ids().await);
    for f in &entries {
        let name = format!("{OBJECTS}{}", f.id.to_hex());
        assert!(
            c.r.s3.state().objects.contains_key(&name),
            "part in the nightly bucket"
        );
        assert!(!c.hourly_s3.state().objects.contains_key(&name));
    }
    let main = rec.main().unwrap();
    assert!(
        c.hourly_s3
            .state()
            .objects
            .contains_key(&format!("{OBJECTS}{}", main.id.to_hex()))
    );
    // What it holds is copied: the next hourly waits for a change.
    let (seq, copied) = c.r.store.backup_copy_seq().await.unwrap();
    assert_eq!(copied, Some(seq));
}

/// A part or a kept list missing at the provider fails the listing check: no record, no
/// catalogue row. A missing nightly list is forgotten, and the next copy lists its parts
/// again and succeeds.
#[tokio::test]
async fn a_failed_listing_check_writes_no_record() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let lists = c.recorded_lists().await;
    assert_eq!(lists.len(), 2);
    let records = c.records();

    // A kept list gone at the provider (as if let go of).
    let gone = lists.iter().next().unwrap().clone();
    c.r.s3.state().objects.remove(&format!("{OBJECTS}{gone}"));
    assert!(c.copy(CopySchedule::Nightly).await.is_err());
    c.assert_work_dir_empty();
    assert_eq!(c.copies().len(), 1, "no catalogue row");
    assert_eq!(c.records(), records, "no record");
    assert!(
        !c.recorded_lists().await.contains(&gone),
        "the missing list is forgotten"
    );
    c.copy(CopySchedule::Nightly).await.unwrap();
    let rec = c.record(&c.r.s3, c.copies().last().unwrap()).await;
    let (_, entries) = c.lists(&c.r.s3, &rec).await;
    assert_eq!(ids(&entries), c.live_part_ids().await);

    // A part gone at the provider.
    let records = c.records();
    let part = c.live_part_ids().await.into_iter().next().unwrap();
    c.r.s3.state().objects.remove(&format!("{OBJECTS}{part}"));
    let err = c.copy(CopySchedule::Hourly).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("not at the provider"),
        "{err:#}"
    );
    assert_eq!(c.copies().len(), 2);
    assert_eq!(c.records(), records);
    assert!(CopyRig::bucket_names(&c.hourly_s3, RECORDS).is_empty());
    assert!(c.copy(CopySchedule::Nightly).await.is_err());
    assert_eq!(c.copies().len(), 2);
    c.assert_work_dir_empty();
}

/// A crash after the lists, before the record (the record's upload refused): no record, no
/// row, nothing named; the lists sent are recorded, and the next copy names them as they are
/// with nothing listed again.
#[tokio::test]
async fn a_crash_after_the_lists_names_nothing() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    {
        // The lists (two) and the index go; the record doesn't.
        let mut st = c.r.s3.state();
        st.puts_allowed = st.puts + 3;
        st.refuse_puts_after = true;
    }
    assert!(c.copy(CopySchedule::Nightly).await.is_err());
    c.assert_work_dir_empty();
    assert!(c.copies().is_empty());
    assert!(c.records().is_empty());
    let lists = c.recorded_lists().await;
    assert_eq!(lists.len(), 2, "sent lists stay recorded");
    let (seq, copied) = c.r.store.backup_copy_seq().await.unwrap();
    assert_ne!(copied, Some(seq), "nothing copied");

    c.r.s3.state().refuse_puts_after = false;
    let puts = c.r.s3.state().puts;
    c.copy(CopySchedule::Nightly).await.unwrap();
    assert_eq!(
        c.r.s3.state().puts,
        puts + 2,
        "the index and the record, no list"
    );
    let rec = c.record(&c.r.s3, &c.copies()[0]).await;
    let (list_ids, entries) = c.lists(&c.r.s3, &rec).await;
    assert_eq!(list_ids.into_iter().collect::<BTreeSet<_>>(), lists);
    assert_eq!(ids(&entries), c.live_part_ids().await);
}

/// A list under half live is let go of and its live parts listed again with the new ones;
/// one exactly half live is named again as it is.
#[tokio::test]
async fn a_list_under_half_live_is_compacted() {
    let mut c = copy_rig(true).await;
    c.list_entries = 4;
    c.put_sent(&["a", "b", "c", "d"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let first = c.recorded_lists().await;
    c.put_sent(&["e", "f", "g", "h"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let both = c.recorded_lists().await;
    assert_eq!(both.len(), 2);
    assert!(first.is_subset(&both), "a full list is kept");
    let second: BTreeSet<_> = both.difference(&first).cloned().collect();

    for k in ["a", "b", "c", "g", "h"] {
        c.r.store.delete_object("bkt", k).await.unwrap();
    }
    c.put_sent(&["i"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let now = c.recorded_lists().await;
    assert!(now.is_disjoint(&first), "one live of four: let go of");
    assert!(second.is_subset(&now), "two live of four: kept");
    assert_eq!(now.len(), 2, "the kept one and one new");
    let rec = c.record(&c.r.s3, c.copies().last().unwrap()).await;
    let (list_ids, entries) = c.lists(&c.r.s3, &rec).await;
    assert_eq!(list_ids.into_iter().collect::<BTreeSet<_>>(), now);
    // The kept list still holds its dead entries; every live part is listed once.
    let live = c.live_part_ids().await;
    assert_eq!(live.len(), 4, "d, e, f and i");
    assert!(live.is_subset(&ids(&entries)));
    assert_eq!(entries.len(), 4 + 2, "the kept list's four, and d and i");
}

/// A project whose data key isn't confirmed off-host gets no copy: nothing sent, no row, no
/// item copies; a missing key is minted pending for the round's control store to confirm.
#[tokio::test]
async fn a_pending_data_key_gets_no_copy() {
    let c = copy_rig(true).await;
    c.r.put("a", b"x", StorageClass::Standard).await;
    assert_eq!(c.project_copy().await, Outcome::KeyPending);
    assert_eq!(c.r.control.pending_project_data_keys().unwrap().len(), 1);
    assert_eq!(c.project_copy().await, Outcome::KeyPending, "still pending");
    assert!(CopyRig::bucket_names(&c.r.s3, "").is_empty());
    assert!(CopyRig::bucket_names(&c.hourly_s3, "").is_empty());
    assert!(
        c.r.control.list_backup_items(PROJECT).unwrap().is_empty(),
        "no item"
    );
    c.assert_work_dir_empty();
}
