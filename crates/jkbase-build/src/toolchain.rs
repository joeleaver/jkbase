//! Toolchain-image selection for a target, the cheap host-side language sniff that picks it,
//! and the image's digest (build-key input + provenance).

use super::BuildDeps;
use super::collect::sha256_hex;
use super::targets::kind_name;
use jkbase_control::store::TargetKind;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

impl BuildDeps {
    /// Select the toolchain image for a target. Precedence: the per-language
    /// jkbuild image (`{language}.ext4`, e.g. `bun.ext4`), then the jkbuild
    /// per-kind image (`jkbuild-{kind}.ext4`), then a legacy per-kind image, then
    /// the busybox passthrough `default.ext4`.
    pub(super) fn select_toolchain(&self, kind: TargetKind, language: Option<&str>) -> Option<PathBuf> {
        toolchain_candidates(kind_name(kind), language)
            .into_iter()
            .map(|c| self.toolchain_dir.join(c))
            .find(|p| p.exists())
    }
}

/// The ordered toolchain-image filenames to try for a target (most specific
/// first). Pure so it can be unit-tested without a full [`BuildDeps`].
pub(super) fn toolchain_candidates(kind_name: &str, language: Option<&str>) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    // Functions use ONE per-kind toolchain image (cargo + wasm32-wasip2 + the JS
    // componentizer), never a per-language *server* image — a Rust function must never
    // grab the server `rust.ext4` (no wasm target, no cargo-component): it would build a
    // native binary, not a `wasi:http` component. Only the server path keys the image on
    // language; the in-VM function-builder dispatches on language itself.
    if kind_name != "function"
        && let Some(lang) = language.filter(|l| !l.is_empty())
    {
        candidates.push(format!("{lang}.ext4"));
    }
    candidates.push(format!("jkbuild-{kind_name}.ext4"));
    candidates.push(format!("{kind_name}.ext4"));
    candidates.push("default.ext4".to_string());
    candidates
}

/// Cheap host-side language sniff to pick the per-language BUILD IMAGE before the
/// VM boots. The authoritative detect runs in-VM (jkbuild); this only chooses
/// which toolchain image to boot, so it stays a shallow file check. An explicit
/// `hint` (from jkbase.toml `language=`) always wins.
///
/// The answer also reaches the VM as the build's language, so it must be a name the builders of
/// this `kind` take: a function's are `rust` and `javascript` only, whatever package manager or
/// server runtime its `package.json` suggests (a function has neither).
pub fn detect_language(kind: TargetKind, source_path: &Path, hint: Option<&str>) -> Option<String> {
    if let Some(h) = hint.filter(|h| !h.is_empty()) {
        return Some(h.to_string());
    }
    let has = |f: &str| source_path.join(f).exists();
    if kind == TargetKind::Function {
        // Cargo.toml first, as the in-VM function builders rank them.
        return [("Cargo.toml", "rust"), ("package.json", "javascript")]
            .into_iter()
            .find(|(manifest, _)| has(manifest))
            .map(|(_, language)| language.to_string());
    }
    // Bun first — its markers are specific (a bun project also carries package.json).
    if has("bun.lockb") || has("bun.lock") || has("bunfig.toml") {
        return Some("bun".to_string());
    }
    if let Ok(pkg) = std::fs::read_to_string(source_path.join("package.json")) {
        if pkg.contains("bun@") {
            return Some("bun".to_string());
        }
        // Any other package.json is a Node project (npm/pnpm/yarn). The in-VM
        // buildpack does the authoritative detect + picks the package manager.
        return Some("node".to_string());
    }
    // A Cargo.toml (and no JS manifest above) is a Rust project.
    if has("Cargo.toml") {
        return Some("rust".to_string());
    }
    // A go.mod is a Go project (checked before Python so a polyglot repo carrying both
    // a go.mod and a stray requirements.txt resolves to the compiled language).
    if has("go.mod") {
        return Some("go".to_string());
    }
    // A pip-installable Python manifest (none of the above matched) is a Python
    // project. Markers match the in-VM buildpack's detect exactly (requirements.txt /
    // pyproject.toml / setup.py) — a Pipfile-only or bare-setup.cfg tree is NOT claimed
    // (pip can't build those; claiming them would ship a deps-less app).
    if has("requirements.txt") || has("pyproject.toml") || has("setup.py") {
        return Some("python".to_string());
    }
    None
}

/// `sha256:…` of the toolchain image for `builder_digest` provenance, memoized by
/// (path, size, mtime). Toolchain images are large (up to ~1.8 GiB) and stable, so
/// hash once per version rather than on every build, and on the blocking pool (a
/// multi-second hash must not stall a tokio worker). `None` if the image is gone or
/// the hash fails — provenance must never fail a build that otherwise succeeded.
pub(super) async fn toolchain_builder_digest(toolchain: &Path) -> Option<String> {
    // (inode, ctime, size, mtime) → digest, so any re-baked or swapped-in image re-hashes.
    // The digest is correctness-bearing (it keys build reuse), and a rebake that preserved
    // size+mtime alone — a restored backup, `cp -a`, `touch -r` — would otherwise be missed;
    // the inode and ctime move whichever way the file was replaced.
    type Identity = (u64, i64, u64, std::time::SystemTime);
    type DigestCache = std::sync::Mutex<HashMap<PathBuf, (Identity, String)>>;
    static CACHE: std::sync::LazyLock<DigestCache> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

    let meta = std::fs::metadata(toolchain).ok()?;
    let identity: Identity = (
        std::os::unix::fs::MetadataExt::ino(&meta),
        std::os::unix::fs::MetadataExt::ctime(&meta),
        meta.len(),
        meta.modified().ok()?,
    );
    {
        let cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((id, d)) = cache.get(toolchain)
            && *id == identity
        {
            return Some(d.clone());
        }
    }
    let path = toolchain.to_path_buf();
    let hex = tokio::task::spawn_blocking(move || sha256_hex(&path))
        .await
        .ok()?
        .ok()?;
    let digest = format!("sha256:{hex}");
    CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(toolchain.to_path_buf(), (identity, digest.clone()));
    Some(digest)
}
