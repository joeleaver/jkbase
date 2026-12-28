//! What a server that died left of a copy: found by name, believed only by its tables. The devices are
//! taken over as they are, never for a copy: the VM that runs on them moves on, and they are removed.

use super::removal::drop_view;
use super::*;
use crate::loops::deleted;
use crate::writer::{Fate, fate};

/// The major number of loop devices.
const LOOP_MAJOR: &str = "7:";

/// What is known of one id's devices.
pub enum Leftover {
    None,
    /// The live device is there, as it was made. Its frozen view is void.
    Devices(Box<CopyDevices>),
    /// No live device, so no VM: there was only a frozen one, or one not finished, and it is removed.
    Removed,
}

impl Place {
    /// The id a device's name is for, if this place would name it so and it is one of its disks.
    pub fn id_of<'a>(&self, device: &'a str) -> Option<&'a str> {
        self.readable(device).filter(|id| self.is_of(id))
    }

    /// Whether `id`'s disk is one of this place's.
    pub fn is_of(&self, id: &str) -> bool {
        (self.owns)(Some(id))
    }

    fn readable<'a>(&self, device: &'a str) -> Option<&'a str> {
        let rest = device.strip_prefix(self.prefix)?;
        let id = rest
            .strip_prefix("live:")
            .or_else(|| rest.strip_prefix("frozen:"))?;
        validate_id(id).ok().map(|()| id)
    }

    /// The ids that have a device or an area.
    pub fn left(&self) -> Result<Vec<String>> {
        let mut ids: Vec<String> = Vec::new();
        for d in self.devices()? {
            ids.extend(self.id_of(&d).map(String::from));
        }
        match std::fs::read_dir(&self.areas) {
            Ok(dir) => {
                for e in dir {
                    let name = e?.file_name().to_string_lossy().into_owned();
                    ids.extend((validate_id(&name).is_ok() && self.is_of(&name)).then_some(name));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// The devices that keep a loop, and perhaps a VM.
    pub(super) fn holding(&self) -> Result<Vec<String>> {
        Ok(self.holding_of(self.devices()?, dm::lookup))
    }

    pub(super) fn holding_of(
        &self,
        mut names: Vec<String>,
        look: impl Fn(&str) -> Result<Option<Device>>,
    ) -> Vec<String> {
        names.retain(|n| (self.owns)(self.readable(n)) && self.holds(n, &look(n)));
        names
    }

    /// A frozen device whose table is the failing one holds nothing, whoever has it open. One that
    /// can't be told counts as holding.
    pub(super) fn holds(&self, name: &str, now: &Result<Option<Device>>) -> bool {
        match now {
            Ok(None) => false,
            Ok(Some(d)) if d.target.kind == "error" => {
                self.id_of(name).is_none_or(|id| name != self.frozen(id))
            }
            _ => true,
        }
    }

    /// A disk that has a snapshot's area, if any does. A VM that can't leave its live device has none
    /// any more, so it is in no other disk's way.
    pub fn with_area(&self) -> Result<Option<String>> {
        let dirs = match std::fs::read_dir(&self.areas) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            dirs => dirs?,
        };
        for dir in dirs {
            let dir = dir?;
            if dir.path().join("area").try_exists()? {
                return Ok(Some(dir.file_name().to_string_lossy().into_owned()));
            }
        }
        Ok(None)
    }

    /// Whether anything is there by `id`'s names, whoever's it is. Asks the kernel's device-mapper
    /// nothing, as most ids never had a copy.
    pub fn has(&self, id: &str) -> Result<bool> {
        if self.area(id).parent().is_some_and(Path::exists) {
            return Ok(true);
        }
        let (live, frozen) = (self.live(id), self.frozen(id));
        Ok(self.devices()?.iter().any(|d| *d == live || *d == frozen))
    }

    /// Take over what is left of a copy of `img` and remove it, waiting only so long for whoever has
    /// the live device open. The caller holds the VM's lock, and nobody else copies this disk.
    pub fn clear(&self, id: &str, img: &Path, wait: Duration) -> Result<()> {
        match self.leftover(id, img)? {
            Leftover::Devices(d) => d.remove_within(wait),
            Leftover::None | Leftover::Removed => Ok(()),
        }
    }

    /// Take over what is left of a copy of `img`. An error if the live device isn't what this place
    /// makes: then it wasn't touched. Waits for nobody. If there is a live device, nothing is written
    /// to any disk either, as a server's start comes through here. The caller holds the VM's lock.
    pub fn leftover(&self, id: &str, img: &Path) -> Result<Leftover> {
        validate_id(id)?;
        if !self.has(id)? {
            return Ok(Leftover::None);
        }
        let (live_name, frozen_name) = (self.live(id), self.frozen(id));
        let mut removed = self.unfinished(&live_name, id, img)?;
        let live = dm::lookup(&live_name)?;
        let b = match &live {
            Some(d) => Some(self.checked(&live_name, id, img, &d.target)?.0),
            None => None,
        };
        let frozen = (|| {
            removed |= self.unfinished(&frozen_name, id, img)?;
            let Some(d) = dm::lookup(&frozen_name)? else {
                return Ok(None);
            };
            // Dropping it was begun: it maps nothing any more.
            if d.target.kind == "error" {
                match remove(&frozen_name, id, Instant::now()) {
                    // Beside a live device it goes with that, or later.
                    Err(e) if live.is_none() => return Err(e),
                    _ => removed = true,
                }
                return Ok(None);
            }
            let (origin, area) = self.checked(&frozen_name, id, img, &d.target)?;
            if let Some(b) = &b
                && b.number()? != origin.number()?
            {
                return err(format!("{frozen_name} is over another loop"));
            }
            let c = area.expect("a snapshot has one");
            let ino = backing(&c.held)?;
            let path = self.area(id);
            Ok(Some((d.target, (Some(c), Area { path, ino }))))
        })();
        let (Some(live), Some(b)) = (live, b) else {
            if let Some((made, on)) = frozen? {
                let mut snapshot = Some(on);
                let gone = drop_view(&frozen_name, &made, &mut snapshot, Instant::now());
                if let Some((_, area)) = snapshot {
                    area.keep();
                }
                gone?;
                removed = true;
            }
            self.clear_area(id)?;
            return Ok(match removed {
                true => Leftover::Removed,
                false => Leftover::None,
            });
        };
        // The VM on the live device isn't to suffer from a frozen one that can't be told.
        let (frozen, stray) = match frozen {
            Ok(f) => (f, None),
            Err(e) => (None, Some(e.to_string())),
        };
        let (made, mut snapshot) = frozen.unzip();
        // An area no device is on any more goes with the rest.
        let path = self.area(id);
        if snapshot.is_none()
            && stray.is_none()
            && let Ok(ino) = identity(&path)
        {
            snapshot = Some((None, Area { path, ino }));
        }
        Ok(Leftover::Devices(Box::new(CopyDevices {
            id: id.to_string(),
            img: img.to_path_buf(),
            ino: backing(&b.held)?,
            node: live.node()?,
            b,
            loops: Loops::new(),
            live_name,
            live,
            frozen_name,
            frozen: made.unwrap_or_default(),
            watch: None,
            stray,
            removed: AtomicBool::new(false),
            snapshot: Mutex::new(snapshot),
            view: Mutex::new(View::Void("its server died".into())),
        })))
    }

    /// Take back what a server killed inside a call left of `name`: a table that waits, if it is one
    /// we load, and a device that never had one. Whether the device is gone.
    fn unfinished(&self, name: &str, id: &str, img: &Path) -> Result<bool> {
        if let Some(t) = dm::waiting(name)? {
            // What the frozen view is swapped for when it is dropped.
            if t.kind != "error" || name != self.frozen(id) {
                self.checked(name, id, img, &t)?;
            }
            dm::clear_waiting(name)?;
        }
        // It maps nothing.
        let blank = dm::is_blank(name)?;
        if blank {
            remove(name, id, Instant::now())?;
        }
        Ok(blank)
    }

    /// The loops under a table, held, if it is the one this place gives `name` for `img`: the disk's,
    /// and for a snapshot its area's.
    fn checked(
        &self,
        name: &str,
        id: &str,
        img: &Path,
        t: &Target,
    ) -> Result<(Loop, Option<Loop>)> {
        let p: Vec<&str> = t.params.split_whitespace().collect();
        match (t.kind.as_str(), &p[..]) {
            ("snapshot-origin", [b]) if name == self.live(id) => Ok((loop_on(b, img, name)?, None)),
            ("snapshot", [b, c, "N", _]) if name == self.frozen(id) => Ok((
                loop_on(b, img, name)?,
                Some(loop_on(c, &self.area(id), name)?),
            )),
            _ => err(format!("{name} is not one of ours: {t:?}")),
        }
    }

    /// Delete an area no device is on. Its loop unbound itself with its last user.
    fn clear_area(&self, id: &str) -> Result<()> {
        let path = self.area(id);
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let _ = std::fs::remove_dir(path.parent().expect("an area is in its id's directory"));
        Ok(())
    }
}

/// The loop a table names, held open, if it is on `file` or on what was `file` until it was deleted.
/// Opened first and then looked at, so that its number stays its own.
fn loop_on(number: &str, file: &Path, name: &str) -> Result<Loop> {
    let Some(minor) = number
        .strip_prefix(LOOP_MAJOR)
        .filter(|m| m.parse::<u32>().is_ok())
    else {
        return err(format!("{name} is over {number}, not a loop"));
    };
    let dev = PathBuf::from(format!("/dev/loop{minor}"));
    let held = File::open(&dev)?;
    let same = identity(file).is_ok_and(|i| backing(&held).is_ok_and(|b| b == i));
    let l = Loop { dev, held };
    if l.number()? == number
        && (same || {
            let on = Loops::new().backing_file(&l.dev.to_string_lossy())?;
            on.is_some_and(|f| deleted(file).is_ok_and(|d| Path::new(&f) == d))
        })
    {
        return Ok(l);
    }
    err(format!("{name} is not over {}", file.display()))
}

/// Which of the loops on `img` process `pid` has open: where its VM's disk is.
pub fn loop_open_by(pid: u32, img: &Path) -> Result<Option<PathBuf>> {
    for dev in Loops::new().bound_to(img)? {
        let dev = PathBuf::from(dev);
        if has_open(pid, &dev)? {
            return Ok(Some(dev));
        }
    }
    Ok(None)
}

/// [`has_open`], of a VM that may have died: one proven dead has nothing open. A live one that can't be
/// looked at is an error, and so is one that isn't done exiting.
pub fn has_open_still(pid: u32, starttime: u64, dev: &Path) -> Result<bool> {
    let open = has_open(pid, dev);
    // Only now, so that it can't have died in between.
    match fate(pid, starttime)? {
        Fate::Gone => Ok(false),
        Fate::Exiting => err(format!("process {pid} is still exiting")),
        Fate::Runs => open,
    }
}

/// Whether `pid` has the block device `dev` open, by device number: a path can be another's by now.
pub fn has_open(pid: u32, dev: &Path) -> Result<bool> {
    let want = std::fs::metadata(dev)?.rdev();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        // Closed while we looked, or not a file.
        if std::fs::metadata(fd?.path()).is_ok_and(|m| want != 0 && m.rdev() == want) {
            return Ok(true);
        }
    }
    Ok(false)
}
