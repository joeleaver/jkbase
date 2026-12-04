//! Per-target build reuse: a deploy rebuilds only the targets whose build inputs changed.
//!
//! Every build target gets a host-computed **build key** — a sha256 over everything that
//! determines its artifact: a format version, the target's build-affecting config, the
//! resolved toolchain image digest (a toolchain rebake changes it), the agent digest for a
//! function (its `.cwasm` is agent-compiled), and a canonical digest of the exact tree the
//! build VM mounts. When a previous build of the same target produced the same key, its
//! artifact is reused from the host-owned cache instead of booting a build VM.
//!
//! **Input = mount, by construction.** The key hashes the materialized input directory, and
//! that same directory is what becomes the RO source image. A target's `exclude` globs are
//! absent from BOTH, so an excluded change can't be missed by the key AND can't influence the
//! build. That is what lets a `context = "."` monorepo edit its static site without rebuilding
//! its Rust servers, with no way for a reuse to be stale.
//!
//! Nothing is excluded by default. Dropping a sibling site's `public` dir automatically would
//! be wrong: with a wide context the app layer IS the context root for the node/bun buildpacks,
//! so those files are part of what the server serves at runtime — removing them would 404 in
//! production rather than fail the build. [`exclusion_hints`] points the tenant at the knob
//! instead.
//!
//! **Trust.** The cache lives on the host (`buildcache/<project>/targets/`), is written only
//! by the host after the artifact passed the same collection checks as a fresh build, is
//! per-project INCARNATION (never shared across tenants, nor with a re-registered slug — see
//! [`targets`]), and is re-verified (sha256 of every cached file against its entry) before
//! reuse. A tenant's build VM never sees it. Reuse only ever hands a project back an artifact
//! its own earlier build produced from identical inputs.
//!
//! - [`targets`] — the entry store: lookup, record, prune, sweep.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::build_orchestrator::workspace::{Charge, ops};
use globset::GlobSet;
use jkbase_common::config::ProjectConfig;
use jkbase_common::source_globs::{compile_globs, validate_globs};
use serde::Serialize;
use sha2::{Digest, Sha256};

mod targets;
pub(crate) use targets::{CacheEntry, CachedArtifact, TargetCache, prune_orphan_targets, sweep_targets};

/// Bump whenever the key's inputs, the cache entry format, or host-side artifact
/// collection change what a reused artifact would mean — every existing entry then misses.
/// 2: entries are bound to the project generation (P0-BC-1); v1 records carry none.
/// 3: a Dockerfile server's `fetch_stage` (two-phase mode) is a key input.
pub(crate) const BUILD_KEY_VERSION: u32 = 3;

/// `./a/b/` → `a/b`; empty → `.`.
fn norm(p: &str) -> String {
    let t = p.trim_start_matches("./").trim_end_matches('/');
    if t.is_empty() { ".".to_string() } else { t.to_string() }
}

/// Whether normalized `child` is `parent` or lives under it.
fn inside(child: &str, parent: &str) -> bool {
    parent == "." || child == parent || child.starts_with(&format!("{parent}/"))
}

/// Intake validation of a target's `exclude` list (fully tenant-controlled): bounded, relative,
/// no `..`, compilable, and never matching the target's own source dir (or an ancestor of it)
/// — which would remove the very tree the build runs in.
pub(crate) fn validate_exclude(what: &str, patterns: &[String], build_subdir: &str) -> Result<()> {
    let set = validate_globs(&format!("{what} exclude"), patterns)?;
    let bs = norm(build_subdir);
    if bs != "." {
        let mut prefix = String::new();
        for seg in bs.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if set.is_match(&prefix) {
                bail!("{what} exclude patterns remove {prefix:?}, which contains the target's own source {bs:?}");
            }
        }
    }
    Ok(())
}

/// Paths inside `context` that a target probably doesn't build from — a sibling site's
/// committed `public` dir, and the project manifest — and that its `exclude` doesn't cover
/// yet. Purely advisory: excluding them is the tenant's call (a server on a wide context may
/// legitimately serve a sibling site's files from its own app layer), so this only reports
/// what a deploy could stop rebuilding for.
pub(crate) fn exclusion_hints(
    config: &ProjectConfig,
    context: &str,
    source: &str,
    excluded: &Exclusions,
) -> Vec<String> {
    let (c, s) = (norm(context), norm(source));
    let mut out = BTreeSet::new();
    let mut consider = |p: String| {
        if !excluded.excluded(&p) {
            out.insert(p);
        }
    };
    if c == "." && s != "." {
        consider("jkbase.toml".to_string());
    }
    for site in config.resolved_sites().iter().filter(|site| !site.built) {
        let p = norm(&site.public);
        if p == "." || p == c || !inside(&p, &c) || inside(&s, &p) {
            continue;
        }
        consider(jkbase_common::config::rel_within(&c, &p));
    }
    out.into_iter().collect()
}

/// What to leave out of one target's build input.
pub(crate) struct Exclusions {
    globs: GlobSet,
}

impl Exclusions {
    pub(crate) fn new(patterns: &[String]) -> Result<Self> {
        Ok(Self { globs: compile_globs(patterns)? })
    }

    fn excluded(&self, rel: &str) -> bool {
        self.globs.is_match(rel)
    }
}

/// Materialize a target's build input at `dest`: `context` minus `ex`, hard-linked so it costs
/// no data, every directory, link and symlink charged to `c` first (the job's ledger). A file
/// that can't be linked (its link count is full, say — a tarball can hard-link one file
/// thousands of times) fails the build rather than being copied: a copy would be a tenant-sized
/// host write. Symlinks are recreated verbatim, never followed; an excluded directory drops its
/// whole subtree. Returns how many entries were excluded. Runs on the blocking pool.
pub(crate) fn materialize_input(
    c: &mut impl Charge,
    context: &Path,
    ex: &Exclusions,
    dest: &Path,
) -> Result<usize> {
    let _ = std::fs::remove_dir_all(dest);
    let root_mode = std::fs::metadata(context)?.mode() & 0o7777;
    ops::create_dir(c, dest, root_mode).with_context(|| format!("create build input {}", dest.display()))?;
    let mut dropped = 0usize;
    fn walk(c: &mut impl Charge, src: &Path, dst: &Path, rel: &str, ex: &Exclusions, dropped: &mut usize) -> Result<()> {
        for entry in sorted_entries(src)? {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let child_rel = if rel.is_empty() { name_str.to_string() } else { format!("{rel}/{name_str}") };
            if ex.excluded(&child_rel) {
                *dropped += 1;
                continue;
            }
            let from = entry.path();
            let to = dst.join(&name);
            let md = std::fs::symlink_metadata(&from)?;
            let ft = md.file_type();
            if ft.is_symlink() {
                ops::symlink(c, &std::fs::read_link(&from)?, &to)?;
            } else if ft.is_dir() {
                ops::create_dir(c, &to, md.mode() & 0o7777)?;
                walk(c, &from, &to, &child_rel, ex, dropped)?;
            } else if ft.is_file() {
                ops::link_held(c, &from, &to).with_context(|| format!("link build input {child_rel}"))?;
            }
            // Anything else (fifo, device) is neither mounted nor hashed.
        }
        Ok(())
    }
    walk(c, context, dest, "", ex, &mut dropped)?;
    Ok(dropped)
}

fn sorted_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read dir {}", dir.display()))?
        .collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

/// File content digests memoized by `(dev, ino)` for one build: every target's input is
/// hard-linked from the same unpacked source, so a file shared by several targets is read once.
/// Bounded, so a tree of many small files can't turn the memo into the memory pressure.
#[derive(Default)]
pub(crate) struct DigestMemo(std::sync::Mutex<HashMap<(u64, u64), [u8; 32]>>);

/// Entries the memo keeps (~70 B each): past this, files are simply re-hashed.
const MAX_MEMO_ENTRIES: usize = 200_000;

/// Canonical digest of a tree: every entry in byte order of its relative path, framed with its
/// type — directories with their mode, files with mode + size + content sha256, symlinks with
/// their target. Mtimes and ownership are ignored (they don't change what a build produces).
pub(crate) fn tree_digest(dir: &Path, memo: &DigestMemo) -> Result<String> {
    tree_digest_skipping(dir, None, memo)
}

/// [`tree_digest`] ignoring the paths `skip` matches (relative to `dir`). Used for the
/// "would excluding these have reused the last build?" comparison — the memo makes the
/// second walk read no file twice.
pub(crate) fn tree_digest_skipping(
    dir: &Path,
    skip: Option<&Exclusions>,
    memo: &DigestMemo,
) -> Result<String> {
    let mut h = Sha256::new();
    fn frame(h: &mut Sha256, bytes: &[u8]) {
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    fn walk(
        h: &mut Sha256,
        dir: &Path,
        rel: &[u8],
        skip: Option<&Exclusions>,
        memo: &DigestMemo,
    ) -> Result<()> {
        for entry in sorted_entries(dir)? {
            let name = entry.file_name();
            // Raw name bytes, so two non-UTF-8 names can never frame identically.
            let mut child_rel = rel.to_vec();
            if !child_rel.is_empty() {
                child_rel.push(b'/');
            }
            child_rel.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(name.as_os_str()));
            if let Some(skip) = skip
                && skip.excluded(&String::from_utf8_lossy(&child_rel))
            {
                continue;
            }
            let path = entry.path();
            let md = std::fs::symlink_metadata(&path)?;
            let ft = md.file_type();
            if ft.is_symlink() {
                h.update(b"L");
                frame(h, &child_rel);
                frame(h, std::os::unix::ffi::OsStrExt::as_bytes(std::fs::read_link(&path)?.as_os_str()));
            } else if ft.is_dir() {
                h.update(b"D");
                frame(h, &child_rel);
                h.update((md.mode() & 0o7777).to_le_bytes());
                walk(h, &path, &child_rel, skip, memo)?;
            } else if ft.is_file() {
                h.update(b"F");
                frame(h, &child_rel);
                h.update((md.mode() & 0o7777).to_le_bytes());
                h.update(md.len().to_le_bytes());
                h.update(file_sha256(&path, &md, memo)?);
            }
        }
        Ok(())
    }
    walk(&mut h, dir, b"", skip, memo)?;
    Ok(hex(&h.finalize()))
}

fn file_sha256(path: &Path, md: &std::fs::Metadata, memo: &DigestMemo) -> Result<[u8; 32]> {
    let id = (md.dev(), md.ino());
    if let Some(d) = memo.0.lock().unwrap_or_else(|p| p.into_inner()).get(&id) {
        return Ok(*d);
    }
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let d: [u8; 32] = h.finalize().into();
    let mut memo = memo.0.lock().unwrap_or_else(|p| p.into_inner());
    if memo.len() < MAX_MEMO_ENTRIES {
        memo.insert(id, d);
    }
    Ok(d)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Everything a target's artifact is a function of. Serialized (field order fixed) and hashed
/// into the build key.
#[derive(Serialize)]
pub(crate) struct KeyInputs<'a> {
    pub version: u32,
    pub kind: &'a str,
    pub name: &'a str,
    pub context_subdir: &'a str,
    pub build_subdir: &'a str,
    pub language: Option<&'a str>,
    pub builder: &'a str,
    pub dockerfile: Option<&'a str>,
    /// Two-phase mode's online stage (Dockerfile servers only): which steps ran with the
    /// network changes what the build can do, so it changes the artifact.
    pub fetch_stage: Option<&'a str>,
    pub exclude: &'a [String],
    /// The resolved toolchain image's file name and `sha256:` digest.
    pub toolchain: (&'a str, &'a str),
    /// The agent binary digest (functions only: it AOT-compiles the `.cwasm`).
    pub agent: Option<&'a str>,
    /// [`tree_digest`] of the materialized build input.
    pub tree: &'a str,
}

pub(crate) fn build_key(inputs: &KeyInputs<'_>) -> String {
    let json = serde_json::to_vec(inputs).expect("key inputs serialize");
    hex(&Sha256::digest(json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use jkbase_common::source_globs::{MAX_PATTERN_LEN as MAX_EXCLUDE_PATTERN_LEN, MAX_PATTERNS as MAX_EXCLUDE_PATTERNS};

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("jkb-bc-{tag}-{nanos}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn config(toml: &str) -> ProjectConfig {
        let dir = tmp("cfg");
        write(&dir.join("jkbase.toml"), toml);
        ProjectConfig::load(&dir.join("jkbase.toml")).unwrap()
    }

    const PIMBLE: &str = r#"
[project]
name = "pimble"
[sites.site]
public = "site"
prefix = "/"
[sites.app]
source = "web"
context = "."
build = "trunk"
prefix = "/app"
[servers.cloud]
source = "crates/pimble-cloud"
context = "."
port = 8080
[routes]
"/api/*" = { service = "server", name = "cloud" }
"#;

    #[test]
    fn exclusion_hints_point_at_what_a_wide_context_could_drop() {
        let cfg = config(PIMBLE);
        let none = Exclusions::new(&[]).unwrap();
        assert_eq!(exclusion_hints(&cfg, ".", "crates/pimble-cloud", &none), vec!["jkbase.toml", "site"]);
        assert_eq!(exclusion_hints(&cfg, "./", "web", &none), vec!["jkbase.toml", "site"]);
        // Already excluded → not hinted again.
        let some = Exclusions::new(&["site".into()]).unwrap();
        assert_eq!(exclusion_hints(&cfg, ".", "web", &some), vec!["jkbase.toml"]);
        // A narrow context contains neither.
        assert!(exclusion_hints(&cfg, "crates/pimble-cloud", "crates/pimble-cloud", &none).is_empty());
        // A target whose source lives inside the site dir, or IS the whole root, keeps it.
        assert_eq!(exclusion_hints(&cfg, ".", "site/tool", &none), vec!["jkbase.toml"]);
        let root_site = config("[project]\nname = \"x\"\n[hosting]\npublic = \".\"\n[servers.api]\nsource = \".\"\nport = 3000\n");
        assert!(exclusion_hints(&root_site, ".", ".", &none).is_empty());
        assert!(exclusion_hints(&cfg, "site", "site", &none).is_empty());
        // Relative to a context that isn't the root.
        let nested = config("[project]\nname = \"x\"\n[sites.docs]\npublic = \"mono/docs\"\n[servers.api]\nsource = \"mono/api\"\ncontext = \"mono\"\nport = 3000\n");
        assert_eq!(exclusion_hints(&nested, "mono", "mono/api", &none), vec!["docs"]);
    }

    #[test]
    fn exclude_validation_bounds_tenant_patterns() {
        let ok = |p: &[&str], bs: &str| validate_exclude("server 'x'", &p.iter().map(|s| s.to_string()).collect::<Vec<_>>(), bs);
        assert!(ok(&["docs", "*.pimble", "**/fixtures", "screens/*.png"], "crates/app").is_ok());
        for bad in ["/etc", "../x", "a/../b", "", "   ", "[unclosed"] {
            assert!(ok(&[bad], ".").is_err(), "{bad:?}");
        }
        assert!(ok(&[&"x".repeat(MAX_EXCLUDE_PATTERN_LEN + 1)], ".").is_err());
        let many: Vec<String> = (0..=MAX_EXCLUDE_PATTERNS).map(|i| format!("d{i}")).collect();
        assert!(validate_exclude("t", &many, ".").is_err());
        // Never the target's own source or an ancestor of it.
        for bad in ["crates", "crates/*", "**/app", "crates/app"] {
            assert!(ok(&[bad], "crates/app").is_err(), "{bad:?}");
        }
        assert!(ok(&["crates/other", "crates/app/tests"], "crates/app").is_ok());
    }

    /// A file that can't be hard-linked fails the build instead of being copied: the copy would
    /// be a tenant-sized host write no build-disk reservation covers. The job's link seam fails
    /// every link (as a full link count would; that takes 65,000 links to reach on ext4).
    #[test]
    fn a_file_that_cannot_be_linked_fails_rather_than_being_copied() {
        use crate::build_disk_budget::BuildDiskBudget;
        use crate::build_orchestrator::workspace::JobDisk;
        fn emlink(_: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(libc::EMLINK))
        }
        let job = JobDisk::for_test_with(&tmp("unlinkable"), &BuildDiskBudget::unlimited(), 1 << 30, Some(emlink));
        let src = job.workspace().join("src");
        write(&src.join("big.bin"), "tenant-sized");
        let dest = job.workspace().join("input");
        let err = materialize_input(&mut &*job, &src, &Exclusions::new(&[]).unwrap(), &dest).unwrap_err();
        assert!(format!("{err:#}").contains("link build input big.bin"), "{err:#}");
        assert!(!dest.join("big.bin").exists(), "the file was copied");
    }

    #[test]
    fn materialized_input_and_its_digest_see_exactly_the_same_tree() {
        let job = crate::build_orchestrator::workspace::JobDisk::for_test(&tmp("materialize"));
        let src = job.workspace().join("src");
        write(&src.join("Cargo.toml"), "[workspace]");
        write(&src.join("crates/app/src/main.rs"), "fn main() {}");
        write(&src.join("site/index.html"), "<h1>hi</h1>");
        write(&src.join("docs/notes.md"), "notes");
        write(&src.join("store.pimble"), "blob");
        write(&src.join("jkbase.toml"), "[project]");
        std::os::unix::fs::symlink("crates/app", src.join("app-link")).unwrap();
        let ex = Exclusions::new(&["jkbase.toml".into(), "site".into(), "docs".into(), "*.pimble".into()]).unwrap();
        let out = job.workspace().to_path_buf();
        let dest = out.join("input");
        assert_eq!(materialize_input(&mut &*job, &src, &ex, &dest).unwrap(), 4);
        assert!(dest.join("crates/app/src/main.rs").is_file());
        for gone in ["site", "docs", "store.pimble", "jkbase.toml"] {
            assert!(!dest.join(gone).exists(), "{gone}");
        }
        assert_eq!(std::fs::read_link(dest.join("app-link")).unwrap(), PathBuf::from("crates/app"));

        let memo = DigestMemo::default();
        let d0 = tree_digest(&dest, &memo).unwrap();
        // An excluded change: the materialized tree — and so the key — is unchanged.
        write(&src.join("site/index.html"), "<h1>changed</h1>");
        write(&src.join("docs/notes.md"), "changed");
        let dest2 = out.join("input2");
        materialize_input(&mut &*job, &src, &ex, &dest2).unwrap();
        assert_eq!(tree_digest(&dest2, &DigestMemo::default()).unwrap(), d0);
        // Any included change moves it: content, a new file, a mode bit, a symlink target.
        let fresh = |f: &dyn Fn()| {
            f();
            let d = out.join(format!("in-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
            materialize_input(&mut &*job, &src, &ex, &d).unwrap();
            tree_digest(&d, &DigestMemo::default()).unwrap()
        };
        let d1 = fresh(&|| write(&src.join("crates/app/src/main.rs"), "fn main() { 1; }"));
        assert_ne!(d1, d0);
        let d2 = fresh(&|| write(&src.join("crates/app/src/lib.rs"), ""));
        assert_ne!(d2, d1);
        let d3 = fresh(&|| std::fs::set_permissions(src.join("Cargo.toml"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap());
        assert_ne!(d3, d2);
        let d4 = fresh(&|| {
            std::fs::remove_file(src.join("app-link")).unwrap();
            std::os::unix::fs::symlink("crates", src.join("app-link")).unwrap();
        });
        assert_ne!(d4, d3);
        // A rename is a change even with identical bytes.
        let d5 = fresh(&|| std::fs::rename(src.join("crates/app/src/lib.rs"), src.join("crates/app/src/lib2.rs")).unwrap());
        assert_ne!(d5, d4);
    }

    #[test]
    fn every_key_input_moves_the_key() {
        let globs = vec!["docs".to_string()];
        let base = KeyInputs {
            version: BUILD_KEY_VERSION,
            kind: "server",
            name: "cloud",
            context_subdir: ".",
            build_subdir: "crates/cloud",
            language: Some("rust"),
            builder: "auto",
            dockerfile: None,
            fetch_stage: None,
            exclude: &globs,
            toolchain: ("rust.ext4", "sha256:aa"),
            agent: None,
            tree: "t0",
        };
        let k = build_key(&base);
        assert_eq!(k, build_key(&KeyInputs { ..base }), "deterministic");
        let other = vec!["site2".to_string()];
        let variants = [
            KeyInputs { version: BUILD_KEY_VERSION + 1, ..base },
            KeyInputs { kind: "static", ..base },
            KeyInputs { name: "cloud2", ..base },
            KeyInputs { context_subdir: "crates", ..base },
            KeyInputs { build_subdir: "crates/other", ..base },
            KeyInputs { language: None, ..base },
            KeyInputs { builder: "dockerfile", ..base },
            KeyInputs { dockerfile: Some("Dockerfile"), ..base },
            KeyInputs { fetch_stage: Some("deps"), ..base },
            KeyInputs { exclude: &other, ..base },
            KeyInputs { toolchain: ("rust.ext4", "sha256:bb"), ..base },
            KeyInputs { agent: Some("sha256:cc"), ..base },
            KeyInputs { tree: "t1", ..base },
        ];
        for v in &variants {
            assert_ne!(build_key(v), k);
        }
    }
}
