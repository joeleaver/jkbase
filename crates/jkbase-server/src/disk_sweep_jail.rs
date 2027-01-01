//! What the sweep of a disk copy does about a jailed VM's node before it lets any device go: the node
//! names a device by its number, and the VMM, which may be the attacker's, would open whatever has that
//! number next. A server that died in a move, or a move nobody knows the end of, leaves the node on the
//! other device than the VM is on; and a jail may be there whose VM this server doesn't know.
//!
//! So the node goes first, then comes the look at what the VMM has open: it can't open the live device
//! any more after that. After any error nothing is let go of.

use crate::adoption::proc_alive_at;
use crate::disk_moves::held::Held;
use crate::disk_sweep::Running;
use crate::vm_launch::Launcher;
use anyhow::{Context, Result, ensure};
use jkbase_orch::vm::DataDrive;
use jkbase_substrate::disk_copy::{Copies, has_open_still, loop_open_by};
use std::path::{Path, PathBuf};
use tracing::error;

/// The steps of [`put_path_right`]. A trait for the tests, which have no devices.
pub(crate) trait Jail {
    /// Whether there is, or may be, a node at all.
    fn is_jailed(&self) -> bool;
    /// The loop of its disk that the VM is on. `None` if it has none open, or isn't known.
    fn on(&mut self) -> Result<Option<PathBuf>>;
    fn hold(&mut self, dev: &Path) -> Result<()>;
    fn name(&mut self, dev: &Path) -> Result<()>;
    /// Take the node away, from every jail this VM may ever have had.
    fn name_none(&mut self) -> Result<()>;
    /// An error if the VMM has the live device open.
    fn off_live(&mut self) -> Result<()>;
    fn hold_only(&mut self, dev: &Path) -> Result<()>;
}

/// Have the node of the jailed VM lead to the loop it is on, which is returned, or be gone. An error
/// means that no device may be let go.
pub(crate) fn put_path_right(jail: &mut impl Jail) -> Result<Option<PathBuf>> {
    if !jail.is_jailed() {
        return Ok(None);
    }
    let on = jail.on().context("which loop the VM is on")?;
    match &on {
        Some(dev) => {
            jail.hold(dev).context("hold the VM's loop")?;
            jail.name(dev).context("the path in its jail")?;
        }
        None => jail.name_none().context("the path in its jail")?,
    }
    jail.off_live()?;
    if let Some(dev) = &on {
        jail.hold_only(dev).context("let go of the live device")?;
    }
    Ok(on)
}

/// The VM is on `live`: hold only that, and have the node lead to it. After a move there whose end nobody
/// could tell, this server still holds the loop of before, and the way back waits for that loop to go.
/// The mirror case needs nothing: of the loop that the VM is to go to nobody waits for the end.
/// An error, and nothing is let go of, while the VMM has a loop open too: it may be at the move still.
pub(crate) fn only_live(jail: &mut impl Jail, live: &Path) -> Result<()> {
    if !jail.is_jailed() {
        return Ok(());
    }
    let on = jail.on().context("which loop the VM is on")?;
    ensure!(
        on.is_none(),
        "the VM has a loop open besides the live device"
    );
    jail.name(live).context("the path in its jail")?;
    jail.hold_only(live).context("let go of its loop of before")
}

/// The jail of `id`'s VM, whose copy is being swept.
pub(crate) struct JailOf<'a> {
    pub launcher: Launcher,
    pub live: PathBuf,
    pub running: Option<&'a Running>,
    pub copies: &'a Copies,
    pub id: &'a str,
}

impl Jail for JailOf<'_> {
    fn is_jailed(&self) -> bool {
        // Without a VM there may still be a jail of one.
        self.running.is_none_or(|r| r.drive.is_jailed())
    }

    fn on(&mut self) -> Result<Option<PathBuf>> {
        match self.running {
            Some(r) if proc_alive_at(r.fc.pid, r.fc.starttime) => {
                Ok(loop_open_by(r.fc.pid, &self.copies.img(self.id))?)
            }
            _ => Ok(None),
        }
    }

    fn hold(&mut self, dev: &Path) -> Result<()> {
        self.running.map_or(Ok(()), |r| r.held.also(dev))
    }

    fn name(&mut self, dev: &Path) -> Result<()> {
        let drive = &self.running.context("no VM")?.drive;
        drive.seen_as(dev).map(drop)
    }

    fn name_none(&mut self) -> Result<()> {
        for root in self.launcher.chroot_roots(self.id)? {
            DataDrive::remove_in(&root)?;
        }
        Ok(())
    }

    fn off_live(&mut self) -> Result<()> {
        let Some(r) = self.running else {
            return Ok(()); // the device's own removal fails while anybody has it open
        };
        let on_it = has_open_still(r.fc.pid, r.fc.starttime, &self.live)?;
        ensure!(!on_it, "the VM is on the live device");
        Ok(())
    }

    fn hold_only(&mut self, dev: &Path) -> Result<()> {
        self.running.map_or(Ok(()), |r| r.held.only(dev))
    }
}

/// The loop the VM came back to is to outlast this server, as one that an attach bound does. Tried once,
/// as the VM's lock is held. That it can't be is no reason to stop a VM that is well: this server holds
/// the loop, and the next one's adoption does this again.
pub(crate) fn stay_bound<E: std::fmt::Display>(id: &str, kept: Result<(), E>) {
    if let Err(e) = kept {
        error!(vm = %id, error = %e, "the loop a VM came back to after a disk copy goes with its last user");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    struct Said {
        jailed: bool,
        on: Option<&'static str>,
        fails: &'static str,
        did: Vec<String>,
    }

    impl Said {
        fn new(on: Option<&'static str>, fails: &'static str) -> Self {
            Self {
                jailed: true,
                on,
                fails,
                did: vec![],
            }
        }

        fn step(&mut self, what: &str, dev: &Path) -> Result<()> {
            if what == self.fails {
                bail!("{what} fails");
            }
            self.did
                .push(format!("{what} {}", dev.display()).trim_end().into());
            Ok(())
        }
    }

    impl Jail for Said {
        fn is_jailed(&self) -> bool {
            self.jailed
        }
        fn on(&mut self) -> Result<Option<PathBuf>> {
            self.step("on", Path::new(""))?;
            Ok(self.on.map(Into::into))
        }
        fn hold(&mut self, dev: &Path) -> Result<()> {
            self.step("hold", dev)
        }
        fn name(&mut self, dev: &Path) -> Result<()> {
            self.step("name", dev)
        }
        fn name_none(&mut self) -> Result<()> {
            self.step("none", Path::new(""))
        }
        fn off_live(&mut self) -> Result<()> {
            self.step("off", Path::new(""))
        }
        fn hold_only(&mut self, dev: &Path) -> Result<()> {
            self.step("only", dev)
        }
    }

    /// Held before it is named, and the live device let go of only after the look that follows the name.
    #[test]
    fn the_node_leads_to_the_vms_loop_before_the_look() {
        let mut j = Said::new(Some("B"), "");
        assert_eq!(put_path_right(&mut j).unwrap(), Some("B".into()));
        assert_eq!(j.did, ["on", "hold B", "name B", "off", "only B"]);
        // Dead, on nothing, or not known.
        let mut j = Said::new(None, "");
        assert_eq!(put_path_right(&mut j).unwrap(), None);
        assert_eq!(j.did, ["on", "none", "off"]);
        let mut j = Said::new(Some("B"), "");
        j.jailed = false;
        assert_eq!(put_path_right(&mut j).unwrap(), None);
        assert!(j.did.is_empty(), "there is no node");
    }

    #[test]
    fn whatever_fails_nothing_after_it_is_done() {
        for (on, fails, did) in [
            (Some("B"), "on", 0),
            (Some("B"), "hold", 1),
            (Some("B"), "name", 2),
            (Some("B"), "off", 3),
            (Some("B"), "only", 4),
            (None, "none", 1),
            (None, "off", 2),
        ] {
            let mut j = Said::new(on, fails);
            assert!(put_path_right(&mut j).is_err(), "{fails}");
            assert_eq!(j.did.len(), did, "{fails}: {:?}", j.did);
        }
    }

    /// Or the loop of before stays bound by this server's own hold, and the VM never gets back.
    #[test]
    fn on_the_live_device_nothing_else_is_held() {
        let live = Path::new("live");
        let mut j = Said::new(None, "");
        only_live(&mut j, live).unwrap();
        assert_eq!(j.did, ["on", "name live", "only live"]);
        let mut j = Said::new(Some("A"), "");
        assert!(only_live(&mut j, live).is_err(), "it may be at the move");
        assert_eq!(j.did, ["on"]);
        let mut j = Said::new(None, "name");
        assert!(only_live(&mut j, live).is_err());
        assert_eq!(j.did, ["on"], "let go of what the node may lead to");
        let mut j = Said::new(None, "");
        j.jailed = false;
        only_live(&mut j, live).unwrap();
        assert!(j.did.is_empty(), "there is no node");
    }

    /// Of a jail as it is on disk, whose VM isn't known here: no node is left in it under any release, or
    /// the sweep hears of it. Nobody else's is touched.
    #[tokio::test]
    async fn a_node_in_a_jail_without_a_vm_goes_or_stops_the_sweep() {
        let h = crate::vm_test_host::Host::new();
        let plat = h.plat().await;
        let jails =
            jkbase_common::vm_paths::jails(&plat.data_dir, crate::vm_identity::VmRole::Mail);
        let node = |release: &str| jails.join(release).join("shop/root/drives/data");
        let sweep = |id: &str| {
            put_path_right(&mut JailOf {
                launcher: Launcher::of(&plat),
                live: PathBuf::from("/dev/mapper/none"),
                running: None,
                copies: plat.data_disk.copies_of(id).unwrap(),
                id,
            })
        };
        assert_eq!(sweep("shop.mail").unwrap(), None);
        for release in ["fc-1", "fc-2"] {
            std::fs::create_dir_all(node(release).parent().unwrap()).unwrap();
            std::fs::write(node(release), "").unwrap();
        }
        for id in ["shop", "shop.db", "blog.mail"] {
            assert_eq!(sweep(id).unwrap(), None);
            assert!(node("fc-1").exists() && node("fc-2").exists(), "{id}");
        }
        // Only root can take a node from its owner.
        let swept = sweep("shop.mail");
        let left = node("fc-1").exists() || node("fc-2").exists();
        assert_eq!(swept.is_err(), left, "{swept:?}");
    }
}
