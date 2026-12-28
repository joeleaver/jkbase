//! The copies at work, by disk id, so that whoever attaches, grows or destroys a disk finds what a
//! copy has on it. A copy gives way, never the app: nobody here waits for a reader or for a loop that is
//! being bound. A boot waits, and fails, only for a live device that somebody has open, as that may be
//! a writer; what else is left is the sweep's.
//!
//! All but [`Copies::prepare`], [`Copies::give_up`], [`Copies::done`], [`Copies::void`] and the looks are
//! called holding the VM's lock.

use super::*;
use crate::FenceToken;
use crate::pins::Pins;
use std::collections::HashMap;

enum At {
    /// No device yet. Once cancelled it stays until its thread is done, and is passed over.
    Preparing(Cancel, Weak<()>),
    Built(Built),
    /// What was left of a copy is being removed.
    Clearing,
}

impl At {
    /// Whether somebody still does something here. Else its copier gave up or panicked.
    fn is_at_work(&self) -> bool {
        match self {
            // Once cancelled, whoever drops it forgets it too.
            At::Preparing(c, copier) => copier.strong_count() != 0 || c.is_cancelled(),
            At::Built(b) => b.copier.strong_count() != 0,
            At::Clearing => true,
        }
    }
}

/// The copier's sign of life, held from before [`Copies::prepare`] to the copy's end. Without it the
/// copy is the sweep's.
#[must_use = "a copy without it is swept"]
pub struct AtWork(Arc<()>);

/// What was left of one disk's copy, for whoever removes it. Until it is dropped no other is made.
///
/// If the live device is still there then, it stays registered: a VM may run on it, and its
/// hibernation has to know.
pub struct TakenOver {
    copies: Copies,
    id: String,
    pub devices: Option<Arc<CopyDevices>>,
}

impl Drop for TakenOver {
    fn drop(&mut self) {
        let left = self.devices.take().filter(|d| !d.is_removed());
        let mut map = self.copies.map();
        let Some(d) = left else {
            map.remove(&self.id);
            return;
        };
        let built = Built {
            d,
            copier: Weak::new(),
            lease: None,
            on_loop: false,
        };
        map.insert(self.id.clone(), At::Built(built));
    }
}

struct Built {
    d: Arc<CopyDevices>,
    copier: Weak<()>,
    /// The disk's lease while no VM has it, so that no other server attaches the disk.
    lease: Option<FenceToken>,
    /// A VM may have loop B open, going to sleep. Its last pages would pass the live device by. Says
    /// nothing any more once the view is void.
    on_loop: bool,
}

#[derive(Clone)]
pub struct Copies {
    map: Arc<Mutex<HashMap<String, At>>>,
    /// Set and read holding the map, so that no copy slips by.
    closed: Arc<AtomicBool>,
    place: Place,
    /// Where the images are, `<id>.img`.
    disks: PathBuf,
    /// The disks' own, which a move of the VM changes.
    pins: Pins,
}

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
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn new(place: Place, disks: PathBuf, pins: Pins) -> Self {
        Self {
            map: Arc::default(),
            closed: Arc::default(),
            place,
            disks,
            pins,
        }
    }

    /// Where these copies are made.
    pub fn place(&self) -> &Place {
        &self.place
    }

    pub fn img(&self, id: &str) -> PathBuf {
        self.disks.join(format!("{id}.img"))
    }

    /// All that is slow, without the VM's lock, whether the app runs or sleeps. Refused while another
    /// copy of the disk is at work, or anything is left of one.
    pub fn prepare(&self, id: &str) -> Result<AtWork> {
        validate_id(id)?;
        if !self.place.is_of(id) {
            return err(format!("{id} is not a disk of these"));
        }
        let (cancel, alive) = (Cancel::default(), Arc::new(()));
        {
            let mut map = self.map();
            if map.contains_key(id) {
                return err(format!("a copy of {id} is at work"));
            }
            if self.closed.load(Ordering::SeqCst) {
                return err("the server is going down");
            }
            let at = At::Preparing(cancel.clone(), Arc::downgrade(&alive));
            map.insert(id.to_string(), at);
        }
        let mut ended = Ended {
            copies: self.clone(),
            id: Some(id.to_string()),
            made: None,
        };
        if self.place.has(id)? {
            return err(format!("something is left of an earlier copy of {id}"));
        }
        cancel.park(Prepared::new(&self.place, id, &self.img(id), &cancel)?)?;
        ended.id = None;
        Ok(AtWork(alive))
    }

    /// Create the devices of a finished preparation. The copier gets no share in them that would keep
    /// loop B once the copy has given way.
    pub fn build(&self, id: &str) -> Result<Weak<CopyDevices>> {
        let (cancel, copier) = match self.map().get(id) {
            Some(At::Preparing(c, copier)) => (c.clone(), copier.clone()),
            // Prepared it was: whoever gave it up took it out.
            _ => return Err(SubstrateError::CopyGaveWay),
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
        let mut map = self.map();
        let built = Built {
            d,
            copier: match self.closed.load(Ordering::SeqCst) {
                true => Weak::new(),
                false => copier,
            },
            lease: None,
            on_loop: false,
        };
        map.insert(id.to_string(), At::Built(built));
        Ok(weak)
    }

    /// No copy begins any more, and those at work are the sweep's, whatever their copiers do.
    pub fn close(&self) {
        let ids: Vec<String> = {
            let mut map = self.map();
            self.closed.store(true, Ordering::SeqCst);
            for at in map.values_mut() {
                if let At::Built(b) = at {
                    b.copier = Weak::new();
                }
            }
            map.keys().cloned().collect()
        };
        for id in ids {
            self.give_up(&id);
        }
    }

    /// Asked once closed: whether no copy keeps a VM or a loop any more, nor comes to do so. A device
    /// that only a reader keeps doesn't count.
    pub fn over(&self) -> Result<bool> {
        // In this order: one that was being built at the first look has its devices at the second.
        Ok(!self.is_building() && self.place.holding()?.is_empty())
    }

    /// Whether a preparation was taken before it could be given up, and has no devices here yet.
    fn is_building(&self) -> bool {
        let taken = |at: &At| matches!(at, At::Preparing(c, _) if c.is_taken());
        self.map().values().any(taken)
    }

    pub fn devices(&self, id: &str) -> Option<Arc<CopyDevices>> {
        match self.map().get(id) {
            Some(At::Built(b)) => Some(b.d.clone()),
            _ => None,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Whether nothing is left of any copy of `id`, so that another can be prepared.
    pub fn is_clear(&self, id: &str) -> Result<bool> {
        // Whoever ends one forgets it last.
        Ok(!self.map().contains_key(id) && !self.place.has(id)?)
    }

    /// Whether any loop is on the disk: a VM's, a copy's, or one whose last user isn't gone yet.
    pub fn has_loop(&self, id: &str) -> Result<bool> {
        Ok(!Loops::new().bound_to(&self.img(id))?.is_empty())
    }

    /// Give up a preparation, without waiting for it. Whatever else there is of a copy stays.
    pub fn give_up(&self, id: &str) {
        let cancel = match self.map().get(id) {
            Some(At::Preparing(c, _)) => c.clone(),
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

    /// The copier is done, however it went: its preparation is given up, or its view void, so that a
    /// boot before the sweep ends the copy rather than go on to the live device. Waits for nobody, and
    /// touches no later copy of the disk.
    pub fn done(&self, id: &str, at_work: AtWork) {
        let copier = Arc::downgrade(&at_work.0);
        let prepares = match self.map().get(id) {
            Some(At::Preparing(_, c)) => c.ptr_eq(&copier),
            Some(At::Built(b)) if b.copier.ptr_eq(&copier) => {
                b.d.void("its copier is done");
                false
            }
            _ => false,
        };
        if prepares {
            self.give_up(id);
        }
    }

    /// Whether `dev` is the loop of a preparation given up: nobody ever wrote to it or will.
    pub(crate) fn passed_over(&self, id: &str, dev: &str) -> bool {
        match self.map().get(id) {
            Some(At::Preparing(c, _)) => c.is_cancelled() && c.binds(dev),
            _ => false,
        }
    }

    /// An attach has bound `dev` to the disk: from now on it is no preparation's, whatever one that
    /// lost the race for its number still says.
    pub(crate) fn attached(&self, id: &str, dev: &str) {
        if let Some(At::Preparing(c, _)) = self.map().get(id)
            && c.binds(dev)
        {
            c.binding(None);
        }
    }

    /// For an attach: the live device and loop B, once the disk's last user is gone, if a frozen view
    /// is being read. Any other copy gives way, and what is left of an earlier one goes too, and the
    /// attach goes on as if there were none.
    pub(crate) fn attach(&self, id: &str) -> Result<Option<(PathBuf, PathBuf)>> {
        self.give_up(id);
        // The map is let go of before anything that ends a copy.
        let (d, usable) = match self.map().get(id) {
            Some(At::Built(b)) => (Some(b.d.clone()), !b.on_loop && b.d.is_exact()),
            _ => (None, false),
        };
        let Some(d) = d else {
            // What can't be told, or stays without having the disk, is the sweep's to report. If it does
            // have the disk, the attach finds its loop.
            if let Ok(Some(t)) = self.take_over(id)
                && let Some(d) = &t.devices
                && let Err(e @ SubstrateError::DiskInUse { .. }) = d.free_disk(CLOSE_WAIT)
            {
                return Err(e);
            }
            return Ok(None);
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
            // Nobody is to wait or fail for it: whatever stays is the sweep's.
            if let Ok(Some(t)) = self.take_over(id)
                && let Some(d) = &t.devices
            {
                let _ = d.remove_within(Duration::ZERO);
            }
            return Ok(None);
        };
        d.free_disk(CLOSE_WAIT)?;
        match self.map().remove(id) {
            Some(At::Built(b)) => Ok(b.lease),
            _ => Ok(None),
        }
    }

    /// The disks of which something is left that nobody works on.
    pub fn left(&self) -> Result<Vec<String>> {
        let mut ids = self.place.left()?;
        let map = self.map();
        ids.extend(map.keys().cloned());
        ids.sort();
        ids.dedup();
        ids.retain(|id| !map.get(id).is_some_and(At::is_at_work));
        Ok(ids)
    }

    /// Whether somebody works on a copy of `id`, so that its lease isn't for the sweep to take.
    pub fn is_at_work(&self, id: &str) -> bool {
        self.map().get(id).is_some_and(At::is_at_work)
    }

    /// Take over what is left of `id`'s copy, whether this server or one before made it. `None` if
    /// somebody works on it. The caller holds the VM's lock and the disk's lease, which the copy may
    /// have had ([`take_lease`](Self::take_lease)).
    pub fn take_over(&self, id: &str) -> Result<Option<TakenOver>> {
        let old = {
            let mut map = self.map();
            if map.get(id).is_some_and(At::is_at_work) {
                return Ok(None);
            }
            map.insert(id.to_string(), At::Clearing)
        };
        let mut taken = TakenOver {
            copies: self.clone(),
            id: id.to_string(),
            devices: None,
        };
        match old {
            Some(At::Built(b)) => taken.devices = Some(b.d),
            Some(At::Preparing(c, _)) => c.cancel(),
            _ => {}
        }
        if taken.devices.is_none()
            && let Leftover::Devices(d) = self.place.leftover(id, &self.img(id))?
        {
            taken.devices = Some(Arc::from(d));
        }
        Ok(Some(taken))
    }

    /// The disks that have a device of a copy. Asks no disk and no device: a server's start looks here
    /// before it does anything about copies.
    pub fn with_devices(&self) -> Result<Vec<String>> {
        let devices = self.place.devices()?;
        let ids = devices.iter().filter_map(|d| self.place.id_of(d));
        Ok(ids.map(String::from).collect())
    }

    /// The loop process `pid`'s VM is on, or will be on once it is off the live device it has open.
    /// `recorded` is asked first: for a VM no copy touched, this looks at that process alone.
    pub fn loop_of(&self, id: &str, pid: u32, recorded: &Path) -> Result<Option<PathBuf>> {
        if has_open(pid, recorded).unwrap_or(false) {
            return Ok(Some(recorded.to_path_buf()));
        }
        if let Some(d) = self.devices(id)
            && has_open(pid, d.node())?
        {
            return Ok(Some(d.loop_dev().to_path_buf()));
        }
        loop_open_by(pid, &self.img(id))
    }

    /// Hold `dev`, the live device of `id`'s copy or a loop of its image, for a VM that is to be let on
    /// to it or was found there. Before a jailed one's node names it: with nobody holding it the VMM
    /// could free the number, and open what gets it next. Does nothing where pins aren't kept
    /// ([`LocalLoop::keeping_pins`](crate::LocalLoop::keeping_pins)), as do the two below.
    pub fn pin_also(&self, id: &str, dev: &Path) -> Result<()> {
        match self.devices(id) {
            Some(d) if d.node() == dev => self.pins.also_device(id, dev, || d.check_live()),
            _ => self.pins.also_loop(id, dev, &self.img(id)),
        }
    }

    /// [`pin_also`](Self::pin_also) for the loop a VM falls asleep on, unless its caller has `given_up`.
    pub fn pin_loop_unless(&self, id: &str, dev: &Path, given_up: &AtomicBool) -> Result<()> {
        let wanted = || !given_up.load(Ordering::SeqCst);
        self.pins.also_loop_if(id, dev, &self.img(id), wanted)
    }

    /// The VM is on `dev` and nothing in its jail leads elsewhere: let go of what else is held. An
    /// error, and nothing changes, if `dev` isn't held. Writes no page in a move, whose [`There`] or
    /// [`Back`] has the device that was left open still.
    pub fn pin_only(&self, id: &str, dev: &Path) -> Result<()> {
        self.pins.only(id, dev)
    }

    /// The VM is on loop B for good: it stays bound over a server's end, as an attach's loop does. Not
    /// in a pause, as it waits for the I/O in flight.
    pub fn keep_bound(&self, id: &str, dev: &Path) -> Result<()> {
        self.pins.keep_bound(dev, &self.img(id))
    }

    /// The copy is worth nothing. Waits for nobody.
    pub fn void(&self, id: &str, why: &str) {
        if let Some(d) = self.devices(id) {
            d.void(why);
        }
    }

    /// The VM gets up again and may write past the view: the copy is worth nothing from this call on.
    /// Its copier has no say in it any more either, so what is left is the sweep's. The devices, for the
    /// view to be [dropped](CopyDevices::end_view) before the VM runs.
    pub fn void_for_run(&self, id: &str) -> Option<Arc<CopyDevices>> {
        let mut map = self.map();
        let Some(At::Built(b)) = map.get_mut(id) else {
            return None;
        };
        b.d.void("the app got up again on the copier's loop");
        b.copier = Weak::new();
        Some(b.d.clone())
    }

    /// The VM is about to be told to open loop B, or is dead and has closed it. One that gets up again
    /// ends the copy instead ([`void_for_run`](Self::void_for_run)).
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
    pub(super) fn held(&self, id: &str) -> Vec<PathBuf> {
        self.pins.held(id)
    }

    /// A preparation whose thread hangs.
    pub(super) fn pretend_preparing(&self, id: &str, c: Cancel) {
        self.map()
            .insert(id.to_string(), At::Preparing(c, Weak::new()));
    }

    /// A preparation whose copier is at work.
    pub(super) fn pretend_at_work(&self, id: &str, c: Cancel) -> AtWork {
        let alive = Arc::new(());
        let at = At::Preparing(c, Arc::downgrade(&alive));
        self.map().insert(id.to_string(), at);
        AtWork(alive)
    }

    /// The devices of one, for a disk no VM has.
    pub(super) fn pretend_built(&self, d: Arc<CopyDevices>, lease: FenceToken) -> AtWork {
        let alive = Arc::new(());
        let (id, copier) = (d.id.clone(), Arc::downgrade(&alive));
        let built = Built {
            d,
            copier,
            lease: Some(lease),
            on_loop: false,
        };
        self.map().insert(id, At::Built(built));
        AtWork(alive)
    }

    /// That thread has ended.
    pub(super) fn forget(&self, id: &str) {
        self.map().remove(id);
    }
}
