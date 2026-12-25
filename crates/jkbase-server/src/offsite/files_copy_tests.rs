//! Index copies against two in-process versioned buckets (nightly and hourly), over a real
//! object-store service and control store, with made-up data. Copies are fetched back as a
//! restore would: by the catalogue's record name, opened with the recovery key alone.

use super::*;
use crate::offsite::files_send::tests::{PROJECT, Rig, TENANT, copy_parts, rig};
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::names::{OBJECTS, RECORDS};
use jkbase_backup::record::open_record;
use jkbase_backup::{CopyRecord, FileRef, FileRole, OwnerId};
use jkbase_backup::{fetch_envelope, fetch_file, fetch_part_list};
use jkbase_control::store::BackupCopy;
use jkbase_control::store::SentObject;
use jkbase_objectstore::StorageClass;
use jkbase_s3::StorageClass as S3Class;
use jkbase_seal::Identity;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

pub(in crate::offsite) struct CopyRig {
    pub(in crate::offsite) r: Rig,
    recovery: Identity,
    pub(in crate::offsite) hourly_s3: FakeS3,
    pub(in crate::offsite) hourly: Option<Sender>,
    pub(in crate::offsite) work: PathBuf,
    pub(super) list_entries: usize,
    pub(super) page: usize,
    pub(super) budget: Duration,
    pub(super) round_wall: Duration,
    pub(super) max_paused: usize,
    pub(super) confirms: usize,
}

/// The files rig, its sender sealing records to keys the test holds, and an hourly bucket
/// (configured unless `hourly` is false).
pub(in crate::offsite) async fn copy_rig(hourly: bool) -> CopyRig {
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
        page: 2,
        budget: COPY_BUDGET,
        round_wall: Duration::from_secs(60),
        max_paused: MAX_PAUSED,
        confirms: CONFIRMS,
    }
}

impl CopyRig {
    pub(super) fn ctx(&self) -> CopyCtx<'_> {
        CopyCtx {
            list_entries: self.list_entries,
            page: self.page,
            budget: self.budget,
            round_wall: self.round_wall,
            max_paused: self.max_paused,
            confirms: self.confirms,
            ..CopyCtx::new(
                &self.r.control,
                &self.r.sender,
                self.hourly.as_ref(),
                &self.work,
            )
        }
    }

    pub(in crate::offsite) fn item(&self) -> ItemId {
        let generation = self.r.inc().generation;
        self.r
            .control
            .backup_item(PROJECT, &generation, ItemKind::Files, FILES_ITEM)
            .unwrap()
    }

    /// Put `keys` and send their files, so a copy has parts to name.
    pub(in crate::offsite) async fn put_sent(&mut self, keys: &[&str]) {
        self.r.confirm_key();
        for k in keys {
            self.r
                .put(k, format!("body of {k}").as_bytes(), StorageClass::Standard)
                .await;
        }
        self.r.round().await;
    }

    /// One whole copy; how many parts it checked at the provider.
    pub(super) async fn copy(&self, schedule: CopySchedule) -> Result<u64> {
        let key = self.r.confirm_key();
        let generation = self.r.inc().generation;
        copy(
            self.ctx(),
            &self.r.store,
            &self.item(),
            &generation,
            &key,
            schedule,
        )
        .await
    }

    /// One whole copy, and its row. Not the catalogue's last: two copies of one second sort by
    /// their random names.
    pub(super) async fn new_copy(&self, schedule: CopySchedule) -> BackupCopy {
        let before = self.copies();
        self.copy(schedule).await.unwrap();
        let mut new = self.copies();
        new.retain(|c| !before.contains(c));
        assert_eq!(new.len(), 1);
        new.remove(0)
    }

    pub(super) async fn project_copy(&self) -> Outcome {
        self.turn(&mut CopyState::default()).await.unwrap()
    }

    /// One project turn, carrying `state` over.
    pub(super) async fn turn(&self, state: &mut CopyState) -> Result<Outcome> {
        let keys = MoverKeys::of(&self.r.keys);
        let owner = Owner::of(&self.r.control.get_project(PROJECT).unwrap().unwrap());
        let turn = Turn {
            owner: &owner,
            deadline: Instant::now() + self.budget,
            whole: true,
        };
        project_copy(self.ctx(), keys, &self.r.svc, turn, PROJECT, state).await
    }

    pub(super) async fn copy_round(&self, state: &mut CopyState) -> CopyRoundReport {
        let keys = MoverKeys::of(&self.r.keys);
        copy_round(self.ctx(), keys, &self.r.svc, state)
            .await
            .unwrap()
    }

    pub(in crate::offsite) fn copies(&self) -> Vec<BackupCopy> {
        self.r.control.list_backup_copies(&self.item()).unwrap()
    }

    pub(in crate::offsite) fn bucket_names(s3: &FakeS3, prefix: &str) -> Vec<String> {
        s3.state()
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// `copy`'s record, fetched from `s3` and opened with the recovery key.
    pub(super) async fn record(&self, s3: &FakeS3, copy: &BackupCopy) -> CopyRecord {
        let sealed = fetch_envelope(&s3.client(), &copy.record.name, &copy.record.version_id)
            .await
            .unwrap();
        open_record(&self.recovery, &sealed).unwrap()
    }

    /// The record's lists, each fetched from the bucket holding it (the hourly one, else the
    /// nightly one): their own ids, and every entry.
    pub(super) async fn lists(&self, rec: &CopyRecord) -> (Vec<String>, Vec<FileRef>) {
        let (mut ids, mut entries) = (Vec::new(), Vec::new());
        for f in rec.files.iter().filter(|f| f.role == FileRole::PartList) {
            ids.push(f.id.to_hex());
            entries.extend(self.list_entries_of(f).await);
        }
        (ids, entries)
    }

    pub(super) async fn list_entries_of(&self, f: &FileRef) -> Vec<FileRef> {
        let name = format!("{OBJECTS}{}", f.id.to_hex());
        let hourly = self.hourly_s3.state().objects.contains_key(&name);
        let s3 = if hourly { &self.hourly_s3 } else { &self.r.s3 };
        fetch_part_list(&s3.client(), f, &self.work).await.unwrap()
    }

    /// File ids of the parts the live engine would name now.
    pub(in crate::offsite) async fn live_part_ids(&self) -> BTreeSet<String> {
        self.r.parts().await.into_iter().map(|(_, f)| f).collect()
    }

    /// The engine's recorded list ids.
    pub(super) async fn recorded_lists(&self) -> BTreeSet<String> {
        let rows = self.r.store.part_lists().await.unwrap();
        rows.into_iter().map(|(id, _)| id).collect()
    }

    /// Record names in the nightly bucket.
    pub(super) fn records(&self) -> Vec<String> {
        Self::bucket_names(&self.r.s3, RECORDS)
    }

    pub(super) fn assert_work_dir_empty(&self) {
        let left: Vec<_> = std::fs::read_dir(&self.work)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "staging left behind: {left:?}");
    }
}

pub(super) fn ids(entries: &[FileRef]) -> BTreeSet<String> {
    entries.iter().map(|f| f.id.to_hex()).collect()
}

/// A nightly copy, fetched back by its catalogue row with the recovery key alone, is the
/// record the row describes; its lists name exactly the sent parts, each at the version the
/// provider holds; its index opens as a store root serving every key, and names exactly the
/// parts the lists do. Every part was checked by listing, a page at a time, with no HEAD.
/// Nothing is left in the work dir.
#[tokio::test]
async fn a_nightly_copy_restores_with_the_recovery_key() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d", "e"]).await;
    let (heads, lists) = {
        let mut st = c.r.s3.state();
        st.page = 2;
        (st.heads, st.lists)
    };
    assert_eq!(c.copy(CopySchedule::Nightly).await.unwrap(), 5);
    let (heads_now, lists_now) = {
        let st = c.r.s3.state();
        (st.heads, st.lists)
    };
    assert_eq!(heads_now, heads, "checked by listing, not HEAD");
    assert!(lists_now > lists + 1, "listed a page at a time");
    c.assert_work_dir_empty();

    let copies = c.copies();
    assert_eq!(copies.len(), 1);
    let row = &copies[0];
    assert_eq!(row.schedule, CopySchedule::Nightly);
    let rec = c.record(&c.r.s3, row).await;
    rec.validate().unwrap();
    assert_eq!(rec.item, c.item());
    assert_eq!(rec.kind, ItemKind::Files);
    assert_eq!(rec.owner, Some(OwnerId::of(TENANT)));
    assert_eq!(rec.index_seq, row.index_seq);
    assert_eq!(rec.taken_unix, row.taken_unix);
    assert_eq!(rec.schedule, jkbase_backup::CopySchedule::Nightly);

    // Five parts, two to a list: three lists, all recorded in the engine.
    let (list_ids, entries) = c.lists(&rec).await;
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
pub(in crate::offsite) fn backdated(
    c: &CopyRig,
    item: &ItemId,
    name: &str,
    age: u64,
    schedule: CopySchedule,
) {
    let sent = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    c.r.control
        .record_files_copy(item, sent, now_unix() - age, 1, schedule, None)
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

/// A nightly copy the keeper found bad is none: a new one is due at once, and holds that off.
#[tokio::test]
async fn a_nightly_copy_found_bad_makes_a_new_one_due() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    let item = c.item();
    let due_now = async |c: &CopyRig| due(c.ctx(), &c.r.store, &item).await.unwrap();
    backdated(&c, &item, "r/n", 3600, CopySchedule::Nightly);
    let say = |good, at| {
        let all = c.r.control.record_copy_verdict("r/n", "v", good, at);
        all.unwrap()
    };
    say(true, now_unix() - 100);
    assert_eq!(due_now(&c).await, None);
    say(false, now_unix());
    assert_eq!(due_now(&c).await, Some(CopySchedule::Nightly));
    backdated(&c, &item, "r/n2", 0, CopySchedule::Nightly);
    assert_eq!(due_now(&c).await, None);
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

/// An hourly copy puts its record, index and its own list in the hourly bucket and nothing in
/// the nightly one. It names the nightly lists as they are, in the nightly bucket, and lists
/// only the parts sent since, checking only those; the engine records none of its lists.
/// Restored with the recovery key alone, its lists name every live part, each in the nightly
/// bucket. What it holds is copied: the next hourly waits for a change.
#[tokio::test]
async fn an_hourly_copy_names_the_nightly_lists_and_its_own() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let nightly_lists = c.recorded_lists().await;
    assert_eq!(nightly_lists.len(), 2);
    let before = c.live_part_ids().await;
    c.put_sent(&["d", "e"]).await;
    let new: BTreeSet<String> = c
        .live_part_ids()
        .await
        .difference(&before)
        .cloned()
        .collect();
    assert_eq!(new.len(), 2);
    let nightly_before = CopyRig::bucket_names(&c.r.s3, "");
    let item = c.item();
    assert_eq!(
        c.copy(CopySchedule::Hourly).await.unwrap(),
        2,
        "only the new parts"
    );
    c.assert_work_dir_empty();
    assert_eq!(
        CopyRig::bucket_names(&c.r.s3, ""),
        nightly_before,
        "nightly untouched"
    );

    let row =
        c.r.control
            .latest_backup_copy(&item, Some(CopySchedule::Hourly), now_unix())
            .unwrap()
            .unwrap();
    assert!(CopyRig::bucket_names(&c.hourly_s3, RECORDS).contains(&row.record.name));
    let rec = c.record(&c.hourly_s3, &row).await;
    assert_eq!(rec.schedule, jkbase_backup::CopySchedule::Hourly);
    assert_eq!(rec.index_seq, row.index_seq);
    let (list_ids, entries) = c.lists(&rec).await;
    let (kept, own): (Vec<_>, Vec<_>) = list_ids.iter().partition(|id| nightly_lists.contains(*id));
    assert_eq!(kept.len(), 2, "the nightly lists, named as they are");
    assert_eq!(own.len(), 1, "two new parts, one list of its own");
    let own_file = rec.files.iter().find(|f| f.id.to_hex() == *own[0]).unwrap();
    assert!(
        c.hourly_s3
            .state()
            .objects
            .contains_key(&format!("{OBJECTS}{}", own[0])),
        "its own list in the hourly bucket"
    );
    assert_eq!(
        ids(&c.list_entries_of(own_file).await),
        new,
        "every part sent since"
    );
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
    let (seq, copied) = c.r.store.backup_copy_seq().await.unwrap();
    assert_eq!(copied, Some(seq));
}

/// A kept list missing at the provider fails the listing check: no record, no catalogue
/// row; it is forgotten, and the next copy lists its parts again and succeeds.
#[tokio::test]
async fn a_missing_list_writes_no_record_and_is_listed_again() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let lists = c.recorded_lists().await;
    assert_eq!(lists.len(), 2);
    let records = c.records();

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
    let row = c.new_copy(CopySchedule::Nightly).await;
    let rec = c.record(&c.r.s3, &row).await;
    let (_, entries) = c.lists(&rec).await;
    assert_eq!(ids(&entries), c.live_part_ids().await);
}

/// A part the provider lost fails the copy that finds it, with no record and no row; the
/// engine unnames it, the next send pass sends it again under a new name, and the copy after
/// names the new file, not the lost one. Nightly and hourly alike: an hourly copy finds a
/// lost part among the new ones it checks.
#[tokio::test]
async fn a_lost_part_is_sent_again_and_the_next_copy_names_it() {
    for schedule in [CopySchedule::Nightly, CopySchedule::Hourly] {
        let mut c = copy_rig(true).await;
        c.put_sent(&["a", "b"]).await;
        c.copy(CopySchedule::Nightly).await.unwrap();
        let old = c.r.parts().await;
        c.put_sent(&["c", "d"]).await;
        // A part sent since the nightly copy: one an hourly copy checks too.
        let (seg, file) =
            c.r.parts()
                .await
                .into_iter()
                .find(|p| !old.contains(p))
                .unwrap();
        let before = c.copies().len();
        c.r.s3.state().objects.remove(&format!("{OBJECTS}{file}"));
        let records = (c.records(), CopyRig::bucket_names(&c.hourly_s3, RECORDS));
        let err = c.copy(schedule).await.unwrap_err();
        assert!(
            err.downcast_ref::<super::super::copy_job::LostParts>()
                .is_some(),
            "{err:#}"
        );
        c.assert_work_dir_empty();
        assert_eq!(c.copies().len(), before, "no catalogue row");
        assert_eq!(
            (c.records(), CopyRig::bucket_names(&c.hourly_s3, RECORDS)),
            records,
            "no record"
        );
        assert!(!c.live_part_ids().await.contains(&file), "unnamed");
        let (seq, copied) = c.r.store.backup_copy_seq().await.unwrap();
        assert_ne!(copied, Some(seq));

        let names = c.r.names().len();
        c.r.round().await;
        assert_eq!(c.r.names().len(), names + 1, "sent again, under a new name");
        let resent =
            c.r.parts()
                .await
                .into_iter()
                .find(|(s, _)| *s == seg)
                .unwrap()
                .1;
        assert_ne!(resent, file);
        let (bytes, files) = c.r.store.backup_named().await.unwrap();
        let u = c.r.usage();
        assert_eq!(
            (u.named.bytes, u.named.files),
            (bytes, files),
            "ledger named"
        );
        let row = c.new_copy(schedule).await;
        let rec = c
            .record(
                if schedule == CopySchedule::Nightly {
                    &c.r.s3
                } else {
                    &c.hourly_s3
                },
                &row,
            )
            .await;
        let (_, entries) = c.lists(&rec).await;
        let named = ids(&entries);
        assert!(
            named.contains(&resent) && !named.contains(&file),
            "{schedule:?}"
        );
        assert!(c.live_part_ids().await.is_subset(&named));
    }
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
    let (list_ids, entries) = c.lists(&rec).await;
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
    let row = c.new_copy(CopySchedule::Nightly).await;
    let now = c.recorded_lists().await;
    assert!(now.is_disjoint(&first), "one live of four: let go of");
    assert!(second.is_subset(&now), "two live of four: kept");
    assert_eq!(now.len(), 2, "the kept one and one new");
    let rec = c.record(&c.r.s3, &row).await;
    let (list_ids, entries) = c.lists(&rec).await;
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
