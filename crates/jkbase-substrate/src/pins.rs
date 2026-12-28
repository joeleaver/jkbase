//! The devices this server itself holds open, by disk id: a disk's loop and, during a copy, the live
//! device too. While one is held its number stays this disk's, whatever its VMM does (`loop_dev.rs`).
//!
//! A VMM in a jail opens its disk by a node that names a number. So where [`Pins::keeps`], this holds
//! from the attach until the VM is dead: **the device the node names, and the one the VM is on, are
//! held.** A move holds the next one too ([`also`](Pins::also_loop)) before anything names it, and
//! lets go of the last ([`only`](Pins::only)) once nothing does.

use crate::loops::{Closing, Loops, Pin};
use crate::{Result, SubstrateError};
use std::collections::HashMap;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub(crate) struct Pins {
    map: Arc<Mutex<HashMap<String, Held>>>,
    loops: Loops,
    keeps: bool,
}

#[derive(Default)]
struct Held {
    devices: Vec<(PathBuf, Pin)>,
    /// All that there were, on their way: the VM is dead, and nothing is added.
    closing: Option<Closing>,
}

impl Pins {
    /// `keeps`: held for as long as the VM runs, not only until it has the disk open.
    pub(crate) fn new(loops: Loops, keeps: bool) -> Self {
        Self {
            map: Arc::default(),
            loops,
            keeps,
        }
    }

    pub(crate) fn keeps(&self) -> bool {
        self.keeps
    }

    fn map(&self) -> MutexGuard<'_, HashMap<String, Held>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold `dev` for `id`, besides what is held already.
    pub(crate) fn hold(&self, id: &str, dev: &Path, pin: Pin) -> Result<()> {
        self.hold_if(id, dev, pin, || true)
    }

    /// `wanted` is asked where nobody can close what is held meanwhile.
    fn hold_if(&self, id: &str, dev: &Path, pin: Pin, wanted: impl FnOnce() -> bool) -> Result<()> {
        let mut map = self.map();
        if !wanted() {
            return err(format!(
                "nobody wants {} for '{id}' any more",
                dev.display()
            ));
        }
        let held = map.entry(id.to_string()).or_default();
        if held.closing.is_some() {
            return err(format!("the disk of '{id}' is being closed"));
        }
        // Held twice is held once; the second isn't the last to close it, so this waits for no page.
        if !held.devices.iter().any(|(d, _)| d == dev) {
            held.devices.push((dev.into(), pin));
        }
        Ok(())
    }

    /// The VM is to be let on to the loop `dev`, or was found on it. An error if it isn't `img`'s.
    /// Nothing is done unless pins are kept, here and below. Blocks.
    pub(crate) fn also_loop(&self, id: &str, dev: &Path, img: &Path) -> Result<()> {
        self.also_loop_if(id, dev, img, || true)
    }

    /// The same for a caller who may be too late: if `wanted` says no, nothing is held. Who makes it say
    /// so before the VM's end closes all sees nothing held after that.
    pub(crate) fn also_loop_if(
        &self,
        id: &str,
        dev: &Path,
        img: &Path,
        wanted: impl FnOnce() -> bool,
    ) -> Result<()> {
        if !self.keeps {
            return Ok(());
        }
        let pin = self.loops.pin_now(&dev.to_string_lossy(), img)?;
        self.hold_if(id, dev, pin, wanted)
    }

    /// As [`also_loop`](Self::also_loop), for a device that is no loop. `check` says whether it is the
    /// disk's: asked once it is open, as only then does its number stay.
    pub(crate) fn also_device(
        &self,
        id: &str,
        dev: &Path,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if !self.keeps {
            return Ok(());
        }
        let pin = self.loops.open(&dev.to_string_lossy())?;
        check()?;
        self.hold(id, dev, pin)
    }

    /// The VM is on `dev`, and so is its node: let go of the rest. An error, and all stay, if `dev`
    /// isn't held. In a pause the rest must be open elsewhere too: the last close writes pages.
    pub(crate) fn only(&self, id: &str, dev: &Path) -> Result<()> {
        if !self.keeps {
            return Ok(());
        }
        let rest: Vec<_> = {
            let mut map = self.map();
            let Some(held) = map
                .get_mut(id)
                .filter(|h| h.devices.iter().any(|(d, _)| d == dev))
            else {
                return err(format!("{} isn't held for '{id}'", dev.display()));
            };
            let (stays, rest) = take(&mut held.devices)
                .into_iter()
                .partition(|h| h.0 == dev);
            held.devices = stays;
            rest
        };
        drop(rest);
        Ok(())
    }

    /// Have the loop `dev`, which a copy bound, stay bound when its last user closes it, as one that an
    /// attach bound does. Between two servers nobody holds it but the VMM. Only once the VM is on it:
    /// before that it is to go with the copy. Blocks until the I/O in flight is done: not in a pause.
    pub(crate) fn keep_bound(&self, dev: &Path, img: &Path) -> Result<()> {
        if !self.keeps {
            return Ok(());
        }
        self.loops.pin_now(&dev.to_string_lossy(), img)?.stay()
    }

    /// Close all that is held for `id`, or wait for the one who does. Dropped, it closes all the same.
    /// `Err`: it is closed, but not all of the disk's pages are on the image. Said once.
    pub(crate) async fn close(&self, id: &str) -> std::result::Result<(), String> {
        let mut closing = {
            let mut map = self.map();
            let Some(Held { devices, closing }) = map.get_mut(id) else {
                return Ok(());
            };
            closing
                .get_or_insert_with(|| Pin::close(take(devices), self.keeps))
                .clone()
        };
        let written = closing.done().await;
        let mut map = self.map();
        let ours = |h: &Held| h.closing.as_ref().is_some_and(|c| c.is(&closing));
        if map.get(id).is_some_and(ours) {
            map.remove(id);
        }
        written
    }

    #[cfg(test)]
    pub(crate) fn held(&self, id: &str) -> Vec<PathBuf> {
        let map = self.map();
        let held = map.get(id).map(|h| h.devices.iter());
        held.into_iter().flatten().map(|(d, _)| d.clone()).collect()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.map().is_empty()
    }
}

fn err<T>(why: String) -> Result<T> {
    Err(SubstrateError::Backend(why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::tests::{dir, moving};
    use std::sync::atomic::Ordering::SeqCst;

    const LOOP: &str = "/dev/loop-n";
    const LIVE: &str = "/dev/dm-7";

    /// What the VM may be on or go to is held until it is off it, and no longer.
    #[tokio::test]
    async fn a_move_holds_both_and_then_the_one_the_vm_is_on() {
        let d = dir("pins-move");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, true);
        let (a, live) = (Path::new(LOOP), Path::new(LIVE));
        pins.also_loop("a", a, &img).unwrap();
        assert!(pins.only("a", live).is_err());
        assert_eq!(pins.held("a"), [a], "it let go of the one the VM is on");
        pins.also_device("a", live, || Ok(())).unwrap();
        pins.also_device("a", live, || Ok(())).unwrap();
        assert_eq!(pins.held("a"), [a, live]);
        assert_eq!(fake.users.load(SeqCst), 2, "held twice");
        pins.only("a", live).unwrap();
        assert_eq!(pins.held("a"), [live]);
        assert_eq!(fake.users.load(SeqCst), 1);
        pins.close("a").await.unwrap();
        assert!(pins.is_empty() && fake.users.load(SeqCst) == 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A sleep's thread that its caller gave up holds nothing for a VM that is dead by then.
    #[tokio::test]
    async fn nothing_is_held_for_who_gave_up() {
        let d = dir("pins-late");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, true);
        let a = Path::new(LOOP);
        pins.also_loop("a", a, &img).unwrap();
        pins.close("a").await.unwrap();
        assert!(pins.also_loop_if("a", a, &img, || false).is_err());
        assert!(pins.is_empty() && fake.users.load(SeqCst) == 0);
        pins.also_loop_if("a", a, &img, || true).unwrap();
        assert_eq!(pins.held("a"), [a]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A device is looked at once its number can't move on, and not held if it isn't the disk's.
    #[test]
    fn a_device_is_checked_while_it_is_open() {
        let d = dir("pins-check");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, true);
        let refused = pins.also_device("a", Path::new(LIVE), || {
            assert_eq!(fake.users.load(SeqCst), 1);
            err("another's".into())
        });
        assert!(refused.is_err() && pins.is_empty());
        assert!(pins.also_loop("a", Path::new(LOOP), &fake.other).is_err());
        assert!(pins.is_empty() && fake.users.load(SeqCst) == 0);
        fake.bind(Some(img.clone()));
        pins.also_loop("a", Path::new(LOOP), &img).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The live device's pages are written too, not only the loop's; and one that failed is told of
    /// though the other went well.
    #[tokio::test]
    async fn all_that_is_held_is_written_out() {
        let d = dir("pins-all");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, true);
        let hold = || {
            pins.also_loop("a", Path::new(LOOP), &img).unwrap();
            pins.also_device("a", Path::new(LIVE), || Ok(())).unwrap();
        };
        hold();
        pins.close("a").await.unwrap();
        assert_eq!(fake.written.load(SeqCst), 2);
        hold();
        fake.fails_once.store(true, SeqCst);
        assert!(pins.close("a").await.is_err());
        assert!(pins.is_empty() && fake.users.load(SeqCst) == 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Whoever proves a VM dead has everything closed: nothing comes to be held behind its back.
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_added_to_what_is_being_closed() {
        let d = dir("pins-closing");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, true);
        pins.also_loop("a", Path::new(LOOP), &img).unwrap();
        let pages = fake.pages.lock().unwrap();
        let closes = tokio::spawn({
            let pins = pins.clone();
            async move { pins.close("a").await }
        });
        while !pins.held("a").is_empty() {
            std::thread::yield_now();
        }
        assert!(pins.also_device("a", Path::new(LIVE), || Ok(())).is_err());
        drop(pages);
        closes.await.unwrap().unwrap();
        assert!(pins.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The copier's loop outlives a server only once a VM is on it, and only as this disk's.
    #[test]
    fn a_loop_is_kept_bound_if_it_is_the_disks() {
        let d = dir("pins-stay");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops.clone(), true);
        fake.autoclear.store(true, SeqCst);
        let _vmm = loops.open(LOOP).unwrap();
        assert!(pins.keep_bound(Path::new(LOOP), &fake.other).is_err());
        assert!(fake.autoclear.load(SeqCst));
        pins.keep_bound(Path::new(LOOP), &img).unwrap();
        assert!(!fake.autoclear.load(SeqCst));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An app's VMM is on its own path to the device: its copies go on as ever.
    #[test]
    fn nothing_is_held_where_pins_arent_kept() {
        let d = dir("pins-app");
        let (loops, fake, img) = moving(&d, false);
        let pins = Pins::new(loops, false);
        fake.autoclear.store(true, SeqCst);
        pins.also_loop("a", Path::new(LOOP), &img).unwrap();
        pins.also_device("a", Path::new(LIVE), || Ok(())).unwrap();
        pins.only("a", Path::new(LIVE)).unwrap();
        pins.keep_bound(Path::new(LOOP), &img).unwrap();
        assert!(pins.is_empty() && fake.autoclear.load(SeqCst));
        let _ = std::fs::remove_dir_all(&d);
    }
}
