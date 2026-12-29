//! The storage settings a deployment tree carries: `_slow.json` ([`SlowSet`]) and `_access.json`
//! ([`AccessMap`]). A raw artifact upload can author both, so they are tenant input: opened
//! without following a link, bounded, and held to the full `[storage.*]` rules, each failure a
//! refusal of the deploy.

use super::*;
use jkbase_common::config::{AccessMap, MAX_KEY_LEN, MAX_SLOW_PREFIXES, SlowSet};
use std::path::Path as FsPath;

/// Largest sidecar read. Every config within the caps fits: JSON spends at most 6 bytes on one of a
/// prefix (`\u0001`), and well under 512 on the rest of its entry, bucket name included.
const MAX_SIDECAR: u64 = (MAX_SLOW_PREFIXES * (6 * MAX_KEY_LEN + 512)) as u64;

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

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::config::{MAX_SLOW_PREFIXES_PER_BUCKET, StorageConfig};

    /// The most a config may say, in the characters JSON spends most on.
    #[test]
    fn the_largest_config_fits() {
        let prefix = |n: usize| {
            let digits = (0..MAX_KEY_LEN - 1).map(|i| {
                if n >> i.min(63) & 1 == 1 {
                    '\u{2}'
                } else {
                    '\u{1}'
                }
            });
            digits.chain(['/']).collect::<String>()
        };
        let table = |tag: &str| {
            (0..MAX_SLOW_PREFIXES / MAX_SLOW_PREFIXES_PER_BUCKET)
                .map(|b| {
                    let prefixes = (0..MAX_SLOW_PREFIXES_PER_BUCKET).map(prefix).collect();
                    (format!("{tag}{b}{}", "x".repeat(61)), prefixes)
                })
                .collect()
        };
        let config = StorageConfig {
            slow: table("s"),
            public: table("p"),
            ..Default::default()
        };
        config.validate().unwrap();
        let (slow, access) = (config.slow_json().unwrap(), config.access_json().unwrap());
        assert!(access.as_ref().unwrap().len() > 1 << 20);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("_slow.json"), slow.unwrap()).unwrap();
        std::fs::write(dir.path().join("_access.json"), access.unwrap()).unwrap();
        let (slow, access) = read_storage_sidecars(dir.path()).unwrap();
        assert!(!slow.is_empty() && !access.is_all_private());
    }
}
