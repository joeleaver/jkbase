//! The copies at work, by disk id, so that whoever attaches, grows or destroys a disk finds what a
//! copy has on it. A copy gives way, never the app: nobody here waits for a reader to finish or for a
//! loop that is being bound.
//!
//! All but [`Copies::prepare`], [`Copies::void`] and the looks are called holding the VM's lock.

use super::*;
use crate::FenceToken;
use std::collections::HashMap;
use std::sync::Weak;

enum At {
    /// No device yet. Once cancelled it stays until its thread is done, and is passed over.
    Preparing(Cancel),
    Built(Built),
}

struct Built {
    d: Arc<CopyDevices>,
    /// The disk's lease while no VM has it, so that no other server attaches the disk.
    lease: Option<FenceToken>,
    /// A VM may have loop B open, going to sleep. Its last pages would pass the live device by.
    on_loop: bool,
}

#[derive(Clone, Default)]
pub struct Copies(Arc<Mutex<HashMap<String, At>>>);

/// Ends a preparation: drops what it made, and only then forgets it.
struct Ended {
    copies: Copies,
    /// None once it went well.
    id: Option<String>,
    made: Option<Prepared>,
}

impl Drop for Ended {
    fn drop(&mut self) {
        drop(self.made.take());
        if let Some(id) = &self.id {
            self.copies.map().remove(id);
        }
    }
}

impl Copies {
    fn map(&self) -> MutexGuard<'_, HashMap<String, At>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// All that is slow, without the VM's lock, whether the app runs or sleeps. Refused while another
    /// copy of the disk is at work.
    pub fn prepare(&self, place: &Place, id: &str, img: &Path) -> Result<()> {
        let cancel = Cancel::default();
        {
            let mut map = self.map();
            if map.contains_key(id) {
                return err(format!("a copy of {id} is at work"));
            }
            map.insert(id.to_string(), At::Preparing(cancel.clone()));
        }
        let mut ended = Ended {
            copies: self.clone(),
            id: Some(id.to_string()),
            made: None,
        };
        cancel.park(Prepared::new(place, id, img, &cancel)?)?;
        ended.id = None;
        Ok(())
    }

    /// Create the devices of a finished preparation. The copier gets no share in them that would keep
    /// loop B once the copy has given way.
    pub fn build(&self, id: &str) -> Result<Weak<CopyDevices>> {
        let cancel = match self.map().get(id) {
            Some(At::Preparing(c)) => c.clone(),
            _ => return err(format!("no copy of {id} is prepared")),
        };
        let prepared = cancel.take()?;
        let mut ended = Ended {
            copies: self.clone(),
            id: Some(id.to_string()),
            made: None,
        };
        let d = Arc::new(prepared.build()?);
        ended.id = None;
        let weak = Arc::downgrade(&d);
        let built = Built {
            d,
            lease: None,
            on_loop: false,
        };
        self.map().insert(id.to_string(), At::Built(built));
        Ok(weak)
    }

    pub fn devices(&self, id: &str) -> Option<Arc<CopyDevices>> {
        match self.map().get(id) {
            Some(At::Built(b)) => Some(b.d.clone()),
            _ => None,
        }
    }

    /// Give up a preparation, without waiting for it.
    fn give_up(&self, id: &str) {
        let cancel = match self.map().get(id) {
            Some(At::Preparing(c)) => c.clone(),
            _ => return,
        };
        if let Some(p) = cancel.stop() {
            let ended = Ended {
                copies: self.clone(),
                id: Some(id.to_string()),
                made: Some(p),
            };
            // Closing a loop and deleting an area can take a while. If no thread comes, it is done here.
            let _ = std::thread::Builder::new().spawn(move || drop(ended));
        }
    }

    /// Whether `dev` is the loop of a preparation given up: nobody ever wrote to it or will.
    pub(crate) fn passed_over(&self, id: &str, dev: &str) -> bool {
        match self.map().get(id) {
            Some(At::Preparing(c)) => c.is_cancelled() && c.binds(dev),
            _ => false,
        }
    }

    /// An attach has bound `dev` to the disk: from now on it is no preparation's, whatever one that
    /// lost the race for its number still says.
    pub(crate) fn attached(&self, id: &str, dev: &str) {
        if let Some(At::Preparing(c)) = self.map().get(id)
            && c.binds(dev)
        {
            c.binding(None);
        }
    }

    /// For an attach: the live device and loop B, once the disk's last user is gone, if a frozen view
    /// is being read. Any other copy gives way, and the attach goes on as if there were none.
    pub(crate) fn attach(&self, id: &str) -> Result<Option<(PathBuf, PathBuf)>> {
        self.give_up(id);
        // The map is let go of before anything that ends a copy.
        let (d, usable) = match self.map().get(id) {
            Some(At::Built(b)) => (b.d.clone(), !b.on_loop && b.d.is_exact()),
            _ => return Ok(None),
        };
        if !usable {
            drop(d);
            self.end(id)?;
            return Ok(None);
        }
        match d.unused() {
            Ok(()) => Ok(Some((d.node().into(), d.loop_dev().into()))),
            Err(e @ SubstrateError::DiskInUse { .. }) => Err(e),
            Err(e) => {
                d.void(e.to_string());
                drop(d);
                self.end(id)?;
                Ok(None)
            }
        }
    }

    /// End the copy of `id`, if there is one: the reader gets `EIO`, the devices go, loop B with them.
    /// Fails while a VM has the live device open. Returns the lease the copy held, to be released.
    pub fn end(&self, id: &str) -> Result<Option<FenceToken>> {
        self.give_up(id);
        let Some(d) = self.devices(id) else {
            return Ok(None);
        };
        d.remove()?;
        match self.map().remove(id) {
            Some(At::Built(b)) => Ok(b.lease),
            _ => Ok(None),
        }
    }

    /// The copy is worth nothing. Waits for nobody.
    pub fn void(&self, id: &str, why: &str) {
        if let Some(d) = self.devices(id) {
            d.void(why);
        }
    }

    /// The VM is about to open loop B, or is dead and has closed it.
    pub fn on_loop(&self, id: &str, may_be: bool) {
        if let Some(At::Built(b)) = self.map().get_mut(id) {
            b.on_loop = may_be;
        }
    }

    /// Leave the lease of a disk no VM has with the copy that goes on. Given back if there is none.
    pub fn keep(&self, id: &str, lease: FenceToken) -> Option<FenceToken> {
        match self.map().get_mut(id) {
            Some(At::Built(b)) if !b.on_loop && b.d.is_exact() => b.lease.replace(lease),
            _ => Some(lease),
        }
    }

    /// Take the lease over, for a boot or for destroying the disk.
    pub fn take_lease(&self, id: &str) -> Option<FenceToken> {
        match self.map().get_mut(id) {
            Some(At::Built(b)) => b.lease.take(),
            _ => None,
        }
    }

    /// The leases held here, which somebody has to renew.
    pub fn leases(&self) -> Vec<(String, FenceToken)> {
        let held = |(id, at): (&String, &At)| match at {
            At::Built(b) => Some((id.clone(), b.lease.clone()?)),
            _ => None,
        };
        self.map().iter().filter_map(held).collect()
    }
}

#[cfg(test)]
impl Copies {
    /// A preparation whose thread hangs.
    pub(super) fn pretend_preparing(&self, id: &str, c: Cancel) {
        self.map().insert(id.to_string(), At::Preparing(c));
    }

    /// That thread has ended.
    pub(super) fn forget(&self, id: &str) {
        self.map().remove(id);
    }
}
