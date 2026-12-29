//! Disks put in place: back where one was lost, and in the place of one that is here.

use super::*;

#[tokio::test]
async fn every_lost_disk_is_back() {
    let (l, p, other) = lost().await;
    l.sleep(P);
    let said = l.done(&[]).await;
    for id in [P, OTHER] {
        let line = format!("Project {id}: LOST its disk; a copy was taken ");
        assert!(said.contains(&line), "{said}");
    }
    let said = l.done(&["--all"]).await;
    l.assert_placed(P, &p, &l.copies(P)[0]);
    l.assert_placed(OTHER, &other, &l.copies(OTHER)[0]);
    // Resumed on another disk, the guest would write what it remembers of the old one over it.
    assert!(!l.remembers(P));
    let place = format!("Project {P}: its disk is in place, {SIZE} bytes.\n  The copy was taken ");
    assert!(said.contains(&place), "{said}");
    assert!(said.contains("ago (not checked).\n"), "{said}");
    assert!(
        said.contains(&format!("\nIn place: {OTHER}, {P}.\n")),
        "{said}"
    );

    // Once more: nothing is fetched, which a provider that has nothing shows.
    l.s3.state().objects.clear();
    let was = l.files();
    let said = l.done(&["--all"]).await;
    let passed = format!("Project {P}: passed over, its disk is back already, from a copy taken ");
    assert!(said.contains(&passed), "{said}");
    assert!(l.files() == was);
}

/// By the project, its copy opened with the recovery key; the other is left alone.
#[tokio::test]
async fn one_project_alone() {
    let (l, _, other) = lost().await;
    let key = l.at("recovery.key");
    let key = ["--recovery-key-file", key.to_str().unwrap()];
    let one = ["--project", OTHER, "--newest"];
    l.done(&[&one[..], &key[..]].concat()).await;
    l.assert_placed(OTHER, &other, &l.copies(OTHER)[0]);
    assert!(!l.disk(P).exists());
    assert!(!l.data().join("disk-restore").join(P).exists());
    // The loops were asked about its disk, before the fetch and after.
    assert_eq!(ASKED.take(), [l.disk(OTHER), l.disk(OTHER)]);
}

#[tokio::test]
async fn nothing_to_restore() {
    let l = old().await.lose();
    for args in [&[][..], &["--all"]] {
        let said = l.done(args).await;
        assert!(
            said.contains("its backups are on, but no copy was taken yet"),
            "{said}"
        );
        assert!(
            said.contains("No project without a disk is known to have a copy"),
            "{said}"
        );
    }
    let said = l.done(&["--project", P]).await;
    assert!(said.starts_with("No copies of a disk of project"), "{said}");
    assert!(said.ends_with("It has no disk here.\n"), "{said}");
    let e = l.refused(&["--project", P, "--newest"]).await;
    assert!(e.contains("has no copy of shop's disk"), "{e}");
    let e = l.refused(&["--project", "nobody", "--newest"]).await;
    assert!(e.contains("no project nobody"), "{e}");
    assert!(l.files().is_empty());
}

/// The same copy again: what the app wrote since stays, unless it is to be replaced.
#[tokio::test]
async fn the_same_copy_twice() {
    let (l, p, _) = lost().await;
    let copy = l.copies(P).remove(0);
    let one = ["--project", P, "--record", &copy.record.name];
    l.done(&one).await;
    let f = File::options().write(true).open(l.disk(P)).unwrap();
    f.write_all_at(b"written since", 0).unwrap();
    let since = std::fs::read(l.disk(P)).unwrap();
    let objects = std::mem::take(&mut l.s3.state().objects);
    let said = l.done(&one).await;
    assert!(said.contains("this copy is already its disk"), "{said}");
    l.assert_placed(P, &since, &copy);
    assert!(l.kept(P).is_empty());

    l.s3.state().objects = objects;
    let said = l.done(&[&one[..], &["--replace", "--yes"]].concat()).await;
    l.assert_placed(P, &p, &copy);
    assert!(l.kept(P) == [since], "{said}");
}

/// A disk that is here is passed over by --all, refused without --replace, and kept with it.
#[tokio::test]
async fn a_disk_that_is_here() {
    let (l, p, other) = lost().await;
    l.make_disk(P, b"the one in use");
    l.sleep(P);
    let said = l.done(&["--all"]).await;
    let passed = format!("Project {P}: passed over, it has a disk here.");
    assert!(said.contains(&passed), "{said}");
    l.assert_placed(OTHER, &other, &l.copies(OTHER)[0]);

    let one = ["--project", P, "--newest"];
    let e = l.refused(&one).await;
    assert!(e.contains("add --replace"), "{e}");
    let replace = [&one[..], &["--replace"]].concat();
    let e = l.refused(&replace).await;
    assert!(e.contains("Add --yes"), "{e}");
    let was = l.files();
    let stop = Interrupt::default();
    let r = l.typed(&replace, Some("other\n"), &stop).await;
    assert!(r.err.contains("that is not the project's id"), "{}", r.err);
    assert!(r.code == 1 && l.files() == was);
    assert!(l.remembers(P));

    let r = l.typed(&replace, Some("shop\n"), &stop).await;
    assert_eq!(r.code, 0, "{}", r.err);
    l.assert_placed(P, &p, &l.copies(P)[0]);
    assert!(l.kept(P) == [b"the one in use"]);
    assert!(!l.remembers(P));
    let kept = l.places(P).kept().unwrap().remove(0);
    let line = format!("A disk it had before is kept: {}.", kept.display());
    assert!(r.out.contains(&line), "{}", r.out);
    // In the same second again: neither is lost.
    l.done(&[&replace[..], &["--yes"]].concat()).await;
    assert_eq!(l.kept(P).len(), 2);
    assert!(l.kept(P).contains(&b"the one in use".to_vec()) && l.kept(P).contains(&p));
}
