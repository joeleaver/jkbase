//! Collection writes bounded by the target's collection allowance: a tenant-built tarball that
//! expands past it, a precompiled module that grows past it, and the untarred tree moved (not
//! copied) into the staged deployment.

use super::*;
use crate::build_orchestrator::collect::precompile_function;
use crate::build_orchestrator::host_writes::{BLOCK, WriteLimit};
use std::io::Read as _;

/// A `.tar.gz` of `files` (path, size in zero bytes): a few KiB however large they are.
fn tar_gz_of(files: &[(&str, usize)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let mut tar = tar::Builder::new(gz);
    for (path, size) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(*size as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, path, std::io::repeat(0).take(*size as u64))
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// Bytes the regular files under `dir` hold.
fn tree_bytes(dir: &Path) -> u64 {
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let m = e.metadata().unwrap();
        n += if m.is_dir() {
            tree_bytes(&e.path())
        } else {
            m.len()
        };
    }
    n
}

#[test]
fn a_tarball_that_expands_past_the_limit_is_refused_before_it_is_written() {
    let dir = scratch_dir("jkb-bomb");
    std::fs::create_dir_all(&dir).unwrap();
    // 64 MiB of zeros in a few KiB of gzip.
    let bomb = tar_gz_of(&[("small.txt", 10), ("big.bin", 64 << 20)]);
    assert!(bomb.len() < 1 << 20);
    let mut limit = WriteLimit::new(1 << 20);
    let e = unpack_tar_gz_limited(&bomb[..], &dir, &mut limit).unwrap_err();
    assert!(format!("{e:#}").contains("past its"), "{e:#}");
    assert!(
        !dir.join("big.bin").exists(),
        "refused before a byte of it was written"
    );
    assert!(tree_bytes(&dir) <= 1 << 20);
    assert_eq!(limit.charged(), BLOCK, "only the small file was charged");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_entry_costs_at_least_a_block() {
    let dir = scratch_dir("jkb-many");
    std::fs::create_dir_all(&dir).unwrap();
    let names: Vec<String> = (0..64).map(|i| format!("f{i}")).collect();
    let files: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), 0)).collect();
    let mut limit = WriteLimit::new(32 * BLOCK);
    assert!(unpack_tar_gz_limited(&tar_gz_of(&files)[..], &dir, &mut limit).is_err());
    let mut limit = WriteLimit::new(64 * BLOCK);
    unpack_tar_gz_limited(&tar_gz_of(&files)[..], &dir, &mut limit).unwrap();
    assert_eq!(limit.charged(), 64 * BLOCK);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_untarred_tree_is_moved_into_place_with_the_copy_filters() {
    let root = scratch_dir("jkb-move");
    let (src, dst) = (root.join("tree"), root.join("staged"));
    std::fs::create_dir_all(src.join("assets")).unwrap();
    std::fs::create_dir_all(src.join("node_modules/x")).unwrap();
    std::fs::create_dir_all(src.join("_functions")).unwrap();
    std::fs::write(src.join("index.html"), b"hi").unwrap();
    std::fs::write(src.join("assets/app.js"), b"js").unwrap();
    std::fs::write(src.join("jkbase.toml"), b"x").unwrap();
    std::fs::write(src.join("node_modules/x/i.js"), b"x").unwrap();
    std::fs::write(src.join("_functions/f.json"), b"{}").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", src.join("leak")).unwrap();
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = ino(&src.join("index.html"));

    move_filtered(&src, &dst, true).unwrap();
    assert_eq!(ino(&dst.join("index.html")), before, "renamed, not copied");
    assert!(!src.join("index.html").exists());
    assert_eq!(std::fs::read(dst.join("assets/app.js")).unwrap(), b"js");
    for skipped in ["jkbase.toml", "node_modules", "_functions", "leak"] {
        assert!(
            std::fs::symlink_metadata(dst.join(skipped)).is_err(),
            "{skipped}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_precompiled_module_cannot_grow_past_its_cap() {
    let root = scratch_dir("jkb-cwasm");
    std::fs::create_dir_all(&root).unwrap();
    // A stand-in agent: `--precompile <wasm> <cwasm>` writes 1 MiB to the cwasm.
    let agent = root.join("agent.sh");
    std::fs::write(&agent, "#!/bin/sh\nhead -c 1048576 /dev/zero > \"$3\"\n").unwrap();
    std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (wasm, cwasm) = (root.join("f.wasm"), root.join("f.cwasm"));
    std::fs::write(&wasm, b"\0asm").unwrap();

    precompile_function(&agent, &wasm, &cwasm, 2 << 20);
    assert_eq!(
        std::fs::metadata(&cwasm).unwrap().len(),
        1 << 20,
        "under the cap it is kept"
    );
    std::fs::remove_file(&cwasm).unwrap();

    precompile_function(&agent, &wasm, &cwasm, 64 << 10);
    assert!(
        !cwasm.exists(),
        "over the cap the write fails and the module is dropped"
    );
    let _ = std::fs::remove_dir_all(&root);
}
