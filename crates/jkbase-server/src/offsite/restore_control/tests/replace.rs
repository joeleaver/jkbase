//! What is on the disk already: a project's files stay only with the same project.

use super::round_trip::restore_files;
use super::*;
use crate::offsite::restore::Opener;
use jkbase_control::store::{Project, RemoteDeleteRequest};

/// Everywhere something of a project can be.
fn places(id: &str) -> Vec<String> {
    vec![
        format!("objectstore/{id}/f"),
        format!("hosting/{id}/v1/f"),
        format!("run/{id}/f"),
        format!("run/{id}.db/f"),
        format!("snapshots/{id}/f"),
        format!("snapshots/{id}.db/f"),
        format!("db-backups/{id}/f"),
        format!("buildcache/{id}/f"),
        format!("diagnostics/{id}/f"),
        format!("logs/{id}/f"),
        format!("git/{id}.git/f"),
        format!("content-images/{id}.ext4"),
        format!("data-disks/{id}.img"),
        format!("data-disks/{id}.holder"),
        format!("data-disks/{id}.db.img"),
        format!("data-disks/{id}.ext4"),
        format!("disk-restore/{id}/f"),
        format!("mail/run/{id}.mail/f"),
        format!("mail/snapshots/{id}.mail/f"),
        format!("mail/content-images/{id}.mail.ext4"),
        format!("mail/content-images/{id}.mail.ext4.old"),
        format!("mail/data-disks/{id}.mail.img"),
        format!("mail/data-disks/{id}.mail.img.old"),
        format!("mail/data-disks/{id}.mail.img.old.part"),
        format!("mail/data-disks/{id}.mail.img.proven"),
        format!("mail/data-disks/{id}.mail.restored"),
        format!("mail/data-disks/{id}.mail.mbx"),
    ]
}

/// Put files of `id` in all of them, each saying what it is.
pub(super) fn fill(l: &Lost, id: &str) {
    for p in places(id) {
        let at = l.data().join(&p);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, format!("{p} of before")).unwrap();
    }
}

/// Whether all of `id`'s are in `dir`, as [`fill`] made them; none is anything in between.
pub(super) fn all_in(dir: &Path, id: &str) -> bool {
    let found = places(id).into_iter().map(|p| {
        let was = std::fs::read(dir.join(&p)).ok()?;
        assert_eq!(was, format!("{p} of before").as_bytes());
        Some(())
    });
    let found: Vec<_> = found.collect();
    let n = found.iter().flatten().count();
    assert!(n == 0 || n == found.len(), "{id}: {n} of {}", found.len());
    n > 0
}

pub(super) fn register(s: &Store, id: &str, like: &Project) {
    let p = Project {
        id: id.into(),
        generation: None,
        ..like.clone()
    };
    s.create_project(&p).unwrap();
}

/// The copy has PROJECT and `lost-only`. On the machine PROJECT was registered anew, `here-only`
/// too, and `nobody` is in neither store.
async fn reregistered() -> Lost {
    let (u, want, files) = before().await;
    let like = u.r.control.get_project(PROJECT).unwrap().unwrap();
    register(&u.r.control, "lost-only", &like);
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let here = Store::open(&l.live()).unwrap();
    register(&here, PROJECT, &like);
    register(&here, "here-only", &like);
    l
}

const STRANGERS: [&str; 4] = [PROJECT, "lost-only", "here-only", "nobody"];

#[tokio::test]
async fn files_of_another_project_of_the_same_name_are_set_aside() {
    let l = reregistered().await;
    for id in STRANGERS {
        fill(&l, id);
    }
    // No project's.
    for p in ["builds/x", "objectstore/.cursors.json", "leases/a"] {
        let p = l.data().join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"the server's").unwrap();
    }
    let asked = std::cell::RefCell::new(Vec::new());
    let confirm = |_: &SnapshotFacts, ids: &[String]| {
        asked.replace(ids.to_vec());
        Ok(())
    };
    let r = l.run(|r| {
        r.replace = true;
        r.confirm = &confirm;
    });
    let r = r.await.unwrap();
    let mut want = STRANGERS.map(str::to_string);
    want.sort();
    assert_eq!(*asked.borrow(), want);
    let [aside] = &r.set_aside[..] else {
        panic!("{:?}", r.set_aside)
    };
    assert_eq!(
        aside.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    for id in STRANGERS {
        assert!(all_in(aside, id), "{id}");
        for p in places(id) {
            assert!(!l.data().join(&p).exists(), "{p}");
        }
    }
    for p in ["builds/x", "objectstore/.cursors.json", "leases/a"] {
        assert!(l.data().join(p).exists(), "{p}");
    }
    // The project restored starts from an empty index past the lost one's.
    let control = l.assert_restored();
    let live = l.root(PROJECT);
    assert!(contents(&live).await.is_empty());
    let confirmed = control.confirmed_index_seq(PROJECT).unwrap().unwrap();
    assert!(live_seq(&live).await > confirmed + SEQ_MARGIN);
    restore_files(&l, &control, Opener::Recovery(l.key())).await;
    assert_eq!(contents(&live).await, l.want);
}

/// Anything but the object store of a project whose index is an empty one a crashed run left.
#[tokio::test]
async fn files_beside_an_empty_object_store_are_set_aside_too() {
    let l = reregistered().await;
    drop(ObjectStore::open(l.root(PROJECT)).unwrap());
    let f = l.data().join("hosting").join(PROJECT);
    std::fs::create_dir_all(&f).unwrap();
    let r = l.run(|r| r.replace = true).await.unwrap();
    assert!(!f.exists());
    assert!(r.set_aside[0].join("hosting").join(PROJECT).exists());
    assert!(!r.set_aside[0].join("objectstore").exists());
    l.assert_restored();
}

#[tokio::test]
async fn files_of_the_same_project_stay_and_its_index_goes_on() {
    let l = lost().await;
    l.run(|_| {}).await.unwrap();
    let control = l.assert_restored();
    restore_files(&l, &control, Opener::Recovery(l.key())).await;
    drop(control);
    let live = l.root(PROJECT);
    let store = ObjectStore::open(&live).unwrap();
    store.bump_seq_past(5 * SEQ_MARGIN).await.unwrap();
    drop(store);
    let hosting = l.data().join("hosting").join(PROJECT);
    std::fs::create_dir_all(&hosting).unwrap();
    for _ in 0..2 {
        let r = l.run(|r| r.replace = true).await.unwrap();
        assert_eq!(r.set_aside, [] as [PathBuf; 0]);
        assert_eq!(contents(&live).await, l.want);
        assert!(live_seq(&live).await > 5 * SEQ_MARGIN);
        assert!(hosting.exists());
        l.assert_restored();
    }
}

/// The copy's delete queue is older than the index `restore-files` put here.
#[tokio::test]
async fn slow_tier_objects_the_index_here_names_leave_the_delete_queue() {
    let (u, want, files) = before().await;
    let names = {
        let s = ObjectStore::open(u.root()).unwrap();
        slow::live_names(&s).await.unwrap()
    };
    assert_eq!(names.len(), 1);
    let gone = "0123456789abcdef0123456789abcdef";
    let all = [&names[0].1, gone].map(|object| RemoteDeleteRequest {
        target: &names[0].0,
        object,
        bytes: 1,
        project_id: PROJECT,
        tenant_id: None,
    });
    u.r.control.enqueue_remote_deletes(&all, 0).unwrap();
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    l.run(|_| {}).await.unwrap();
    let control = l.assert_restored();
    restore_files(&l, &control, Opener::Recovery(l.key())).await;
    drop(control);
    l.run(|r| r.replace = true).await.unwrap();
    let control = l.assert_restored();
    let due = control
        .claim_remote_deletes(&names[0].0, now_unix(), 10, 60)
        .unwrap();
    let due: Vec<_> = due.into_iter().map(|d| d.object).collect();
    assert_eq!(due, [gone], "a live object is to be deleted");
}

/// Nothing says whose the files are: nothing is done until the operator says to move them all.
#[tokio::test]
async fn a_store_that_cannot_be_read_or_is_not_there_needs_consent() {
    for old in [Some(&b"rubble"[..]), None] {
        let l = lost().await;
        if let Some(old) = old {
            std::fs::write(l.live(), old).unwrap();
        }
        fill(&l, PROJECT);
        let was = tree(&l.data(), &[]);
        let replace = old.is_some();
        let e = l.run(|r| r.replace = replace).await.unwrap_err();
        assert!(format!("{e:#}").contains("--set-all-aside"), "{e:#}");
        let mut now = tree(&l.data(), &[]);
        now.remove(&Path::new("objectstore").join(NEW_HOST_HOLD))
            .expect("the hold");
        assert!(now == was);
        assert!(!l.host_key().exists());
        let r = l.run(|r| {
            r.replace = replace;
            r.set_all_aside = true;
        });
        let r = r.await.unwrap();
        assert!(all_in(&r.set_aside[0], PROJECT));
        let kept = r.replaced.map(|p| std::fs::read(p).unwrap());
        assert_eq!(kept.as_deref(), old);
        l.assert_restored();
    }
}

/// The store a machine that lost its power leaves is read, and is kept byte for byte.
#[tokio::test]
async fn a_store_left_open_by_a_crash_is_read_from_a_copy() {
    let l = reregistered().await;
    let open = Store::open(&l.live()).unwrap();
    open.record_control_store_sent(4242, "v1").unwrap();
    let torn = l.dir.path().join("torn");
    std::fs::copy(l.live(), &torn).unwrap();
    drop(open);
    std::fs::rename(&torn, l.live()).unwrap();
    let was = std::fs::read(l.live()).unwrap();
    fill(&l, "here-only");
    let r = l.run(|r| r.replace = true).await.unwrap();
    assert!(all_in(&r.set_aside[0], "here-only"));
    assert!(std::fs::read(r.replaced.unwrap()).unwrap() == was);
    l.assert_restored();
}

/// The guide's way to give a project its files back: it numbers the index that returns, too.
#[tokio::test]
async fn files_set_aside_can_be_put_back() {
    let l = lost().await;
    let live = l.root(PROJECT);
    let store = ObjectStore::open(&live).unwrap();
    store.create_bucket("here").await.unwrap();
    drop(store);
    let had = contents(&live).await;
    let r = l.run(|r| r.set_all_aside = true).await.unwrap();
    let aside = r.set_aside[0].join("objectstore").join(PROJECT);
    std::fs::rename(&live, l.dir.path().join("empty")).unwrap();
    std::fs::rename(&aside, &live).unwrap();
    l.run(|r| r.replace = true).await.unwrap();
    assert_eq!(contents(&live).await, had);
    let buckets = ObjectStore::open(&live).unwrap().list_buckets().await;
    assert_eq!(buckets.unwrap().len(), 1);
    let control = l.assert_restored();
    let confirmed = control.confirmed_index_seq(PROJECT).unwrap().unwrap();
    assert!(live_seq(&live).await > confirmed + SEQ_MARGIN);
}

/// A copy from before the project's key was made, and a later one with it. The files here are of
/// the same project, and what they have in the slow tier only that key opens.
#[tokio::test]
async fn a_copy_without_the_key_a_projects_files_need_is_refused() {
    let (u, want, files) = before().await;
    let path = u.work().join("early");
    u.r.control.snapshot_to(&path).unwrap();
    let early = Store::open(&path).unwrap();
    early.delete_project_data_key(PROJECT).unwrap();
    drop(early);
    stamp_snapshot(&path, now_unix()).unwrap();
    let early = u.r.sender.send_control_store(&path).await.unwrap();
    let late = send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let all = l.copies().await;
    let copy = |id: &str| copies::pick(all.clone(), Some(id)).ok();
    l.run(|r| r.copy = copy(&late)).await.unwrap();
    let control = l.assert_restored();
    restore_files(&l, &control, Opener::Recovery(l.key())).await;
    drop(control);
    let was = tree(&l.data(), &[]);

    let e = l.run(|r| {
        r.copy = copy(&early.version_id);
        r.replace = true;
        r.confirm = &|_, _| panic!("asked");
    });
    let e = format!("{:#}", e.await.unwrap_err());
    assert!(
        e.contains(&format!("and the copy doesn't: {PROJECT}.")),
        "{e}"
    );
    assert!(
        e.contains("Choose a copy uploaded later (--version)"),
        "{e}"
    );
    assert!(tree(&l.data(), &[]) == was);

    // As it says: a later copy keeps all.
    let r = l.run(|r| {
        r.copy = copy(&late);
        r.replace = true;
    });
    assert_eq!(r.await.unwrap().set_aside, [] as [PathBuf; 0]);
    assert_eq!(contents(&l.root(PROJECT)).await, l.want);
    l.assert_restored();
    // Or everything goes aside, and the store that is kept has the key.
    let r = l.run(|r| {
        r.copy = copy(&early.version_id);
        r.replace = true;
        r.set_all_aside = true;
    });
    let r = r.await.unwrap();
    let aside = r.set_aside[0].join("objectstore").join(PROJECT);
    assert_eq!(contents(&aside).await, l.want);
    let kept = Store::open(&r.replaced.unwrap()).unwrap();
    let key = kept.recover_project_data_key(PROJECT, &l.key()).unwrap();
    assert!(same(&key.unwrap().key, &l.key));
}

/// A project of which nothing is here has nothing to lose with its key.
#[tokio::test]
async fn a_key_made_since_doesnt_matter_without_files_here() {
    let l = lost().await;
    l.run(|_| {}).await.unwrap();
    std::fs::remove_dir_all(l.root(PROJECT)).unwrap();
    let live = Store::open(&l.live()).unwrap();
    let g = live.project_generation(PROJECT).unwrap().unwrap();
    live.delete_project_data_key(PROJECT).unwrap();
    let host = HostKey::load(&l.host_key()).unwrap();
    let to = l.recovery.to_public();
    live.ensure_project_data_key(PROJECT, &g, &host, &to)
        .unwrap();
    let new = live.pending_project_data_keys().unwrap();
    live.confirm_project_data_keys(&new).unwrap();
    drop(live);
    l.run(|r| r.replace = true).await.unwrap();
    l.assert_restored();
}

/// Directories that are elsewhere: said before the question, and only if something must be moved.
#[tokio::test]
async fn what_no_rename_reaches_is_said_before_the_question() {
    let elsewhere = tempfile::tempdir_in("/dev/shm").unwrap();
    let at = |name: &str| {
        let p = elsewhere.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    };
    let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
    let l = lost().await;
    assert!(!disk::one_filesystem(&l.data(), elsewhere.path()).unwrap());
    link(at("objectstore"), l.data().join("objectstore")).unwrap();
    let asked = |_: &SnapshotFacts, _: &[String]| panic!("asked");
    let e = l.run(|r| r.confirm = &asked).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(
        e.contains("objectstore is on another filesystem than"),
        "{e}"
    );
    assert!(!e.contains("cross-device"), "{e}");
    assert!(l.hold().exists() && !l.live().exists());

    // On the same one a symbolic link does no harm.
    std::fs::remove_file(l.data().join("objectstore")).unwrap();
    let near = l.dir.path().join("near");
    std::fs::create_dir(&near).unwrap();
    link(near, l.data().join("objectstore")).unwrap();
    link(at("hosting"), l.data().join("hosting")).unwrap();
    std::fs::create_dir(at("hosting").join("other")).unwrap();
    let e = l.run(|r| {
        r.set_all_aside = true;
        r.confirm = &asked;
    });
    let e = format!("{:#}", e.await.unwrap_err());
    let other = l.data().join("hosting/other");
    assert!(
        e.contains(&format!("no rename can do it: {}.", other.display())),
        "{e}"
    );
    assert!(other.exists());
    std::fs::rename(&other, elsewhere.path().join("mine")).unwrap();
    l.run(|_| {}).await.unwrap();
    l.assert_restored();
}
