use super::*;

const S: mtimes::Nanos = 1_000_000_000;
const PLENTY: Room = Room { bytes: u64::MAX, inodes: u64::MAX };
const NEED: Room = Room { bytes: 100, inodes: 10 };

fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let (root, ws) = (d.path().join("cc"), d.path().join("ws"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
    (d, root, ws)
}

fn put_target(root: &Path) {
    std::fs::create_dir_all(root.join("target/release")).unwrap();
    std::fs::write(root.join("target/release/app"), "elf").unwrap();
}

#[test]
fn the_flag_needs_the_cmdline_key_and_the_placeholder() {
    assert!(expected("console=ttyS0 jkbase.ccache=1", Some(8)));
    assert!(!expected("jkbase.ccache=1", Some(16)), "vdf is not the placeholder");
    assert!(!expected("jkbase.ccache=1", None), "no vdf");
    assert!(!expected("jkbase.ccache=0", Some(8)));
    assert!(!expected("console=ttyS0", Some(8)));
}

#[test]
fn prepare_records_the_manifest_before_compiling() {
    let (_d, root, ws) = dirs();
    let cc = CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 50 * S).unwrap();
    let on_disk = mtimes::load(&root.join("mtimes")).expect("manifest written by prepare");
    assert_eq!(&on_disk, cc.manifest());
    assert_eq!(on_disk.high_water, 50 * S, "high water = T until the build ends");
    assert!(on_disk.entries.contains_key(b"src/main.rs".as_slice()));
}

#[test]
fn a_target_without_a_readable_manifest_is_cleared() {
    let (_d, root, ws) = dirs();
    put_target(&root);
    CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 50 * S).unwrap();
    assert!(!root.join("target").exists(), "no manifest: target/ cleared");

    put_target(&root);
    std::fs::write(root.join("mtimes"), "garbage").unwrap();
    CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 60 * S).unwrap();
    assert!(!root.join("target").exists(), "garbage manifest: target/ cleared");

    // With a good manifest it stays.
    put_target(&root);
    CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 70 * S).unwrap();
    assert!(root.join("target/release/app").exists());
}

#[test]
fn the_room_guarantee_clears_target_on_bytes_or_inodes() {
    for short in [Room { bytes: 99, inodes: 1000 }, Room { bytes: 1000, inodes: 9 }] {
        let (_d, root, ws) = dirs();
        CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 10 * S).unwrap();
        put_target(&root);
        // Short until target/ is gone.
        let free = |p: &Path| Ok(if p.join("target").exists() { short } else { PLENTY });
        CompileCache::prepare(root.clone(), &ws, NEED, free, 20 * S).unwrap();
        assert!(!root.join("target").exists(), "{short:?}");
    }
    // Still short with target/ gone: the cache is too small, so no cache at all.
    let (_d, root, ws) = dirs();
    let short = Room { bytes: 1, inodes: 1 };
    assert!(CompileCache::prepare(root, &ws, NEED, |_| Ok(short), 10 * S).is_err());
}

#[test]
fn a_different_stamp_clears_target() {
    let (_d, root, ws) = dirs();
    let cc = CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 10 * S).unwrap();
    put_target(&root);
    cc.key("A").unwrap();
    assert!(!root.join("target/release").exists(), "no stamp recorded yet: cleared");
    put_target(&root);
    cc.key("A").unwrap();
    assert!(root.join("target/release/app").exists(), "same stamp: kept");
    cc.key("B").unwrap();
    assert!(!root.join("target/release").exists(), "new stamp: cleared");
    assert!(root.join("target").is_dir());
    assert_eq!(std::fs::read_to_string(root.join("stamp")).unwrap(), "B");
}

#[test]
fn bind_refuses_a_target_dir_that_overlaps_the_cache() {
    let (_d, root, ws) = dirs();
    let mut cc = CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 10 * S).unwrap();
    for bad in [PathBuf::from("rel/target"), root.join("target"), root.clone(), root.parent().unwrap().to_path_buf(), PathBuf::from("/")] {
        assert!(cc.bind("s", &bad).is_err(), "{}", bad.display());
        assert!(cc.bound.is_none());
    }
}
