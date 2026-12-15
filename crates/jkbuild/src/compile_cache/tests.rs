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
    let mut cc = CompileCache::prepare(root.clone(), &ws, NEED, |_| Ok(PLENTY), 10 * S).unwrap();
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

fn prepared(root: &Path, ws: &Path) -> CompileCache {
    CompileCache::prepare(root.to_path_buf(), ws, NEED, |_| Ok(PLENTY), 100 * S).unwrap()
}

#[test]
fn a_cold_only_cache_starts_every_build_cold() {
    let (_d, root, ws) = dirs();
    put_target(&root);
    std::fs::write(root.join(COLD_ONLY), b"").unwrap();
    let cc = prepared(&root, &ws);
    assert!(!root.join("target").exists(), "cold-only: target/ cleared at prepare");
    assert!(root.join(COLD_ONLY).exists(), "the mark stays for the next build");
    drop(cc);
}

#[test]
fn a_toolchain_change_clears_the_cold_only_mark() {
    let (_d, root, ws) = dirs();
    let mut cc = prepared(&root, &ws);
    cc.key("stamp-a").unwrap();
    cc.mark_cold_only().unwrap();
    cc.key("stamp-a").unwrap();
    assert!(root.join(COLD_ONLY).exists(), "same stamp keeps it");
    cc.key("stamp-b").unwrap();
    assert!(!root.join(COLD_ONLY).exists(), "a new toolchain gets a warm chance again");
}

/// The build log names why a compile ran cold — the only record of it on a live host.
mod cold_reasons {
    use super::*;
    use crate::compile_cache::report::{self, Cold};

    #[test]
    fn a_new_cache_has_no_earlier_build() {
        let (_d, root, ws) = dirs();
        let mut cc = prepared(&root, &ws);
        assert_eq!(cc.cold, Some(Cold::NoEarlierBuild), "no manifest yet");
        cc.key("A").unwrap();
        assert_eq!(cc.cold, Some(Cold::NoEarlierBuild));
    }

    #[test]
    fn a_kept_cache_is_not_cold_until_the_stamp_changes() {
        let (_d, root, ws) = dirs();
        prepared(&root, &ws).key("A").unwrap();
        let mut cc = prepared(&root, &ws);
        assert_eq!(cc.cold, None, "manifest and stamp from the earlier build");
        cc.key("A").unwrap();
        assert_eq!(cc.cold, None);
        cc.key("B").unwrap();
        assert_eq!(cc.cold, Some(Cold::ToolchainChanged));
    }

    #[test]
    fn the_cold_only_mark_and_the_room_guarantee_say_so() {
        let (_d, root, ws) = dirs();
        prepared(&root, &ws).key("A").unwrap();
        std::fs::write(root.join(COLD_ONLY), b"").unwrap();
        assert_eq!(prepared(&root, &ws).cold, Some(Cold::ColdOnly));

        let (_d, root, ws) = dirs();
        prepared(&root, &ws).key("A").unwrap();
        let calls = std::cell::Cell::new(0);
        let free = |_: &Path| {
            calls.set(calls.get() + 1);
            Ok(if calls.get() == 1 { Room { bytes: 1, inodes: 1 } } else { PLENTY })
        };
        let cc = CompileCache::prepare(root.clone(), &ws, NEED, free, 100 * S).unwrap();
        assert_eq!(cc.cold, Some(Cold::ShortOfRoom));
    }

    #[test]
    fn a_toolchain_change_outranks_cold_only() {
        let (_d, root, ws) = dirs();
        prepared(&root, &ws).key("A").unwrap();
        std::fs::write(root.join(COLD_ONLY), b"").unwrap();
        let mut cc = prepared(&root, &ws);
        assert_eq!(cc.cold, Some(Cold::ColdOnly));
        cc.key("B").unwrap();
        assert_eq!(cc.cold, Some(Cold::ToolchainChanged), "the mark is cleared: the next build may run warm");
    }

    #[test]
    fn a_cold_retry_says_so() {
        let (_d, root, ws) = dirs();
        prepared(&root, &ws).key("A").unwrap();
        let mut cc = prepared(&root, &ws);
        cc.warm = true;
        cc.clear_for_cold_retry().unwrap();
        assert_eq!(cc.cold, Some(Cold::Retry));
        assert!(cc.describe().contains("retrying after the warm compile failed"), "{}", cc.describe());
    }

    #[test]
    fn the_lines_name_the_path() {
        assert!(report::bound(true, None).contains("warm (reusing target/"));
        assert!(report::bound(false, Some(Cold::ToolchainChanged)).contains("cold (the Rust toolchain"));
        assert!(report::bound(false, None).contains("cold (no earlier build to reuse)"));
    }
}

#[test]
fn clearing_for_a_cold_retry_empties_target() {
    let (_d, root, ws) = dirs();
    let mut cc = prepared(&root, &ws);
    put_target(&root);
    cc.warm = true;
    cc.clear_for_cold_retry().unwrap();
    assert!(!cc.bound_warm());
    assert!(!root.join("target").exists());
}

mod retry_driver {
    use super::*;
    use crate::buildpack::{BuildContext, BuildOutput, Buildpack, Decision, DetectContext};
    use crate::env::BuildEnv;
    use std::cell::RefCell;

    /// Fails the first `fail` compiles, recording whether each ran warm and leaving a file in
    /// the layers dir (which a retry must find gone).
    struct Flaky {
        fail: usize,
        runs: RefCell<Vec<bool>>,
        layers: PathBuf,
    }

    impl Buildpack for Flaky {
        fn id(&self) -> &'static str {
            "test/flaky"
        }
        fn detect(&self, _: &DetectContext) -> Decision {
            unreachable!()
        }
        fn fetch(&self, _: &mut BuildContext) -> anyhow::Result<()> {
            Ok(())
        }
        fn compile(&self, ctx: &mut BuildContext) -> anyhow::Result<BuildOutput> {
            let warm = ctx.compile_cache.as_ref().is_some_and(CompileCache::bound_warm);
            let mut runs = self.runs.borrow_mut();
            assert!(!self.layers.join("partial").exists(), "layers emptied before a retry");
            std::fs::write(self.layers.join("partial"), b"").unwrap();
            runs.push(warm);
            if runs.len() <= self.fail {
                anyhow::bail!("rustc: file not found for module `pb`");
            }
            Ok(BuildOutput::default())
        }
    }

    type Ran = (tempfile::TempDir, anyhow::Result<BuildOutput>, Vec<bool>, PathBuf, Vec<String>);

    fn run(fail: usize, warm: bool) -> Ran {
        let (d, root, ws) = dirs();
        let layers = d.path().join("layers");
        std::fs::create_dir_all(&layers).unwrap();
        let mut cc = prepared(&root, &ws);
        put_target(&root);
        cc.warm = warm;
        let bp = Flaky { fail, runs: RefCell::new(vec![]), layers: layers.clone() };
        let mut ctx = BuildContext {
            app_dir: &ws,
            workspace_root: &ws,
            layers_dir: &layers,
            cache_dir: Path::new("/cache"),
            env: BuildEnv::new(),
            proxy: None,
            dockerfile: None,
            fetch_stage: None,
            fetch_window: None,
            cache_forfeited: false,
            compile_cache: Some(cc),
        };
        let logs = RefCell::new(vec![]);
        let out = retry::compile_falling_back_cold(&bp, &mut ctx, &layers, |m| logs.borrow_mut().push(m.to_string()));
        drop(ctx);
        (d, out, bp.runs.into_inner(), root, logs.into_inner())
    }

    #[test]
    fn a_warm_failure_retries_cold_and_marks_the_cache_cold_only() {
        let (_d, out, runs, root, logs) = run(1, true);
        assert!(out.is_ok(), "the cold retry builds");
        assert_eq!(runs, [true, false], "warm, then cold");
        assert!(root.join(COLD_ONLY).exists());
        assert!(logs.iter().any(|l| l.contains("retrying once from a cold one")));
    }

    #[test]
    fn a_genuine_error_fails_after_one_cold_retry() {
        let (_d, out, runs, root, _) = run(2, true);
        assert!(out.is_err());
        assert_eq!(runs, [true, false]);
        assert!(!root.join(COLD_ONLY).exists(), "only a retry that builds marks it");
    }

    #[test]
    fn a_cold_failure_is_not_retried() {
        let (_d, out, runs, _, logs) = run(1, false);
        assert!(out.is_err());
        assert_eq!(runs, [false]);
        assert!(logs.is_empty());
    }

    #[test]
    fn a_warm_success_runs_once() {
        let (_d, out, runs, root, _) = run(0, true);
        assert!(out.is_ok());
        assert_eq!(runs, [true]);
        assert!(!root.join(COLD_ONLY).exists());
    }
}
