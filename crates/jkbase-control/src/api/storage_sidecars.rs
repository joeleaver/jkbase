//! The storage settings a deployment tree carries: `_slow.json` ([`SlowSet`]) and `_access.json`
//! ([`AccessMap`]). A raw artifact upload can author both, so they are tenant input: opened
//! without following a link, bounded, and held to the full `[storage.*]` rules, each failure a
//! refusal of the deploy.

use super::*;
use jkbase_common::config::{AccessMap, SlowSet};
use std::path::Path as FsPath;

/// Largest sidecar read: 256 prefixes of up to 1 KiB, JSON-escaped, fit well inside it.
const MAX_SIDECAR: u64 = 1 << 20;

/// What a deploy's tree says of its stored files; a missing sidecar says nothing is slow, and
/// everything private.
pub(super) fn read_storage_sidecars(deploy_path: &FsPath) -> anyhow::Result<(SlowSet, AccessMap)> {
    let slow = match read_sidecar(deploy_path, "_slow.json")? {
        Some(b) => SlowSet::from_sidecar(&b).map_err(|e| invalid("_slow.json", e))?,
        None => SlowSet::default(),
    };
    let access = match read_sidecar(deploy_path, "_access.json")? {
        Some(b) => AccessMap::from_sidecar(&b)
            .and_then(|m| m.refuse_slow_overlap(slow.buckets()).map(|()| m))
            .map_err(|e| invalid("_access.json", e))?,
        None => AccessMap::default(),
    };
    Ok((slow, access))
}

/// The access map of a tree being rolled back to. One from before the host checked `_access.json`
/// may carry anything under that name: that gives no key a class, rather than block the rollback.
pub(super) fn read_rollback_access(deploy_path: &FsPath) -> anyhow::Result<AccessMap> {
    match read_storage_sidecars(deploy_path) {
        Ok((_, access)) => Ok(access),
        Err(e) if e.is::<DeployRefused>() => {
            tracing::warn!(path = %deploy_path.display(), error = %e,
                "rollback target's storage sidecars are not valid; its files become private");
            Ok(AccessMap::default())
        }
        Err(e) => Err(e),
    }
}

fn invalid(name: &str, e: anyhow::Error) -> anyhow::Error {
    DeployRefused(format!("invalid {name}: {e:#}")).into()
}

fn read_sidecar(deploy_path: &FsPath, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let refuse = |why: &str| anyhow::Error::from(DeployRefused(format!("{name} is {why}")));
    // Nor waiting for a FIFO's writer. `validate_deployment_tree` refuses a symlink first.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(deploy_path.join(name))
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(refuse("a symlink")),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(refuse("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SIDECAR + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SIDECAR {
        return Err(refuse("over its size bound"));
    }
    Ok(Some(bytes))
}
