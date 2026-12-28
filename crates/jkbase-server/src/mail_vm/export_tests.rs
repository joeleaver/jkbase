//! Exports from the mail VMs' rig into a real object store: what ends one, and that only a whole one
//! leaves an object. Time is the test's: it goes on only when nothing else does.

use super::*;
use crate::mail_vm::export::Exporter;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::host_upload::{HostUpload, Target};
use jkbase_control::api::{ExportNotBegun, MailExport};
use jkbase_control::store::{
    ExportRefusal, ExportState, MailboxExport, MailboxRefusal, PlaneState,
};
use jkbase_objectstore::ObjectStore;
use rig::*;

#[path = "export_rig.rs"]
mod rig;

fn has(archive: &[u8], text: &[u8]) -> bool {
    archive.windows(text.len()).any(|w| w == text)
}

#[tokio::test(start_paused = true)]
async fn a_whole_mailbox_becomes_an_object_and_the_mailbox_is_told() {
    let x = exports().await;
    let e = x.begin("jo").await;
    assert_eq!(e.state, ExportState::Waiting);
    assert!(e.key.starts_with("mailbox-exports/jo@shop.example/20"));
    let row = x.ended(&e).await;
    assert_eq!(
        (row.state, row.why, row.letters),
        (ExportState::Done, None, 3)
    );
    let archive = x.archive(&e).await;
    assert_eq!(row.archive_bytes, archive.len() as u64);
    for letter in x.shelf.letters.lock().unwrap().iter() {
        assert!(has(&archive, letter));
    }
    assert_eq!((row.events, row.contacts), (1, 0));
    assert!(has(&archive, rig::EVENT));
    assert!(tar::Archive::new(&archive[..]).entries().unwrap().count() >= 3);
    eventually("a notice", async || x.row(&e).noticed == Some(true)).await;
    let letters = x.m.letters();
    let [notice] = &letters[..] else { panic!() };
    assert!(notice.contains("RCPT TO:<jo@shop.example>"), "{notice}");
    assert!(notice.contains("copied into an archive"), "{notice}");
    // Its password is gone, and nothing else is left.
    x.m.r.round(&x.m.r.vms()).await;
    assert_eq!(x.tags(), Vec::<String>::new());
    let uploads = x.store().await.list_multipart_uploads(BUCKET).await;
    assert!(uploads.unwrap().is_empty());
    // Again, into another object.
    let again = x.begin("jo").await;
    assert_eq!(x.ended(&again).await.state, ExportState::Done);
    assert_eq!(x.store().await.usage_counts().await.unwrap().1, 2);
}

#[tokio::test(start_paused = true)]
async fn an_empty_mailbox_is_an_archive_too() {
    let x = exports().await;
    x.shelf.letters.lock().unwrap().clear();
    let e = x.begin("jo").await;
    let row = x.ended(&e).await;
    assert_eq!(
        (row.state, row.letters),
        (ExportState::Done, 0),
        "{:?}",
        row.why
    );
    assert!(
        tar::Archive::new(&x.archive(&e).await[..])
            .entries()
            .is_ok()
    );
}

/// The reconciler goes on meanwhile, and doesn't take the export's password for a stray one.
#[tokio::test(start_paused = true)]
async fn the_reconciler_leaves_the_password_of_a_live_export() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    let tags = x.tags();
    assert_eq!(tags.len(), 1);
    assert_eq!(x.m.r.round(&x.m.r.vms()).await, 0, "nothing is due");
    x.m.r.reconciler.ask(&e.mbx_id);
    assert_eq!(x.m.r.round(&x.m.r.vms()).await, 1, "and the turn is free");
    assert_eq!(x.tags(), tags);
    assert_eq!(x.row(&e).state, ExportState::Running);
    let store = x.store().await;
    assert_eq!(store.usage_counts().await.unwrap().1, 0, "no object yet");
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    x.m.r.round(&x.m.r.vms()).await;
    assert_eq!(x.tags(), Vec::<String>::new());
}

/// In the middle of a letter, and within seconds.
#[tokio::test(start_paused = true)]
async fn it_is_cut_when_what_it_goes_by_changes() {
    type Change = fn(&Exports);
    let suspended: Change = |x| x.m.r.change("jo", suspend(true));
    let deleted: Change = |x| {
        let s = &x.m.r.store;
        let gone = s.delete_mailbox("shop", by("t1"), "jo@shop.example", unix_now());
        gone.unwrap().unwrap();
    };
    let upgraded: Change = |x| {
        let plane = x.m.r.plane("shop");
        x.m.r.store.begin_mail_upgrade(&plane, false, 1).unwrap();
    };
    let revoked: Change = |x| assert!(x.m.r.store.delete_mail_approval("shop").unwrap());
    // Off and on again between two looks.
    let bounced: Change = |x| {
        for step in [PlaneStep::Starting, PlaneStep::On] {
            let plane = x.m.r.plane("shop");
            let stepped = x.m.r.store.step_mailbox_plane(&plane, step).unwrap();
            assert!(stepped.is_some());
        }
    };
    let slept: Change = |x| {
        let mut plat = x.m.r.platform.try_lock().unwrap();
        plat.vm_states.insert(ID.into(), VmLifecycle::Hibernated);
    };
    let restarted: Change = |x| {
        let mut plat = x.m.r.platform.try_lock().unwrap();
        plat.vm_incarnations.commit(ID);
    };
    for (change, why) in [
        (suspended, "the mailbox was suspended"),
        (deleted, "the mailbox was deleted"),
        (upgraded, "is being upgraded"),
        (revoked, "stopped by an operator"),
        (bounced, "mail server was stopped"),
        (slept, "restarted meanwhile"),
        (restarted, "restarted meanwhile"),
    ] {
        let x = exports().await;
        let e = x.in_the_middle().await;
        let began = Instant::now();
        change(&x);
        let row = x.ended(&e).await;
        assert!(began.elapsed().as_secs() < 5, "{why}");
        assert_eq!(row.state, ExportState::Failed);
        assert!(row.why.as_ref().unwrap().contains(why), "{row:?}");
        assert_eq!(x.shelf.held.load(Ordering::SeqCst), 0, "still connected");
        let store = x.store().await;
        assert_eq!(store.usage_counts().await.unwrap().1, 0);
        assert!(
            store
                .list_multipart_uploads(BUCKET)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(x.m.letters().is_empty(), "nothing was exported to tell of");
        // For the reconciler, which gets to it once the plane is on and its VM up.
        assert!(x.m.r.reconciler.notes.lock().unwrap().exports.is_empty());
    }
    let x = exports().await;
    let e = x.in_the_middle().await;
    x.m.r.change("jo", suspend(true));
    x.failed(&e, "suspended").await;
}

/// The door sees it at the next letter, before anybody looks again; the customer hears why all the same.
#[tokio::test(start_paused = true)]
async fn an_upgrade_is_the_reason_also_when_the_door_sees_it_first() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    // Between two looks.
    sleep(std::time::Duration::from_millis(500)).await;
    let plane = x.m.r.plane("shop");
    x.m.r.store.begin_mail_upgrade(&plane, false, 1).unwrap();
    x.shelf.go.add_permits(1);
    let row = x.ended(&e).await;
    assert_eq!(row.state, ExportState::Failed);
    assert!(
        row.why.as_ref().unwrap().contains("is being upgraded"),
        "{row:?}"
    );
}

/// It is given letters all the time, and still ends.
#[tokio::test(start_paused = true)]
async fn an_export_ends_after_an_hour() {
    let x = exports().await;
    x.shelf.letters.lock().unwrap()[1] = vec![b'x'; 1 << 20];
    x.odd(1, Gives::Drips);
    let began = Instant::now();
    let e = x.begin("jo").await;
    x.failed(&e, "over an hour").await;
    let took = began.elapsed().as_secs();
    assert!((3000..=3600).contains(&took), "{took}");
}

#[tokio::test(start_paused = true)]
async fn whatever_goes_wrong_leaves_nothing_and_says_why() {
    let x = exports().await;
    x.odd(2, Gives::Short);
    let e = x.begin("jo").await;
    x.failed(&e, "broke off").await;

    // From before there were exports.
    *x.shelf.odd.lock().unwrap() = None;
    x.m.r.shop.state.lock().unwrap().refuses = Some("add-password");
    let e = x.begin("jo").await;
    x.failed(&e, "too old").await;
    x.m.r.shop.state.lock().unwrap().refuses = None;

    let mut quota = x.m.r.store.get_quota("shop").unwrap();
    let max = std::mem::replace(&mut quota.storage_bytes_max, 1);
    x.m.r.store.set_quota("shop", &quota).unwrap();
    let e = x.begin("jo").await;
    x.failed(&e, "storage quota").await;
    (quota.storage_bytes_max, quota.max_objects) = (max, 0);
    x.m.r.store.set_quota("shop", &quota).unwrap();
    let e = x.begin("jo").await;
    x.failed(&e, "as many objects").await;
    assert!(x.m.letters().is_empty());
}

/// A panic is an end like any other.
#[tokio::test(start_paused = true)]
async fn an_export_that_breaks_the_job_fails() {
    let mut x = exports().await;
    x.exporter = exporter(&x.m, &x.shelf, &x.storage, |_, _| panic!("on purpose"));
    let e = x.begin("jo").await;
    x.failed(&e, "our side").await;
}

#[tokio::test(start_paused = true)]
async fn only_into_a_bucket_of_the_project() {
    let x = exports().await;
    for bucket in ["blogs-own", "none", "", "../../blog", "a/b"] {
        let begun = x.exporter.clone().begin(x.request("shop", "jo", bucket));
        assert!(
            matches!(begun.await, Err(ExportNotBegun::NoBucket)),
            "{bucket}"
        );
    }
    let mut theirs = x.request("shop", "jo", BUCKET);
    theirs.tenant_id = "t2".into();
    let Err(ExportNotBegun::Refused(why)) = x.exporter.clone().begin(theirs).await else {
        panic!("begun, or refused in another way")
    };
    assert_eq!(why, MailboxRefusal::ProjectGone.into());
    assert!(x.m.r.store.unsettled_mailbox_exports().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_at_a_time_and_a_waiting_one_ends_by_itself() {
    let x = exports().await;
    let running = x.in_the_middle().await;
    let blog = x.request("blog", "bo", "blogs-own");
    let blog = x.exporter.clone().begin(blog).await;
    let blog = blog.unwrap_or_else(|_| panic!("not begun"));
    x.m.r.add("shop", "al");
    x.m.r.round(&x.m.r.vms()).await;
    let al = x.begin("al").await;
    // Less than what a mail server may be silent for.
    sleep(std::time::Duration::from_secs(20)).await;
    for waits in [&blog, &al] {
        let row = x.row(waits);
        assert_eq!(row.state, ExportState::Waiting, "{:?}", row.why);
    }
    // It isn't its turn, and it is told at once.
    let address = "al@shop.example";
    let store = &x.m.r.store;
    store
        .change_mailbox("shop", by("t1"), address, &suspend(true), FREE, 1)
        .unwrap()
        .unwrap();
    let row = x.ended(&al).await;
    assert_eq!(row.why.as_deref(), Some("the mailbox was suspended"));
    assert_eq!(x.row(&running).state, ExportState::Running);
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&running).await.state, ExportState::Done);
    assert_eq!(x.ended(&blog).await.state, ExportState::Done);
    assert_eq!(x.shelf.most_held.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn it_wakes_the_vm() {
    let x = exports().await;
    let sleeping = VmLifecycle::Hibernated;
    (x.m.r.platform.lock().await.vm_states).insert(ID.into(), sleeping);
    let e = x.begin("jo").await;
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    assert_eq!(*x.m.r.woken.lock().unwrap(), [ID]);
}

/// So that nobody puts it to sleep meanwhile.
#[tokio::test(start_paused = true)]
async fn the_vm_isnt_idle_while_it_is_read() {
    let x = exports().await;
    let activity: jkbase_proxy::ActivityTracker = Default::default();
    let by = x.m.by(WELL, plain as Plain);
    let host = Deliverer {
        reconciler: by.reconciler,
        activity: activity.clone(),
        connect: Post {
            vms: by.connect,
            shelf: x.shelf.clone(),
        },
    };
    x.odd(1, Gives::Half);
    let exporter = Exporter::new(Arc::new(host), x.storage.clone());
    let begun = exporter.begin(x.request("shop", "jo", BUCKET)).await;
    assert!(begun.is_ok());
    x.held().await;
    activity.write().await.clear();
    sleep(std::time::Duration::from_secs(5)).await;
    assert!(activity.read().await.contains_key(ID));
}

/// A delete waits for whoever writes: not for the mail VM.
#[tokio::test(start_paused = true)]
async fn it_does_not_hold_up_the_projects_delete() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    let began = Instant::now();
    let within = std::time::Duration::from_secs(60);
    let drained = x.gates.drain("shop", within).await;
    assert!(drained.is_ok() && began.elapsed().as_secs() == 0);
    x.m.r.store.delete_mailbox_plane("shop", 1).unwrap();
    x.m.r.store.delete_project("shop").unwrap();
    drop(drained);
    let held = async || x.shelf.held.load(Ordering::SeqCst) == 0;
    eventually("the end of it", held).await;
    let row = x.m.r.store.mailbox_export(&e.mbx_id, &e.mailbox_id);
    assert_eq!(row.unwrap(), None);
}

/// What a killed server leaves: a row that isn't over, and an upload.
#[tokio::test(start_paused = true)]
async fn a_restart_ends_what_was_under_way() {
    let x = exports().await;
    let m = x.m.r.row("shop", "jo");
    let write = async |id: &str, completing: bool, make: bool, bytes: u64| {
        let new = jkbase_control::store::NewExport {
            project_id: "shop",
            tenant_id: "t1",
            mailbox_id: &m.id,
            id,
            bucket: BUCKET,
            key: id,
        };
        let row = x.m.r.store.begin_mailbox_export(new, 1).unwrap().unwrap();
        let to = Target {
            project_id: "shop".into(),
            tenant_id: "t1".into(),
            bucket: BUCKET.into(),
            key: id.into(),
        };
        let up = HostUpload::begin(x.storage.clone(), to, "application/x-tar").await;
        let mut up = up.unwrap();
        up.write(b"archive").await.unwrap();
        up.flush().await.unwrap();
        if make {
            up.complete().await.unwrap();
        }
        let step = |r: &mut MailboxExport| {
            r.state = ExportState::Running;
            (r.completing, r.archive_bytes) = (completing, bytes);
        };
        x.m.r.store.step_mailbox_export(&row, step).unwrap();
        x.exporter.end_old();
        x.ended(&row).await
    };
    for completing in [false, true] {
        let row = write(&format!("cut-{completing}"), completing, false, 7).await;
        assert_eq!(row.state, ExportState::Failed);
        assert!(row.why.unwrap().contains("restarted"));
        x.nothing_is_left().await;
    }
    // Something of its name, but not from its last step.
    for (id, completing, bytes) in [("others", false, 7), ("other-size", true, 8)] {
        let row = write(id, completing, true, bytes).await;
        assert_eq!(row.state, ExportState::Failed, "{id}");
    }
    let row = write("whole", true, true, 7).await;
    assert_eq!((row.state, row.why.clone()), (ExportState::Done, None));
    eventually("a notice", async || x.row(&row).noticed == Some(true)).await;
    // Done, and the server ended before the mailbox was told.
    let untold = |r: &mut MailboxExport| r.noticed = None;
    x.m.r.store.step_mailbox_export(&row, untold).unwrap();
    x.exporter.end_old();
    eventually("the notice", async || x.row(&row).noticed == Some(true)).await;
    assert_eq!(x.m.letters().len(), 2);
}

/// Neither done nor failed while nobody can tell: the object may be there.
#[tokio::test(start_paused = true)]
async fn a_store_that_cannot_be_read_is_asked_again() {
    let x = exports().await;
    let e = x.begin("jo").await;
    let done = x.ended(&e).await;
    eventually("a notice", async || x.row(&e).noticed == Some(true)).await;
    // As a server leaves it that ends right after the last step.
    let step = |r: &mut MailboxExport| {
        (r.state, r.noticed, r.ended_unix) = (ExportState::Running, None, None);
    };
    x.m.r.store.step_mailbox_export(&e, step).unwrap();
    // The next server's store: with the object, and something else in its place at first.
    let elsewhere = x.m.r.dir.path().join("elsewhere");
    let (at, aside) = (elsewhere.join("objectstore/shop"), elsewhere.join("shop"));
    let store = ObjectStore::open(&at).unwrap();
    store.create_bucket(BUCKET).await.unwrap();
    let archive = x.archive(&e).await;
    let put = store.put_object(BUCKET, &e.key, &archive[..], "application/x-tar", None);
    put.await.unwrap();
    drop(store);
    std::fs::rename(&at, &aside).unwrap();
    std::fs::write(&at, "no directory").unwrap();
    let (control, gates) = (x.m.r.store.clone(), x.gates.clone());
    let next = ObjectStoreService::new(elsewhere, control, "s".into(), gates);
    exporter(&x.m, &x.shelf, &Arc::new(next), plain).end_old();
    sleep(std::time::Duration::from_secs(600)).await;
    assert_eq!(x.row(&e).state, ExportState::Running);
    std::fs::remove_file(&at).unwrap();
    std::fs::rename(&aside, &at).unwrap();
    let row = x.ended(&e).await;
    assert_eq!((row.state, row.why), (ExportState::Done, None));
    assert_eq!(row.archive_bytes, done.archive_bytes);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_cannot_be_told_is_no_failure() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    x.m.edit(|a| a["usedDiskQuota"] = u64::MAX.into());
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    eventually("a try", async || x.row(&e).noticed.is_some()).await;
    assert_eq!(x.row(&e).noticed, Some(false));
}

#[tokio::test(start_paused = true)]
async fn the_stores_refusals_come_through() {
    let x = exports().await;
    x.in_the_middle().await;
    let again = x.exporter.clone().begin(x.request("shop", "jo", BUCKET));
    let Err(ExportNotBegun::Refused(why)) = again.await else {
        panic!("begun, or refused in another way")
    };
    assert_eq!(why, ExportRefusal::Open(ExportState::Running));
    let plane = x.m.r.plane("shop");
    x.m.r.store.begin_mail_upgrade(&plane, false, 1).unwrap();
    let again = x.exporter.clone().begin(x.request("shop", "jo", BUCKET));
    let Err(ExportNotBegun::Refused(why)) = again.await else {
        panic!("begun, or refused in another way")
    };
    assert_eq!(why, ExportRefusal::MailServer(PlaneState::Upgrading));
}

/// It makes a password of its own.
#[tokio::test(start_paused = true)]
async fn no_export_begins_in_a_hold() {
    let x = exports().await;
    x.m.r.hold(true).await;
    let begun = x.exporter.clone().begin(x.request("shop", "jo", BUCKET));
    assert!(matches!(
        begun.await,
        Err(ExportNotBegun::Refused(ExportRefusal::MailServer(
            PlaneState::Starting
        )))
    ));
}
