//! What is refused, having changed nothing.

use super::super::super::restore::room::SPARE_BYTES;
use super::*;
use jkbase_backup::names::OBJECTS;

const NEWEST: [&str; 3] = ["--project", P, "--newest"];
const REPLACE: [&str; 5] = ["--project", P, "--newest", "--replace", "--yes"];

/// The object with the image `copy` names.
fn object(copy: &BackupCopy) -> String {
    format!("{OBJECTS}{}", copy.main.as_ref().unwrap().file_id)
}

/// Never silently an older one instead; and the others go on.
#[tokio::test]
async fn a_copy_gone_or_damaged_at_the_provider() {
    let o = old().await;
    o.copy(P, 1).await;
    let (newest, _) = o.copy(P, 2).await;
    let (_, other) = o.copy(OTHER, 3).await;
    let l = o.lose();
    let name = object(&newest);
    if let Some(d) = &mut l.s3.state().only_version(&name).data {
        let half = d.len() / 2;
        d[half] ^= 1;
    }
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("the copy's disk image: damaged"), "{e}");
    l.s3.state().objects.remove(&name);
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("gone from the backup bucket"), "{e}");
    assert!(
        e.starts_with("\nNo disk was placed for project shop"),
        "{e}"
    );
    let r = l.run(&["--all"]).await;
    assert_eq!(r.code, 1);
    let failed = format!("no disk was placed for 1 of 2 projects: {P}.");
    assert!(r.err.contains(&failed), "{}", r.err);
    l.assert_placed(OTHER, &other, &l.copies(OTHER)[0]);
    assert!(!l.disk(P).exists());
}

/// A disk goes to no other project, not even the same owner's of the same name, whatever opens it.
#[tokio::test]
async fn a_deleted_projects_disk() {
    for tenant in ["tenant", "tenant-new"] {
        let (l, ..) = lost().await;
        let record = l.copies(P)[0].record.name.clone();
        {
            let control = l.control();
            let mut p = control.get_project(P).unwrap().unwrap();
            control.delete_project(P).unwrap();
            (p.tenant_id, p.generation) = (Some(tenant.into()), None);
            control.create_project(&p).unwrap();
        }
        let e = l.refused(&NEWEST).await;
        assert!(e.contains("has no copy of shop's disk"), "{e}");
        let key = l.at("recovery.key");
        let named = ["--project", P, "--record", &record];
        let more = ["--recovery-key-file", key.to_str().unwrap(), "--accept-bad"];
        for more in [&[][..], &more] {
            let e = l.refused(&[&named[..], more].concat()).await;
            assert!(e.contains("goes to no other project"), "{e}");
        }
        let said = l.done(&["--project", P]).await;
        assert!(said.contains(": always refused\n"), "{said}");
        l.done(&["--all"]).await;
        assert!(!l.disk(P).exists() && l.disk(OTHER).exists());
        // By its record, but for a project it isn't of.
        let e = l
            .refused(&[
                "--project",
                OTHER,
                "--record",
                &record,
                "--replace",
                "--yes",
            ])
            .await;
        assert!(e.contains("has no disk copy"), "{e}");
    }
}

#[tokio::test]
async fn a_disk_that_does_not_fit() {
    let (l, p, _) = lost().await;
    l.sleep(P);
    let main = l.copies(P)[0].main.clone().unwrap();
    // Room for one, at its full size though a third of it is a hole; not for two.
    let one = SPARE_BYTES + SIZE + main.sealed_size + 16 * 1024;
    FREE.set(Some(one));
    let was = l.files();
    let r = l.run(&["--all"]).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no room for all 2 disks"), "{}", r.err);
    assert!(l.files() == was);
    FREE.set(Some(SPARE_BYTES + SIZE));
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("bytes free, there are"), "{e}");
    assert!(l.remembers(P));
    FREE.set(Some(one));
    l.done(&NEWEST).await;
    l.assert_placed(P, &p, &l.copies(P)[0]);
    FREE.set(None);
}

/// Stopping the server leaves VMs running: one that writes to a disk nobody sees any more would
/// lose all it writes.
#[tokio::test]
async fn a_disk_in_use() {
    let (l, p, _) = lost().await;
    let busy = || LOOPS.set(vec!["/dev/loop7".into()]);
    // A deleted disk may still be a running VM's.
    busy();
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("in use (/dev/loop7)"), "{e}");
    l.make_disk(P, b"the one in use");
    l.sleep(P);
    let e = l.refused(&REPLACE).await;
    assert!(e.contains("in use (/dev/loop7)"), "{e}");
    // It came into use while the copy was fetched.
    LOOPS.take();
    let was = l.files();
    let fetched = Box::new(move |s| {
        assert_eq!(s, Step::Fetched);
        busy();
        Ok(())
    });
    let r = l.run_after(&REPLACE, &Interrupt::default(), fetched).await;
    assert!(r.err.contains("in use (/dev/loop7)"), "{}", r.err);
    assert!(r.code == 1 && l.files() == was && l.remembers(P));
    LOOPS.take();
    l.done(&REPLACE).await;
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

/// The server would rename a disk of the old name, or delete it once there is an `.img`.
#[tokio::test]
async fn a_disk_under_its_name_of_old_and_what_is_no_disk() {
    let (l, ..) = lost().await;
    let legacy = l.disk(P).with_extension("ext4");
    std::fs::create_dir(l.data().join("data-disks")).unwrap();
    std::fs::write(&legacy, b"an old disk").unwrap();
    for args in [&NEWEST[..], &REPLACE] {
        let e = l.refused(args).await;
        assert!(e.contains("start the server once"), "{e}");
    }
    let said = l.done(&["--all"]).await;
    assert!(
        said.contains("Project shop: passed over, it has a disk here"),
        "{said}"
    );
    l.make_disk(P, b"a new one");
    let e = l.refused(&REPLACE).await;
    assert!(e.contains("start the server once"), "{e}");

    std::fs::remove_file(&legacy).unwrap();
    std::fs::remove_file(l.disk(P)).unwrap();
    std::os::unix::fs::symlink("/dev/null", l.disk(P)).unwrap();
    for args in [&NEWEST[..], &REPLACE] {
        let e = l.refused(args).await;
        assert!(e.contains("is no file"), "{e}");
    }
}

#[tokio::test]
async fn a_server_that_runs() {
    let (l, ..) = lost().await;
    let running = l.control();
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("Stop it first"), "{e}");
    drop(running);
}

#[tokio::test]
async fn options_that_do_not_go_together() {
    let (l, ..) = lost().await;
    let bad: [&[&str]; 9] = [
        &["--newest"],
        &["--record", "r"],
        &["--all", "--project", P],
        &["--all", "--replace"],
        &["--all", "--yes"],
        &["--project", P, "--newest", "--record", "r"],
        &["--project", P, "--newest", "--accept-bad"],
        &["--project", P, "--newest", "--yes"],
        &["--project", P, "--replace"],
    ];
    for args in bad {
        let r = l.run(args).await;
        assert!(r.code != 0 && r.out.is_empty(), "{args:?}: {}", r.err);
    }
    assert!(l.files().is_empty());
}

/// What the provider says goes no further than its code.
#[tokio::test]
async fn a_providers_own_words() {
    let (l, ..) = lost().await;
    private(
        &l.at("n.env"),
        &format!("AWS_ACCESS_KEY_ID=WRONG\nAWS_SECRET_ACCESS_KEY={SECRET}\n"),
    );
    l.s3.state().refuse_gets = true;
    let e = l.refused(&NEWEST).await;
    assert!(e.contains("the provider answered 403 Forbidden"), "{e}");
}
