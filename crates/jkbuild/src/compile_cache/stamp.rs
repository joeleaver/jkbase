//! The compile cache's stamp (design §2.2.3, §4.1): what the cached `target/` was built with that
//! cargo's own fingerprint does not key on, or keys on only loosely. A different stamp clears
//! `target/` before the build.
//!
//! - `rustc -vV` and the targets: cargo keys every unit on these already; in the stamp they only
//!   stop a toolchain change from leaving the old toolchain's artifacts to fill the cache.
//! - **Vendored sources** are the safety part. A `source.*.directory` or `local-registry`
//!   replacement is fingerprinted by package name and version only, so a re-vendored crate of the
//!   same version would be called fresh. The stamp hashes every config file cargo reads for the
//!   build (the app dir's `.cargo/config(.toml)` and its ancestors' within the workspace, and
//!   `$CARGO_HOME`'s) and every such directory they name.
//!
//! The stamp lives on the tenant-writable cache: a forged one only makes the tenant's own build
//! reuse its own artifacts (design §3).

use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Stamp format tag (first line).
const HEADER: &str = "jkbuild-ccache-stamp-v1";

/// Compose the stamp for a build compiling with `rustc_vv` (`rustc -vV`'s output) for `targets`
/// in `app_dir` (inside `workspace`), with `cargo_home`.
pub fn compose(
    rustc_vv: &str,
    targets: &[&str],
    workspace: &Path,
    app_dir: &Path,
    cargo_home: &Path,
) -> io::Result<String> {
    let mut out = format!("{HEADER}\ntargets {}\n", targets.join(","));
    for config in config_files(workspace, app_dir, cargo_home) {
        let Ok(bytes) = std::fs::read(&config) else {
            continue;
        };
        out.push_str(&format!("config {} {}\n", hex(config.as_os_str().as_bytes()), hex(&sha256(&bytes))));
        // Relative paths in a config file are relative to the parent of the directory holding it.
        let base = config.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
        for dir in vendored_dirs(&bytes) {
            let dir = base.join(dir);
            out.push_str(&format!("vendored {} {}\n", hex(dir.as_os_str().as_bytes()), hex(&tree_hash(&dir)?)));
        }
    }
    out.push_str("rustc\n");
    out.push_str(rustc_vv);
    Ok(out)
}

/// The config files cargo reads for a build in `app_dir`, within `workspace`, most specific first.
fn config_files(workspace: &Path, app_dir: &Path, cargo_home: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for d in app_dir.ancestors().take_while(|d| d.starts_with(workspace)) {
        files.push(d.join(".cargo").join("config.toml"));
        files.push(d.join(".cargo").join("config"));
    }
    files.push(cargo_home.join("config.toml"));
    files.push(cargo_home.join("config"));
    files
}

/// The `directory` and `local-registry` paths of every `[source.*]` table in a config file.
/// Unparseable → none (the file's own hash is in the stamp, and cargo will refuse it anyway).
fn vendored_dirs(config: &[u8]) -> Vec<PathBuf> {
    let Some(table) = std::str::from_utf8(config)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
    else {
        return Vec::new();
    };
    let Some(sources) = table.get("source").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = sources
        .values()
        .filter_map(toml::Value::as_table)
        .flat_map(|s| ["directory", "local-registry"].into_iter().filter_map(|k| s.get(k)?.as_str()))
        .map(PathBuf::from)
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// sha256 over a tree: every path under `root` (sorted), its kind, a file's mode and bytes, a
/// link's target. A missing `root` hashes as such (cargo will then fail the build on its own).
pub(crate) fn tree_hash(root: &Path) -> io::Result<[u8; 32]> {
    let mut h = Sha256::new();
    match std::fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => h.update(b"absent"),
        Err(e) => return Err(e),
        Ok(_) => hash_into(root, root, &mut h)?,
    }
    Ok(h.finalize().into())
}

fn hash_into(root: &Path, path: &Path, h: &mut Sha256) -> io::Result<()> {
    let md = std::fs::symlink_metadata(path)?;
    let rel = path.strip_prefix(root).map_err(io::Error::other)?.as_os_str().as_bytes();
    h.update((rel.len() as u64).to_le_bytes());
    h.update(rel);
    if md.is_dir() {
        h.update(b"d");
        let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            hash_into(root, &e.path(), h)?;
        }
    } else if md.is_file() {
        h.update(b"f");
        h.update((md.permissions().mode() & 0o7777).to_le_bytes());
        h.update(md.len().to_le_bytes());
        let mut f = std::fs::File::open(path)?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    } else if md.file_type().is_symlink() {
        h.update(b"l");
        let target = std::fs::read_link(path)?;
        h.update((target.as_os_str().len() as u64).to_le_bytes());
        h.update(target.as_os_str().as_bytes());
    } else {
        h.update(b"o");
    }
    Ok(())
}

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
#[path = "stamp_tests.rs"]
mod tests;
