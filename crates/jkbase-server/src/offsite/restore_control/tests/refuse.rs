//! What must not be restored, or not without being told to; and that nothing was written then.

use super::super::ending::UNTOUCHED;
use super::*;
use jkbase_control::store::Project;
use jkbase_control::store::test_support::put_unknown_table;

/// Another bucket writer's sender, sealing to `to`.
fn forger(l: &Lost, to: &Identity) -> Sender {
    let class = jkbase_s3::StorageClass::Standard;
    let to = vec![to.to_public()];
    Sender::new(l.s3.client(), to, class, l.dir.path().into()).unwrap()
}

/// Upload the file at `path` as a control-store copy.
async fn forge(l: &Lost, to: &Identity, path: &Path) {
    let v = forger(l, to).send_control_store(path).await.unwrap();
    // Newest, though the clock may not have ticked.
    let mut s = l.s3.state();
    let all = s.objects.get_mut(CONTROL_STORE).unwrap();
    all.iter_mut()
        .find(|x| x.id == v.version_id)
        .unwrap()
        .last_modified += 1;
}

pub(super) fn newest(l: &Lost, f: impl FnOnce(&mut Vec<u8>)) {
    let mut s = l.s3.state();
    let last = s.objects.get_mut(CONTROL_STORE).unwrap().last_mut();
    f(last.unwrap().data.as_mut().unwrap());
}

#[tokio::test]
async fn a_wrong_recovery_key() {
    let l = lost().await;
    let e = l.run_with(Identity::generate(), |_| {}).await.unwrap_err();
    assert!(format!("{e:#}").contains("this recovery key"), "{e:#}");
    l.assert_only_held();
}

#[tokio::test]
async fn a_damaged_or_cut_copy_is_an_error_not_a_reason_to_take_an_older_one() {
    let (u, want, files) = before().await;
    send(&u, &u.r.sender, Some(now_unix())).await;
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let mut good = Vec::new();
    newest(&l, |d| good = d.clone());
    let mid = good.len() / 2;
    type Damage<'a> = &'a dyn Fn(&mut Vec<u8>);
    let cases: [Damage<'_>; 5] = [
        &|d| d[mid] ^= 1,
        &|d| d.truncate(mid),
        &|d| {
            d.pop();
        },
        &|d| d.clear(),
        &|d| d.push(0),
    ];
    for (i, damage) in cases.iter().enumerate() {
        newest(&l, |d| {
            *d = good.clone();
            damage(d);
        });
        let e = l.refused(|_| {}).await;
        assert!(e.contains("can't be fetched whole and opened"), "{i}: {e}");
        assert!(!e.contains("disk"), "{i}: {e}");
    }
    newest(&l, |d| *d = good);
    l.run(|_| {}).await.unwrap();
}

#[tokio::test]
async fn a_copy_sealed_for_others_or_of_something_else() {
    let l = lost().await;
    let file = l.dir.path().join("file");
    std::fs::write(&file, b"words").unwrap();
    forge(&l, &Identity::generate(), &file).await;
    let e = l.refused(|_| {}).await;
    assert!(e.contains("this recovery key"), "{e}");

    // To the right key, as anyone with its public half can: some text.
    forge(&l, &l.recovery, &file).await;
    let e = l.refused(|r| r.accept_age = true).await;
    assert!(e.contains("not a usable control store"), "{e}");
}

#[tokio::test]
async fn an_object_stores_index_is_no_control_store() {
    let l = lost().await;
    let root = l.dir.path().join("root");
    drop(ObjectStore::open(&root).unwrap());
    forge(&l, &l.recovery, &ObjectStore::index_path(&root)).await;
    let e = l.refused(|r| r.accept_age = true).await;
    assert!(e.contains("not a control store"), "{e}");
}

/// As a server that was gone back to makes it: neither this one nor its maker knows the table.
#[tokio::test]
async fn a_copy_with_a_table_of_a_newer_server() {
    let (u, want, files) = before().await;
    put_unknown_table(&u.r.control, "from_the_future");
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    for all in [false, true] {
        let e = l.refused(|r| (r.accept_age, r.set_all_aside) = (all, all));
        let e = e.await;
        assert!(e.contains("\"from_the_future\""), "{e}");
        assert!(e.contains("use a newer one"), "{e}");
    }
}

#[tokio::test]
async fn an_old_copy_uploaded_again_and_one_without_a_date() {
    for taken in [Some(now_unix() - 40 * 86_400), None] {
        let (u, want, files) = before().await;
        send(&u, &u.r.sender, taken).await;
        let l = lose(u, want, files);
        let e = l.refused(|_| {}).await;
        assert!(e.contains("may be an old one uploaded again"), "{e}");
        assert!(e.contains("--accept-age"), "{e}");
        l.run(|r| r.accept_age = true).await.unwrap();
        l.assert_restored();
    }
}

#[test]
fn a_copys_date_may_be_a_day_off_its_upload() {
    let facts = |t| SnapshotFacts {
        taken_unix: Some(t),
        projects: 0,
        tenants: 0,
        data_keys: 0,
        unknown_to_maker: 0,
    };
    let up = 1_800_000_000;
    for ok in [up, up - MAX_AGE_GAP, up + MAX_AGE_GAP] {
        check_age(&facts(ok), up).unwrap();
    }
    for bad in [0, up - MAX_AGE_GAP - 1, up + MAX_AGE_GAP + 1, u64::MAX] {
        check_age(&facts(bad), up).unwrap_err();
    }
}

#[tokio::test]
async fn a_project_id_that_is_a_path() {
    let (u, want, files) = before().await;
    let p = Project {
        id: "../../escaped".into(),
        ..u.r.control.get_project(PROJECT).unwrap().unwrap()
    };
    u.r.control.create_project(&p).unwrap();
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let e = l.refused(|_| {}).await;
    assert!(e.contains("is no project id"), "{e}");
}

/// One project's wrapping put on another's row: every other key opens.
#[tokio::test]
async fn a_data_key_that_does_not_open() {
    let (u, want, files) = before().await;
    let other = Project {
        id: "other".into(),
        ..u.r.control.get_project(PROJECT).unwrap().unwrap()
    };
    u.r.control.create_project(&other).unwrap();
    let g = u.r.control.project_generation("other").unwrap().unwrap();
    let (host, not_recovery) = (&u.r.keys.host_key, Identity::generate().to_public());
    u.r.control
        .ensure_project_data_key("other", &g, host, &not_recovery)
        .unwrap();
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let e = l.refused(|_| {}).await;
    assert!(e.contains("1 of 2 data keys"), "{e}");
    assert!(e.contains("data key for other"), "{e}");
}

/// The keys are checked again as the server will read them: under the key in the file.
#[tokio::test]
async fn a_host_key_file_that_is_not_the_key_used() {
    let l = lost().await;
    let swap = |s| {
        if s == Step::Moved {
            std::fs::remove_file(l.host_key())?;
            HostKey::create_file(&l.host_key())?;
        }
        Ok(())
    };
    let e = l.run(|r| r.after = &swap).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(e.contains("under this machine's host key"), "{e}");
    assert!(!l.live().exists() && l.hold().exists());
}

#[tokio::test]
async fn a_host_key_file_others_can_read() {
    use std::os::unix::fs::PermissionsExt;
    let l = lost().await;
    HostKey::create_file(&l.host_key()).unwrap();
    let was = std::fs::read(l.host_key()).unwrap();
    let mode = |m| std::fs::set_permissions(l.host_key(), std::fs::Permissions::from_mode(m));
    mode(0o444).unwrap();
    let e = format!("{:#}", l.run(|_| {}).await.unwrap_err());
    assert!(e.contains("host key"), "{e}");
    assert!(!l.live().exists());
    mode(0o400).unwrap();
    let r = l.run(|_| {}).await.unwrap();
    assert!(!r.host_key_made);
    assert_eq!(std::fs::read(l.host_key()).unwrap(), was);
}

#[tokio::test]
async fn a_control_store_that_is_there_or_in_use() {
    let l = lost().await;
    let running = Store::open(&l.live()).unwrap();
    running.record_control_store_sent(4242, "v1").unwrap();
    let e = format!("{:#}", l.run(|_| {}).await.unwrap_err());
    assert!(e.contains("--replace"), "{e}");
    let e = format!("{:#}", l.run(|r| r.replace = true).await.unwrap_err());
    assert!(e.contains("still running"), "{e}");
    assert_eq!(running.control_store_sent_unix().unwrap(), Some(4242));
    drop(running);
    // It may be a machine that lost nothing.
    assert!(!l.host_key().exists() && !l.hold().exists());
    let r = l.run(|r| r.replace = true).await.unwrap();
    l.assert_restored();
    let kept = Store::open(&r.replaced.unwrap()).unwrap();
    assert_eq!(kept.control_store_sent_unix().unwrap(), Some(4242));
}

/// A damaged one is what this may be for.
#[tokio::test]
async fn a_damaged_control_store_is_replaced_and_kept() {
    let l = lost().await;
    std::fs::write(l.live(), b"rubble").unwrap();
    let e = format!("{:#}", l.run(|r| r.replace = true).await.unwrap_err());
    assert!(e.contains("--set-all-aside"), "{e}");
    let r = l.run(|r| {
        r.replace = true;
        r.set_all_aside = true;
    });
    let r = r.await.unwrap();
    l.assert_restored();
    assert_eq!(std::fs::read(r.replaced.unwrap()).unwrap(), b"rubble");
}

/// A header whose size of a region is nonsense, which has no checksum, breaks redb's reader.
#[tokio::test]
async fn a_forged_database_that_breaks_its_reader() {
    let l = lost().await;
    let file = l.dir.path().join("file");
    Store::open(&file).unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[20..24].copy_from_slice(&[0; 4]);
    std::fs::write(&file, bytes).unwrap();
    forge(&l, &l.recovery, &file).await;
    let e = l.refused(|r| r.accept_age = true).await;
    assert!(e.contains("not a usable control store"), "{e}");
}

/// The server, started while the copy was fetched, made itself an empty store.
#[tokio::test]
async fn a_control_store_that_appears_meanwhile() {
    let l = lost().await;
    let appear = |s| {
        if s == Step::Kept {
            Store::open(&l.live())?.record_control_store_sent(4242, "v1")?;
        }
        Ok(())
    };
    let e = l.run(|r| r.after = &appear).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(e.contains("started meanwhile?"), "{e}");
    assert!(
        e.contains("Nothing is restored. A control store that this run didn't make"),
        "{e}"
    );
    assert!(e.contains("Next: stop the server and its sockets"), "{e}");
    assert!(
        !e.contains("has no control store") && !e.contains("in place"),
        "{e}"
    );
    let live = Store::open(&l.live()).unwrap();
    assert_eq!(live.control_store_sent_unix().unwrap(), Some(4242));
}

#[tokio::test]
async fn a_second_run_at_the_same_time() {
    let l = lost().await;
    let dir = File::open(l.data()).unwrap();
    dir.lock().unwrap();
    let e = format!("{:#}", l.run(|_| {}).await.unwrap_err());
    assert!(e.contains("another restore-control"), "{e}");
    // The other one's doings aren't this one's to tell.
    assert!(e.ends_with(&format!("\n{UNTOUCHED}")), "{e}");
    l.assert_untouched();
}

#[tokio::test]
async fn a_full_disk_and_a_copy_too_large_for_it() {
    let l = lost().await;
    let free = |bytes| {
        move |_: &Path| {
            Ok(Free {
                bytes,
                files: None,
                block: 4096,
            })
        }
    };
    let full = free(SPARE_BYTES);
    let e = l.refused(|r| r.disk = &full).await;
    assert!(e.contains("bytes free"), "{e}");
    let sealed = l.copies().await[0].size;
    // Room for it sealed, twice, but not for what it opens to.
    let tight = free(SPARE_BYTES + 2 * on_disk(sealed, 4096));
    let e = l.refused(|r| r.disk = &tight).await;
    assert!(e.contains("too large for the free space"), "{e}");
}

#[tokio::test]
async fn an_operator_who_says_no() {
    let l = lost().await;
    let asked = std::cell::Cell::new(None);
    let no = |f: &SnapshotFacts, _: &[String]| {
        asked.set(Some(f.projects));
        anyhow::bail!("no")
    };
    l.refused(|r| r.confirm = &no).await;
    assert_eq!(asked.get(), Some(1));
}

/// What else is filed under the name's prefix isn't a copy, and a delete marker hides none.
#[tokio::test]
async fn strangers_names_and_delete_markers_are_not_copies() {
    let l = lost().await;
    let was = l.copies().await;
    {
        let mut s = l.s3.state();
        s.page = 1;
        s.put("control-store-2", vec![1; 9], now_unix() + 50);
        s.put("control-store/x", vec![1; 9], now_unix() + 50);
        s.delete_marker(CONTROL_STORE);
        for i in 0..50 {
            s.put(&format!("control-store/{i}"), vec![1], now_unix() + 50);
        }
        s.lists = 0;
    }
    assert_eq!(l.copies().await, was);
    // One name a page: not a walk through all of them.
    let lists = l.s3.state().lists;
    assert!(lists < 10, "{lists} pages");
    l.run(|_| {}).await.unwrap();
}

#[test]
fn a_version_named_wrong_or_in_both_buckets() {
    let copy = |id: &str, schedule| ControlCopy {
        version_id: id.into(),
        size: 1,
        uploaded_unix: 1,
        schedule,
    };
    let all = || {
        vec![
            copy("null", CopySchedule::Hourly),
            copy("null", CopySchedule::Nightly),
        ]
    };
    copies::pick(Vec::new(), None).unwrap_err();
    copies::pick(all(), Some("nul")).unwrap_err();
    let e = copies::pick(all(), Some("null")).unwrap_err();
    assert!(e.to_string().contains("--nightly-only"), "{e}");
}

/// A bind mount is the same device and lets no rename across. Mounting one takes rights that a
/// test has only as root of a user namespace of its own, which not every machine allows.
#[test]
#[ignore = "needs unprivileged user namespaces (unshare -Urm)"]
fn a_bind_mount_is_another_filesystem() {
    const DIR: &str = "JKBASE_TEST_BIND_MOUNT_DIR";
    if let Some(dir) = std::env::var_os(DIR) {
        let data = Path::new(&dir);
        let (elsewhere, mounted) = (data.join("elsewhere"), data.join("objectstore"));
        assert!(disk::one_filesystem(data, &mounted).unwrap());
        let mut mount = std::process::Command::new("mount");
        let done = mount.arg("--bind").args([&elsewhere, &mounted]).status();
        assert!(done.unwrap().success());
        assert!(!disk::one_filesystem(data, &mounted).unwrap());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for d in ["elsewhere", "objectstore"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    let name = "offsite::restore_control::tests::refuse::a_bind_mount_is_another_filesystem";
    let ran = std::process::Command::new("unshare")
        .arg("-Urm")
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", name])
        .env(DIR, dir.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(ran.status.success() && said.contains("1 passed"), "{ran:?}");
}
