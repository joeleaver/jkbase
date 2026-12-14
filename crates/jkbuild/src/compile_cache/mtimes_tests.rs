use super::*;
use std::os::unix::fs::MetadataExt;

const S: Nanos = SEC;

fn mtime(p: &Path) -> Nanos {
    let m = std::fs::symlink_metadata(p).unwrap();
    m.mtime() as Nanos * S + m.mtime_nsec() as Nanos
}

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn the_build_time_is_after_every_earlier_build_even_if_the_clock_went_back() {
    assert_eq!(build_time(100 * S, 10 * S), 100 * S);
    assert_eq!(build_time(5 * S, 10 * S), 11 * S, "clock behind the high water");
    assert_eq!(build_time(0, 0), S);
}

fn file(hash: u8, mtime: Nanos) -> Entry {
    Entry { kind: Kind::File, hash: [hash; 32], mtime }
}

#[test]
fn assign_keeps_an_unchanged_hash_and_moves_a_changed_one_to_t() {
    let e = file(1, 7 * S);
    assert_eq!(assign(Some(&e), Kind::File, &[1; 32], 20 * S), e);
    assert_eq!(assign(Some(&e), Kind::File, &[2; 32], 20 * S), file(2, 20 * S));
    assert_eq!(assign(None, Kind::File, &[1; 32], 20 * S), file(1, 20 * S));
    // A file that became a directory with a colliding hash is still new.
    assert_eq!(assign(Some(&e), Kind::Dir, &[1; 32], 20 * S).mtime, 20 * S);
    // A recorded time later than T (a tampered manifest) is never kept.
    assert_eq!(assign(Some(&file(1, 99 * S)), Kind::File, &[1; 32], 20 * S).mtime, 20 * S);
}

#[test]
fn the_manifest_round_trips_and_garbage_reads_none() {
    let mut m = Manifest { high_water: 42 * S, entries: HashMap::new() };
    m.entries.insert(b"src/main.rs".to_vec(), file(9, 3 * S + 5));
    m.entries.insert(vec![0xff, b' ', b'\n'], Entry { kind: Kind::Dir, hash: [0; 32], mtime: -1 });
    m.entries.insert(b"l".to_vec(), Entry { kind: Kind::Link, hash: [4; 32], mtime: 0 });
    assert_eq!(Manifest::parse(m.render().as_bytes()), Some(m));
    let h = "00".repeat(32);
    for bad in [
        String::new(),
        "nope\nhw 1\n".into(),
        "jkbuild-mtimes-v1\nhw x\n".into(),
        "jkbuild-mtimes-v1\nhw 1\nf zz 1 61\n".into(),
        format!("jkbuild-mtimes-v1\nhw 1\nf {h} 1 61 extra\n"),
        format!("jkbuild-mtimes-v1\nhw 1\nx {h} 1 61\n"),
        format!("jkbuild-mtimes-v1\nhw 1\nf {h} 1 61\nd {h} 2 61\n"),
    ] {
        assert_eq!(Manifest::parse(bad.as_bytes()), None, "{bad:?}");
    }
}

/// The property cargo needs, over three builds: an unchanged file keeps an mtime no later than
/// the build that first saw it; a changed or new one is later than everything an earlier build
/// wrote; a deletion moves its directory.
#[test]
fn normalize_across_builds() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    write(root, "Cargo.toml", "[package]");
    write(root, "src/main.rs", "fn main() {}");
    write(root, "src/util.rs", "pub fn u() {}");
    write(root, "assets/a.txt", "a");

    let t1 = 1_000 * S;
    let m1 = normalize(root, &Manifest::default(), t1).unwrap();
    for rel in ["Cargo.toml", "src/main.rs", "src/util.rs", "assets/a.txt", "src", "assets", ""] {
        assert_eq!(mtime(&root.join(rel)), t1, "{rel}");
    }
    // Outputs of build 1 are written after T1.
    let outputs_1 = t1 + 30 * S;

    // Build 2: a fresh copy (new mtimes), main.rs changed, util.rs unchanged, a.txt deleted.
    let ws2 = tempfile::tempdir().unwrap();
    let root2 = ws2.path();
    write(root2, "Cargo.toml", "[package]");
    write(root2, "src/main.rs", "fn main() { changed() }");
    write(root2, "src/util.rs", "pub fn u() {}");
    std::fs::create_dir_all(root2.join("assets")).unwrap();
    let t2 = build_time(2_000 * S, m1.high_water);
    let m2 = normalize(root2, &m1, t2).unwrap();
    assert_eq!(mtime(&root2.join("Cargo.toml")), t1);
    assert_eq!(mtime(&root2.join("src/util.rs")), t1);
    assert!(mtime(&root2.join("src/util.rs")) <= outputs_1, "unchanged stays fresh");
    assert_eq!(mtime(&root2.join("src/main.rs")), t2);
    assert!(mtime(&root2.join("src/main.rs")) > outputs_1, "changed is newer than old outputs");
    assert_eq!(mtime(&root2.join("src")), t1, "same entry names");
    assert_eq!(mtime(&root2.join("assets")), t2, "a deletion moves the directory");
    assert!(!m2.entries.contains_key(b"assets/a.txt".as_slice()), "gone from the manifest");

    // Build 3 with the clock BEHIND build 2: the changed file still lands after build 2's T.
    let ws3 = tempfile::tempdir().unwrap();
    let root3 = ws3.path();
    write(root3, "Cargo.toml", "[package]");
    write(root3, "src/main.rs", "fn main() { changed_again() }");
    write(root3, "src/util.rs", "pub fn u() {}");
    let m2_end = Manifest { high_water: t2 + 60 * S, ..m2 };
    let t3 = build_time(1_500 * S, m2_end.high_water);
    normalize(root3, &m2_end, t3).unwrap();
    assert!(mtime(&root3.join("src/main.rs")) > t2 + 60 * S);
    assert_eq!(mtime(&root3.join("src/util.rs")), t1);
}

#[test]
fn a_reverted_file_is_new_again_not_its_old_time() {
    // v1 at T1, v2 at T2, back to v1 at T3: the manifest only knows v2, so v1 gets T3 (the
    // outputs on the cache were last built from v2).
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    write(root, "f.rs", "v1");
    let m1 = normalize(root, &Manifest::default(), 10 * S).unwrap();
    write(root, "f.rs", "v2");
    let m2 = normalize(root, &m1, 20 * S).unwrap();
    write(root, "f.rs", "v1");
    normalize(root, &m2, 30 * S).unwrap();
    assert_eq!(mtime(&root.join("f.rs")), 30 * S);
}

#[test]
fn symlinks_are_recorded_not_touched_and_a_retarget_moves_everything() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    write(root, "real.rs", "x");
    write(root, "other.rs", "y");
    std::os::unix::fs::symlink("real.rs", root.join("link.rs")).unwrap();
    let before = mtime(&root.join("link.rs"));
    let m1 = normalize(root, &Manifest::default(), 10 * S).unwrap();
    assert_eq!(mtime(&root.join("link.rs")), before, "a link's own mtime is left alone");
    assert_eq!(m1.entries[b"link.rs".as_slice()].kind, Kind::Link);
    assert_eq!(mtime(&root.join("real.rs")), 10 * S);

    // Same link, same content: everything keeps its time.
    let m2 = normalize(root, &m1, 20 * S).unwrap();
    assert_eq!(mtime(&root.join("real.rs")), 10 * S);

    // Retargeted with no file changed: every path is new.
    std::fs::remove_file(root.join("link.rs")).unwrap();
    std::os::unix::fs::symlink("other.rs", root.join("link.rs")).unwrap();
    normalize(root, &m2, 30 * S).unwrap();
    for rel in ["real.rs", "other.rs", ""] {
        assert_eq!(mtime(&root.join(rel)), 30 * S, "{rel}");
    }
}

#[test]
fn a_mode_change_is_a_change() {
    use std::os::unix::fs::PermissionsExt;
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    write(root, "build.sh", "echo");
    let m1 = normalize(root, &Manifest::default(), 10 * S).unwrap();
    std::fs::set_permissions(root.join("build.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    normalize(root, &m1, 20 * S).unwrap();
    assert_eq!(mtime(&root.join("build.sh")), 20 * S);
}

#[test]
fn store_and_load() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("mtimes");
    assert_eq!(load(&p), None);
    let mut m = Manifest { high_water: 5, entries: HashMap::new() };
    m.entries.insert(b"a".to_vec(), file(3, 4));
    store(&p, &m).unwrap();
    assert_eq!(load(&p), Some(m));
    std::fs::write(&p, "garbage").unwrap();
    assert_eq!(load(&p), None);
}
