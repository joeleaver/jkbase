//! A build VM's jail and cgroup leaf belong to ONE run (P0).
//!
//! Everything the host does to a build VM it does by path under its id: stage its drives, reach
//! its API socket, copy its cache at the seal, take its output, kill its cgroup, delete its jail.
//! So a second run let into a live jail is not merely a failed build: it deletes the first one's
//! drives, and whichever ends first takes the other's output as its own — one tenant's app
//! published as another's. Ids are meant to be unique on the host; this is what holds if they
//! are not.

use crate::jailer::JailerLayout;
use anyhow::{Context, Result, bail};
use std::io::ErrorKind;

/// Take `layout`'s id for this run by creating its jail dir, or refuse. Never clears what is
/// there: it may be another run's. What a killed run left goes with the reaper at the next start.
///
/// The caller tears a claimed jail down, and must NOT tear down one it was refused.
pub(super) fn claim_jail(layout: &JailerLayout) -> Result<()> {
    let jail = &layout.chroot_id_dir;
    if let Some(parent) = jail.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    // `create_dir`, not `_all` and not a check first: of two racing runs exactly one gets it.
    match std::fs::create_dir(jail) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => bail!(
            "build VM jail {} already exists; refusing to share it",
            jail.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("create {}", jail.display())),
    }
    // The jailer would join a leaf that is already there: its limits, and at teardown its kill,
    // would then cover someone else's processes too.
    let leaf = &layout.cgroup_dir;
    let refusal = match std::fs::symlink_metadata(leaf) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => anyhow::Error::new(e).context(format!("stat {}", leaf.display())),
        Ok(_) => anyhow::anyhow!(
            "build VM cgroup {} already exists; refusing to share it",
            leaf.display()
        ),
    };
    let _ = std::fs::remove_dir(jail); // ours, and still empty
    Err(refusal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn layout(d: &Path) -> JailerLayout {
        JailerLayout::new(&d.join("jail"), &d.join("cg"), "build", "fc", "b1-s-x")
    }

    #[test]
    fn a_jail_is_claimed_once_and_never_cleared() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(d.path());
        claim_jail(&l).unwrap();
        std::fs::write(l.chroot_id_dir.join("theirs"), "x").unwrap();
        let err = claim_jail(&l).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(l.chroot_id_dir.join("theirs").exists());
    }

    #[test]
    fn a_live_cgroup_leaf_refuses_the_id_and_leaves_no_jail() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(d.path());
        std::fs::create_dir_all(&l.cgroup_dir).unwrap();
        let err = claim_jail(&l).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(!l.chroot_id_dir.exists());
        std::fs::remove_dir(&l.cgroup_dir).unwrap();
        claim_jail(&l).unwrap();
    }
}
