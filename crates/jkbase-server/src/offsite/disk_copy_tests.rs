//! One copy, against a stand-in for the devices and an in-process bucket: the order of its steps,
//! and that nothing is left however it ends.

use super::*;
use crate::offsite::disk_limits::{FsRoom, room_at};
use crate::offsite::disk_read::Ended;
use crate::offsite::disk_stand_in::{MB, Rig, limits, rig};
use anyhow::anyhow;
use jkbase_control::store::DataKeyState;
use jkbase_pace::ReadLimit;
use std::os::unix::fs::FileExt;
use tokio::sync::Notify;

async fn copy(r: &Rig, p: &(Project, ItemId), limits: &DiskLimits) -> Result<Outcome> {
    copy_with(r, p, limits, &mut Stamps::new()).await
}

async fn copy_with(
    r: &Rig,
    (p, item): &(Project, ItemId),
    limits: &DiskLimits,
    stamps: &mut Stamps,
) -> Result<Outcome> {
    let shared = Shared {
        limits: limits.clone(),
        stamps: RefCell::new(std::mem::take(stamps)),
        ..Shared::default()
    };
    let (devices, turn) = (r.devices(), Turn::default());
    let done = r.worker.copy_disk(&devices, &shared, p, *item, &turn).await;
    *stamps = shared.stamps.into_inner();
    done
}

/// The whole of it: the key's control store first, the snapshot ended before a byte is sent, then
/// the file, its record and its row, which is billed on what the disk takes up.
#[tokio::test]
async fn a_copy_goes_step_by_step() {
    let r = rig().await;
    let p = r.project("p", "t");
    let image = std::fs::read(r.devices.image("p")).unwrap();
    let before = now_unix();
    assert_eq!(copy(&r, &p, &limits()).await.unwrap(), Outcome::Copied);
    assert_eq!(
        r.log(),
        ["freeze p 0", "exact? p 0", "well? p 0", "end p 0"]
    );
    r.assert_nothing_left();

    // The provider mints its ids in order.
    let mut puts = Vec::new();
    for (key, versions) in &r.s3.state().objects {
        puts.push((versions[0].id.parse::<u64>().unwrap(), key[..2].to_string()));
    }
    puts.sort();
    let puts: Vec<&str> = puts.iter().map(|(_, k)| k.as_str()).collect();
    assert_eq!(puts, ["co", "o/", "r/"], "control store, file, record");

    let records = r.records();
    let [record] = records.as_slice() else {
        panic!("one record")
    };
    assert_eq!((record.item, record.kind), (p.1, ItemKind::Disk));
    assert_eq!(record.files[0].role, FileRole::Main);
    assert_eq!(record.files[0].encoding, Encoding::Zstd);
    assert!((before..=now_unix()).contains(&record.taken_unix));
    assert!(r.restored(record).await == image);
    let copies = r.copies(&p.1);
    let md = std::fs::metadata(r.devices.image("p")).unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].billed_bytes, Some(md.blocks() * 512));
    assert_eq!(copies[0].taken_unix, record.taken_unix);
    let main = copies[0].main.as_ref().unwrap();
    assert_eq!(main.file_id, record.files[0].id.to_hex());
}

/// Without its key off-host nothing is frozen, and nothing sealed with it is sent.
#[tokio::test]
async fn a_key_that_cannot_be_confirmed_stops_it_before_the_disk() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.s3.state().refuse_puts = true;
    copy(&r, &p, &limits()).await.unwrap_err();
    assert!(r.log().is_empty());
    let generation = p.0.generation.as_deref().unwrap();
    let state = (r.store)
        .project_data_key("p", generation, &r.worker.setup.keys.host_key)
        .unwrap();
    assert!(matches!(state, DataKeyState::Pending { .. }));
    r.s3.state().refuse_puts = false;
    assert_eq!(copy(&r, &p, &limits()).await.unwrap(), Outcome::Copied);
}

/// Each step that fails: no copy, and nothing left.
#[tokio::test]
async fn a_failure_leaves_nothing_behind() {
    type Break = fn(&Rig);
    let cases: [(&str, Break, &[&str]); 6] = [
        (
            "frozen",
            |r| {
                let why = NotFrozen::Failed(anyhow!("no"));
                r.devices.said().refuse.push_back(why);
            },
            &["freeze p 0"],
        ),
        (
            "of another length",
            |r| r.devices.said().short_by = 512,
            &["freeze p 0", "end p 0"],
        ),
        (
            "not exact",
            |r| r.devices.said().not_exact = true,
            &["freeze p 0", "exact? p 0", "end p 0"],
        ),
        (
            "its guest hangs",
            |r| r.devices.said().hangs = true,
            &["freeze p 0", "exact? p 0", "well? p 0", "end p 0"],
        ),
        (
            "sealed",
            |r| {
                let work = r.worker.setup.work_dir.clone();
                let hook = move |_: &str| std::fs::remove_dir(&work).unwrap();
                *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
            },
            &["freeze p 0", "end p 0"],
        ),
        (
            "sent",
            |r| {
                let mut s3 = r.s3.state();
                (s3.puts_allowed, s3.refuse_puts_after) = (1, true);
            },
            &["freeze p 0", "exact? p 0", "well? p 0", "end p 0"],
        ),
    ];
    for (what, broken, steps) in cases {
        let r = rig().await;
        let p = r.project("p", "t");
        broken(&r);
        assert!(copy(&r, &p, &limits()).await.is_err(), "{what}");
        assert_eq!(r.log(), steps, "{what}");
        let _ = std::fs::create_dir(&r.worker.setup.work_dir);
        r.assert_no_copy(&p.1);
        assert_eq!(r.held("o/"), 0, "{what}");
    }
}

/// Dropped while it reads or while it sends, as when the server stops.
#[tokio::test]
async fn a_dropped_copy_leaves_nothing_behind() {
    let r = rig().await;
    let p = r.project("p", "t");
    let reading = Arc::new(Notify::new());
    let told = reading.clone();
    *r.devices.on_chunk.lock().unwrap() = Some(Arc::new(move |_| told.notify_one()));
    // It would go on for as long as its own app is written out.
    r.devices.said().memory = Some(Whose::Own);
    let limits = limits();
    tokio::select! {
        _ = copy(&r, &p, &limits) => panic!("it can't end"),
        () = reading.notified() => {}
    }
    assert_eq!(r.log(), ["freeze p 0", "dropped p 0"]);
    // The thread sees it at its next look.
    let work = &r.worker.setup.work_dir;
    for _ in 0..200 {
        if std::fs::read_dir(work).unwrap().count() == 0 {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    r.assert_no_copy(&p.1);

    r.devices.said().memory = None;
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release));
    tokio::select! {
        _ = copy(&r, &p, &limits) => panic!("it can't end"),
        () = arrived.notified() => {}
    }
    assert_eq!(
        r.log(),
        ["freeze p 0", "exact? p 0", "well? p 0", "end p 0"]
    );
    r.assert_no_copy(&p.1);
}

/// Turned off while the disk is read: the reading ends soon, nothing is sent, and the retire note
/// goes only after. Then while it is sent: no record.
#[tokio::test]
async fn turned_off_meanwhile_it_ends_without_a_copy() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.devices.said().memory = Some(Whose::Own); // it reads until told not to
    let (store, project) = (r.store.clone(), p.0.clone());
    let hook = move |_: &str| Rig::turn_off(&store, &project);
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let (limits, both) = (limits(), async {
        while r.devices.said().in_place == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        r.worker.send_retire_notes().await.unwrap()
    });
    let ended = async { tokio::join!(copy(&r, &p, &limits), both) };
    let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
    let (copied, notes) = ended.expect("nobody told the reading to stop");
    assert_eq!(copied.unwrap(), Outcome::Skipped(Skip::Off));
    assert_eq!(notes, 0, "a note went before the copy it is for had ended");
    assert_eq!(r.log(), ["freeze p 0", "end p 0"]);
    r.assert_no_copy(&p.1);
    assert_eq!(r.worker.send_retire_notes().await.unwrap(), 1);

    *r.devices.on_freeze.lock().unwrap() = None;
    r.devices.said().memory = None;
    // Once it asks in time, and the upload the provider never answers is given up; once it doesn't.
    for (ask_every, held) in [(20, 0), (3_600_000, 1)] {
        let limits = DiskLimits {
            ask_every: Duration::from_millis(ask_every),
            ..limits.clone()
        };
        let p = (p.0.clone(), r.turn_on(&p.0));
        let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
        let off = async {
            arrived.notified().await;
            Rig::turn_off(&r.store, &p.0);
            if held > 0 {
                release.notify_one();
            }
        };
        let ended = async { tokio::join!(copy(&r, &p, &limits), off) };
        let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
        let (copied, ()) = ended.expect("it is sent to the end");
        assert_eq!(copied.unwrap(), Outcome::Skipped(Skip::Off));
        assert_eq!(r.held("o/"), held);
        r.assert_no_copy(&p.1);
    }
}

/// Turned off after the reading last asked: asked again before the file is sent.
#[tokio::test]
async fn turned_off_as_the_reading_ends_nothing_is_sent() {
    let r = rig().await;
    let p = r.project("p", "t");
    let (store, project) = (r.store.clone(), p.0.clone());
    let hook = move |_: &str| Rig::turn_off(&store, &project);
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let limits = DiskLimits {
        ask_every: Duration::from_secs(3600),
        ..limits()
    };
    let copied = copy(&r, &p, &limits).await.unwrap();
    assert_eq!(copied, Outcome::Skipped(Skip::Off));
    assert_eq!(
        r.log(),
        ["freeze p 0", "exact? p 0", "well? p 0", "end p 0"]
    );
    assert_eq!(r.held("o/"), 0);
    r.assert_no_copy(&p.1);
}

/// What is asked for under an item that isn't the live one gets nothing.
#[tokio::test]
async fn what_is_off_gone_or_used_up_is_skipped() {
    let r = rig().await;
    let p = r.project("p", "t");
    let limits = limits();
    let skipped = |why| Outcome::Skipped(why);
    Rig::turn_off(&r.store, &p.0);
    let again = (p.0.clone(), r.turn_on(&p.0));
    assert_eq!(copy(&r, &p, &limits).await.unwrap(), skipped(Skip::Off));
    r.devices.said().refuse.push_back(NotFrozen::NoDisk);
    r.devices.said().refuse.push_back(NotFrozen::Stopping);
    let p = again;
    assert_eq!(copy(&r, &p, &limits).await.unwrap(), skipped(Skip::NoDisk));
    assert_eq!(
        copy(&r, &p, &limits).await.unwrap(),
        skipped(Skip::Stopping)
    );
    r.devices.said().occupied = true;
    assert_eq!(
        copy(&r, &p, &limits).await.unwrap(),
        skipped(Skip::Occupied)
    );
    r.assert_no_copy(&p.1);
    r.devices.said().occupied = false;
    for _ in 0..DISK_COPIES_PER_DAY {
        assert_eq!(copy(&r, &p, &limits).await.unwrap(), Outcome::Copied);
    }
    r.log();
    assert_eq!(
        copy(&r, &p, &limits).await.unwrap(),
        skipped(Skip::Allowance)
    );
    std::fs::remove_file(r.devices.image("p")).unwrap();
    assert_eq!(copy(&r, &p, &limits).await.unwrap(), skipped(Skip::NoDisk));
    // The project deleted, and its slug another's by now.
    r.store.delete_project("p").unwrap();
    assert_eq!(copy(&r, &p, &limits).await.unwrap(), skipped(Skip::NoDisk));
    let other = r.project("p", "other");
    assert_eq!(copy(&r, &p, &limits).await.unwrap(), skipped(Skip::Off));
    assert!(r.log().is_empty());
    assert!(r.copies(&other.1).is_empty());
}

/// A device held for a moment: tried again twice, each time only with no snapshot in place.
#[tokio::test]
async fn a_device_held_briefly_is_tried_again() {
    let r = rig().await;
    let p = r.project("p", "t");
    let held = |r: &Rig, times: usize| {
        for _ in 0..times {
            let why = NotFrozen::Briefly(anyhow!("udev"));
            r.devices.said().refuse.push_back(why);
        }
    };
    held(&r, 3);
    copy(&r, &p, &limits()).await.unwrap_err();
    assert_eq!(r.log(), ["freeze p 0"; 3]);
    r.assert_no_copy(&p.1);
    held(&r, 2);
    assert_eq!(copy(&r, &p, &limits()).await.unwrap(), Outcome::Copied);
    r.log();

    held(&r, 1);
    let devices = Arc::downgrade(&r.devices);
    let hook = move |_: &str| devices.upgrade().unwrap().said().occupied = true;
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let outcome = copy(&r, &p, &limits()).await.unwrap();
    assert_eq!(outcome, Outcome::Skipped(Skip::Occupied));
    assert_eq!(
        r.log(),
        ["freeze p 1"],
        "not beside what is left of the first"
    );
}

/// The provider loses the file it took: sent once more from the same sealed file, then no more.
#[tokio::test]
async fn a_file_missing_at_the_provider_is_sent_once_more() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.s3.state().miss_heads = 2;
    copy(&r, &p, &limits()).await.unwrap_err();
    r.assert_no_copy(&p.1);
    r.log();
    r.s3.state().miss_heads = 1;
    assert_eq!(copy(&r, &p, &limits()).await.unwrap(), Outcome::Copied);
    assert_eq!(r.log().len(), 4, "frozen once");
    let record = &r.records()[0];
    let name = format!("o/{}", record.files[0].id.to_hex());
    let versions = r.s3.state().objects[&name].clone();
    assert_eq!(versions.len(), 2);
    assert_eq!(record.files[0].version_id, versions[1].id);
    assert_eq!(r.restored(record).await.len(), 3 * MB);
}

/// A snapshot that can't be ended doesn't cost the copy, which was exact.
#[tokio::test]
async fn an_exact_copy_is_kept_when_its_snapshot_cannot_be_ended() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.devices.said().end_fails = true;
    assert_eq!(copy(&r, &p, &limits()).await.unwrap(), Outcome::Copied);
    assert_eq!(r.copies(&p.1).len(), 1);
    let next = copy(&r, &p, &limits()).await.unwrap();
    assert_eq!(next, Outcome::Skipped(Skip::Occupied));
}

/// A read that hangs in the kernel isn't waited for, and its snapshot is ended all the same.
#[tokio::test]
async fn a_hanging_read_does_not_hold_the_snapshot() {
    let r = rig().await;
    let p = r.project("p", "t");
    let (go, hang) = std::sync::mpsc::channel::<()>();
    let hang = std::sync::Mutex::new(hang);
    let hook = move |_: &str| {
        let _ = hang.lock().unwrap().recv();
    };
    *r.devices.on_chunk.lock().unwrap() = Some(Arc::new(hook));
    r.devices.said().may_hang = true;
    let limits = DiskLimits {
        reading: Duration::from_millis(50),
        hanging: Duration::from_millis(50),
        ..limits()
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), copy(&r, &p, &limits)).await;
    // Or a thread still waiting would keep a failed test from ending.
    drop(go);
    let e = ended.expect("it waits for the read").unwrap_err();
    assert!(format!("{e:#}").contains("hangs"), "{e:#}");
    assert_eq!(r.log(), ["freeze p 0", "end p 0"]);
    assert_eq!(r.devices.said().in_place, 0);
}

/// Nothing hangs in the device: what is slow is whoever writes the sealed file, here for want of a
/// thread.
#[test]
fn a_seal_that_is_late_is_not_called_a_hanging_device() {
    let one_thread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(Some(wait));
    one_thread.block_on(async {
        let r = rig().await;
        let p = r.project("p", "t");
        let hook = move |_: &str| {
            let wait = wait.lock().unwrap().take().unwrap();
            tokio::task::spawn_blocking(move || wait.recv());
        };
        *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
        r.devices.said().may_hang = true;
        let limits = DiskLimits {
            reading: Duration::from_millis(50),
            hanging: Duration::from_millis(50),
            ..limits()
        };
        let ended = tokio::time::timeout(Duration::from_secs(20), copy(&r, &p, &limits)).await;
        drop(go);
        let e = ended.expect("it waits for the seal").unwrap_err();
        assert_eq!(e.downcast_ref(), Some(&Ended::Unwritten), "{e:#}");
    });
}

/// More in use than can be read in time: refused, by its own name, before anything is frozen.
#[tokio::test]
async fn a_disk_too_big_to_read_in_time_is_not_frozen() {
    assert_eq!(DiskLimits::default().readable(), Some(27_000_000_000));
    let r = rig().await;
    let p = r.project("p", "t");
    let used = r.devices().disk("p").await.unwrap().unwrap().allocated;
    let limits = |rate| DiskLimits {
        pace: ReadLimit::bytes_per_sec(rate),
        reading: Duration::from_secs(2),
        ..limits()
    };
    assert_eq!(used % 2, 0);
    let e = copy(&r, &p, &limits(used / 2 - 1)).await.unwrap_err();
    assert_eq!(e.downcast_ref(), Some(&Ended::TooBig));
    assert!(r.log().is_empty(), "frozen for nothing");
    r.assert_no_copy(&p.1);
    let fits = DiskLimits {
        // Read at once all the same.
        hanging: Duration::from_secs(20),
        ..limits(used / 2)
    };
    fits.check_size(&r.devices().disk("p").await.unwrap().unwrap())
        .unwrap();
}

/// What the disk takes up is asked again just before the freeze: the key's control store may have
/// taken long.
#[tokio::test]
async fn a_disk_is_billed_as_it_was_when_frozen() {
    let r = rig().await;
    let p = r.project("p", "t");
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let grow = async {
        arrived.notified().await;
        let image = File::options().write(true).open(r.devices.image("p"));
        let image = image.unwrap();
        image.write_all_at(&vec![2; MB], MB as u64).unwrap();
        image.sync_all().unwrap();
        release.notify_one();
    };
    let limits = limits();
    let (copied, ()) = tokio::join!(copy(&r, &p, &limits), grow);
    assert_eq!(copied.unwrap(), Outcome::Copied);
    let now = std::fs::metadata(r.devices.image("p")).unwrap();
    let billed = r.copies(&p.1)[0].billed_bytes;
    assert_eq!(billed, Some(now.blocks() * 512));
    assert!(billed >= Some(3 * MB as u64));
}

/// Refused before the freeze unless a fifth stays free: of one file system for both, or of each.
#[tokio::test]
async fn a_copy_without_room_is_refused() {
    let r = rig().await;
    let p = r.project("p", "t");
    let disk = r.devices().disk("p").await.unwrap().unwrap();
    let (area, data) = (disk.area_bytes, disk.allocated);
    assert!(area != data);
    let total = 100 << 20;
    // Whether they are one file system, what is free at each, and whether that will do.
    let fifth = total / 5;
    for (one, areas, work, fits) in [
        (true, fifth + area + data, fifth + area + data, true),
        (
            true,
            fifth + area + data - 1,
            fifth + area + data - 1,
            false,
        ),
        (false, fifth + area, fifth + data, true),
        (false, fifth + area - 1, fifth + data, false),
        (false, fifth + area, fifth + data - 1, false),
        (true, 0, 0, false),
    ] {
        let limits = DiskLimits {
            room: Arc::new(move |path| {
                let at_work = path.ends_with("work");
                Ok(FsRoom {
                    dev: u64::from(!one && at_work),
                    total,
                    free: if at_work { work } else { areas },
                })
            }),
            ..limits()
        };
        let checked = check_room(&limits.room, &disk, &r.worker.setup.work_dir);
        assert_eq!(checked.is_ok(), fits, "{one} {areas} {work}");
        if !fits {
            let e = copy(&r, &p, &limits).await.unwrap_err();
            assert_eq!(e.downcast_ref(), Some(&Ended::NoRoom));
            assert!(r.log().is_empty(), "frozen without room");
        }
    }
    r.assert_no_copy(&p.1);
}

#[test]
fn room_is_asked_of_the_nearest_directory_there_is() {
    let dir = tempfile::tempdir().unwrap();
    let there = room_at(dir.path()).unwrap();
    assert!(there.total > 0 && there.free <= there.total);
    assert_eq!(there.dev, room_at(&dir.path().join("a/b")).unwrap().dev);
}

/// A sleeping app's disk that nobody touched: another record of the same file. Touched, running, or
/// with a copy that can't be relied on, it is read again.
#[tokio::test]
async fn an_unchanged_disk_is_recorded_without_reading_it() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.devices.said().asleep.insert("p".into());
    let (limits, mut stamps) = (limits(), Stamps::new());
    let first = copy_with(&r, &p, &limits, &mut stamps).await.unwrap();
    assert_eq!(first, Outcome::Copied);
    r.log();
    let second = copy_with(&r, &p, &limits, &mut stamps).await.unwrap();
    assert_eq!(second, Outcome::Repeated);
    assert_eq!(r.log(), ["unchanged? p 1"]);
    let records = r.records();
    assert_eq!(records.len(), 2);
    let named = |r: &CopyRecord| serde_json::to_value(&r.files[0]).unwrap();
    assert_eq!(named(&records[0]), named(&records[1]));
    assert_eq!(r.restored(&records[1]).await.len(), 3 * MB);
    let copies = r.copies(&p.1);
    assert_eq!(copies.len(), 2);
    assert!(copies.iter().all(|c| c.billed_bytes.is_some()));
    r.assert_nothing_left();
}

/// Everything that makes the last copy's file no answer, each on its own.
#[tokio::test]
async fn a_disk_that_may_have_changed_is_copied_whole() {
    type Change = fn(&Rig, &ItemId, &mut Stamps);
    let cases: [(&str, Change, usize); 6] = [
        (
            "written to",
            |r, _, _| {
                sleep_past_a_tick();
                let image = File::options().write(true).open(r.devices.image("p"));
                image.unwrap().write_all_at(&[5], 7).unwrap();
            },
            1,
        ),
        (
            "another file of the same bytes",
            |r, _, _| {
                let (img, new) = (r.devices.image("p"), r.devices.dir.join("new"));
                std::fs::copy(&img, &new).unwrap();
                std::fs::rename(new, img).unwrap();
            },
            1,
        ),
        ("its app runs", |r, _, _| r.devices.said().asleep.clear(), 1),
        (
            "found bad",
            |r, item, _| {
                let c = &r.copies(item)[0].record;
                (r.store)
                    .record_copy_verdict(&c.name, &c.version_id, false, now_unix())
                    .unwrap();
            },
            0,
        ),
        (
            "not at the provider",
            |r, _, _| r.s3.state().miss_heads = 1,
            1,
        ),
        (
            "the stamp is of another file",
            |_, item, stamps| stamps.get_mut(item).unwrap().file_id = "00".into(),
            0,
        ),
    ];
    for (what, change, asked) in cases {
        let r = rig().await;
        let p = r.project("p", "t");
        r.devices.said().asleep.insert("p".into());
        let (limits, mut stamps) = (limits(), Stamps::new());
        copy_with(&r, &p, &limits, &mut stamps).await.unwrap();
        r.log();
        change(&r, &p.1, &mut stamps);
        let next = copy_with(&r, &p, &limits, &mut stamps).await.unwrap();
        assert_eq!(next, Outcome::Copied, "{what}");
        let log = r.log();
        let asks = log.iter().filter(|l| l.starts_with("unchanged?")).count();
        assert_eq!(asks, asked, "{what}");
        assert_eq!(log.len(), asks + 4, "{what}");
    }
}

/// Two records name one file, and the verdict reaches the older: the file is as bad for the newer,
/// so it is due, and copied whole.
#[tokio::test]
async fn a_file_any_copy_knows_to_be_bad_is_not_recorded_again() {
    let r = rig().await;
    let p = r.project("p", "t");
    r.devices.said().asleep.insert("p".into());
    let (limits, mut stamps) = (limits(), Stamps::new());
    for want in [Outcome::Copied, Outcome::Repeated] {
        let done = copy_with(&r, &p, &limits, &mut stamps).await.unwrap();
        assert_eq!(done, want);
    }
    let fit = || r.store.fit_disk_copy(&p.1, now_unix()).unwrap();
    let copies = r.copies(&p.1);
    let file = |c: &jkbase_control::store::BackupCopy| c.main.as_ref().unwrap().file_id.clone();
    assert_eq!(file(&copies[0]), file(&copies[1]));
    assert!(fit().is_some());
    let last = fit().unwrap().record;
    let old = copies.iter().find(|c| c.record != last).unwrap();
    r.store
        .record_copy_verdict(&old.record.name, &old.record.version_id, false, now_unix())
        .unwrap();
    let last = r.store.latest_backup_copy(&p.1, None, now_unix()).unwrap();
    assert!(last.unwrap().unfit_since().is_none(), "it is the older's");
    assert!(fit().is_none(), "due");
    r.log();
    let key = r
        .worker
        .sealing_key("p", p.0.generation.as_deref().unwrap());
    let of = Of {
        pid: "p",
        item: p.1,
        kind: ItemKind::Disk,
        disk: r.devices().disk("p").await.unwrap().unwrap(),
    };
    let (key, stamps, devices) = (key.await.unwrap(), RefCell::new(stamps), r.devices());
    let again = r.worker.repeat(&devices, &of, &key, &stamps);
    assert_eq!(again.await.unwrap(), None);
    assert!(r.log().is_empty(), "not even asked");
}

/// File times are only as fine as the kernel's tick.
fn sleep_past_a_tick() {
    std::thread::sleep(Duration::from_millis(20));
}

/// An app that woke and wrote while its disk was read: the copy counts, its stamp doesn't.
#[tokio::test]
async fn a_disk_written_to_while_it_is_read_has_no_stamp() {
    let r = rig().await;
    let p = r.project("p", "t");
    let before = std::fs::read(r.devices.image("p")).unwrap();
    r.devices.said().asleep.insert("p".into());
    let image = r.devices.image("p");
    let hook = move |_: &str| {
        sleep_past_a_tick();
        let image = File::options().write(true).open(&image).unwrap();
        image.write_all_at(&[5], 7).unwrap();
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let mut stamps = Stamps::new();
    let done = copy_with(&r, &p, &limits(), &mut stamps).await.unwrap();
    assert_eq!(done, Outcome::Copied);
    assert!(stamps.is_empty());
    assert!(r.restored(&r.records()[0]).await == before);
}
