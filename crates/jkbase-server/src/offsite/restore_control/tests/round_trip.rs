//! What a good copy gives back, and that the machine works with it.

use super::super::super::restore::tests::Up;
use super::super::super::restore::{
    self as files, Opener, Outcome, Report as FilesReport, Sources, live_seq,
};
use super::*;
use crate::offsite::config::Setup;
use crate::offsite::worker::Worker;
use crate::slow_remote::config::{SlowTargets, Target};
use jkbase_control::store::{Project, ProjectState};
use std::os::unix::fs::PermissionsExt;

/// Bring back the project's files with `restore-files`, by the restored catalogue.
async fn restore_files(l: &Lost, control: &Store, opener: Opener) -> FilesReport {
    let work = l.dir.path().join("slow-work");
    std::fs::create_dir_all(&work).unwrap();
    let slow = Target {
        name: "use".into(),
        client: l.slow_s3.client(),
    };
    let slow = SlowTargets::new(vec![slow], work).unwrap();
    let from = Sources {
        nightly: &l.s3.client(),
        hourly: None,
        slow: Some(&slow),
    };
    let req = files::Request {
        project: PROJECT,
        record: &l.files.record.name,
        allow_missing: false,
        now: now_unix(),
        confirm: &|_| Ok(()),
        disk: &Free::at,
        crash_after: None,
    };
    let done = files::restore(control, &l.data(), from, &opener, req).await;
    match done.unwrap() {
        Outcome::Restored(r) => r,
        o => panic!("{o:?}"),
    }
}

fn mode(p: &Path) -> u32 {
    p.metadata().unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn the_recovery_key_alone_brings_back_the_control_store_then_the_files() {
    let l = lost().await;
    assert!(!l.host_key().exists());
    let r = l.run(|_| {}).await.unwrap();
    assert!(r.host_key_made && r.replaced.is_none());
    assert_eq!((r.facts.projects, r.moved.data_keys), (1, 1));
    assert_eq!(r.files, [PROJECT]);
    assert!(r.databases.is_empty());
    assert_eq!(mode(&l.host_key()), 0o400);
    assert_eq!(mode(&l.live()), 0o600);

    // An empty index, numbered so that no confirmation of the lost one's can reach it.
    let control = l.assert_restored();
    let live = l.data().join("objectstore").join(PROJECT);
    assert!(contents(&live).await.is_empty());
    let seq = live_seq(&live).await;
    let confirmed = control.confirmed_index_seq(PROJECT).unwrap().unwrap();
    assert!(confirmed > 0 && seq > confirmed + SEQ_MARGIN);

    // The new host key is all `restore-files` needs now.
    let host = Opener::Host(HostKey::load(&l.host_key()).unwrap());
    let f = restore_files(&l, &control, host).await;
    assert_eq!(f.objects, l.want.len() as u64 + 1);
    assert!(f.slow.missing.is_empty() && f.slow.unchecked.is_empty());
    assert_eq!(contents(&live).await, l.want);
    assert!(l.hold().exists(), "other projects may still need it");
}

/// What the backup job itself sends, to each bucket, is dated and restores.
#[tokio::test]
async fn the_backup_jobs_own_copies_restore() {
    let (u, want, files) = before().await;
    let sender = |s3: &FakeS3| {
        let to = vec![u.recovery.to_public()];
        Sender::new(s3.client(), to, jkbase_s3::StorageClass::Standard, u.work()).unwrap()
    };
    let setup = Setup {
        sender: sender(&u.r.s3),
        hourly: Some(sender(&u.hourly_s3)),
        keys: u.r.keys.clone(),
        work_dir: u.work(),
    };
    u.r.s3.state().lock_days = 30;
    u.hourly_s3.state().lock_days = 2;
    let mut w = Worker::new(setup, u.r.control.clone(), Default::default());
    w.round(vec![]).await;
    let l = lose(u, want, files);
    let copies = l.copies().await;
    assert_eq!(copies.len(), 2);
    for (n, copy) in copies.iter().enumerate() {
        let s3 = match copy.schedule {
            CopySchedule::Nightly => l.s3.client(),
            CopySchedule::Hourly => l.hourly_s3.client(),
        };
        let r = l.restore_copy(copy, &s3, n > 0).await.unwrap();
        let taken = r.facts.taken_unix.unwrap();
        assert!(taken.abs_diff(now_unix()) < 600);
        l.assert_restored();
    }
}

#[tokio::test]
async fn restore_files_works_with_the_recovery_key_too() {
    let l = lost().await;
    l.run(|_| {}).await.unwrap();
    let control = l.assert_restored();
    restore_files(&l, &control, Opener::Recovery(l.key())).await;
    let live = l.data().join("objectstore").join(PROJECT);
    assert_eq!(contents(&live).await, l.want);
}

/// A project that ran, and never opted in to anything, deploys again: a slot on this host and a
/// version number it never had.
#[tokio::test]
async fn a_project_that_ran_can_be_deployed_again() {
    let (u, want, files) = before().await;
    let plain = Project {
        id: "plain".into(),
        name: "plain".into(),
        tenant_id: Some("someone".into()),
        current_version: Some(3),
        state: ProjectState::Active,
        vm_ip: Some("172.16.0.2".into()),
        domains: vec!["plain.example.com".into()],
        generation: None,
        offsite_backup: false,
    };
    u.r.control.create_project(&plain).unwrap();
    let slot = |n: u8| (format!("172.16.0.{n}"), "02::1".into(), format!("tap{n}"));
    u.r.control.allocate_vm("plain", "lost", &slot).unwrap();
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let r = l.run(|_| {}).await.unwrap();
    assert_eq!(r.moved.to_redeploy, ["plain"]);
    let control = l.assert_restored();
    let p = control.get_project("plain").unwrap().unwrap();
    assert_eq!(p.state, ProjectState::NeedsRedeploy);
    assert_eq!((p.vm_ip, p.domains), (None, plain.domains));
    assert_eq!(control.allocate_deploy_version("plain", 3).unwrap(), 4);
    let (a, new) = control.allocate_vm("plain", "here", &slot).unwrap();
    assert!(new && a.host_id == "here");
    assert!(!l.data().join("objectstore/plain").exists());
}

#[tokio::test]
async fn the_newest_of_both_buckets_is_taken_unless_another_is_named() {
    let (u, want, files) = before().await;
    let old = send(&u, &u.r.sender, Some(now_unix())).await;
    u.r.control.set_secret(PROJECT, "LATER", "v").unwrap();
    send(&u, &u.hourly, Some(now_unix())).await;
    // An hour apart.
    {
        let mut s = u.r.s3.state();
        s.objects.get_mut(CONTROL_STORE).unwrap()[0].last_modified -= 3600;
    }
    let l = lose(u, want, files);
    let all = l.copies().await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].schedule, CopySchedule::Hourly);
    let named = copies::pick(all, Some(&old)).unwrap();
    assert_eq!(named.schedule, CopySchedule::Nightly);
    l.run(|_| {}).await.unwrap();
    let control = l.assert_restored();
    assert_eq!(control.list_secrets(PROJECT).unwrap().len(), 1);
}

#[tokio::test]
async fn a_control_store_without_projects_comes_back() {
    let l = lost().await;
    let control = Store::open(&l.dir.path().join("empty.redb")).unwrap();
    let snap = l.dir.path().join("snap.redb");
    control.snapshot_to(&snap).unwrap();
    stamp_snapshot(&snap, now_unix()).unwrap();
    let to = vec![l.recovery.to_public()];
    let class = jkbase_s3::StorageClass::Standard;
    let sender = Sender::new(l.s3.client(), to, class, l.dir.path().into()).unwrap();
    sender.send_control_store(&snap).await.unwrap();
    let r = l.run(|_| {}).await.unwrap();
    assert_eq!((r.facts.projects, r.moved.data_keys), (0, 0));
    assert!(r.host_key_made && l.live().exists() && l.hold().exists());
}

/// An index already here goes on from where it is, never back.
#[tokio::test]
async fn files_already_on_the_machine_stay() {
    let l = lost().await;
    let live = l.data().join("objectstore").join(PROJECT);
    let store = ObjectStore::open(&live).unwrap();
    store.create_bucket("here").await.unwrap();
    let body = &b"body"[..];
    store
        .put_object("here", "k", body, "text/plain", None)
        .await
        .unwrap();
    store.bump_seq_past(5 * SEQ_MARGIN).await.unwrap();
    drop(store);
    let had = contents(&live).await;
    l.run(|_| {}).await.unwrap();
    assert_eq!(contents(&live).await, had);
    assert!(live_seq(&live).await > 5 * SEQ_MARGIN);
}

/// What the lost index named is locked at the provider still, and so still counts.
#[tokio::test]
async fn the_ledger_never_counts_less_than_before() {
    let (u, want, files): (Up, _, _) = before().await;
    let used = u.r.usage().used();
    assert!(used.bytes > 0);
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    l.run(|_| {}).await.unwrap();
    let control = l.assert_restored();
    let tenant = super::super::super::files_send::tests::TENANT;
    let owner = jkbase_control::store::LedgerOwner::Tenant(tenant);
    let now = control.backup_usage(owner, now_unix()).unwrap().used();
    assert!(now.bytes >= used.bytes && now.files >= used.files);
}
