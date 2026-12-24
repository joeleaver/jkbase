//! What a server that died left of a copy: found by name, believed only by its tables. The devices are
//! taken over as they are, never for a copy: the VM that runs on them moves on, and they are removed.

use super::*;
use crate::loops::deleted;

/// The major number of loop devices.
const LOOP_MAJOR: &str = "7:";

/// What is known of one id's devices.
pub enum Leftover {
    None,
    /// The live device is there, as it was made. Its frozen view is void.
    Devices(Box<CopyDevices>),
    /// No live device, so no VM: there was only a frozen one, or a device without a table yet, and
    /// it is removed.
    Removed,
}

impl Place {
    /// The id a device's name is for, if this place would name it so.
    pub fn id_of<'a>(&self, device: &'a str) -> Option<&'a str> {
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
                    ids.extend(validate_id(&name).is_ok().then_some(name));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Take over what is left of a copy of `img`. An error if anything isn't what this place makes:
    /// then nothing was touched. The caller holds the disk's lease, and nobody else copies this disk.
    pub fn leftover(&self, id: &str, img: &Path) -> Result<Leftover> {
        validate_id(id)?;
        let (live_name, frozen_name) = (self.live(id), self.frozen(id));
        let mut removed = false;
        for name in [&live_name, &frozen_name] {
            // Killed between creating it and its table. It maps nothing, and nobody can have it open.
            if dm::is_blank(name)? {
                dm::remove(name)?;
                removed = true;
            }
        }
        let live = dm::lookup(&live_name)?;
        // Its server may have died between loading the failing table and swapping it in.
        dm::clear_waiting(&frozen_name)?;
        let frozen = dm::lookup(&frozen_name)?;
        let b = match &live {
            Some(d) if d.target.kind == "snapshot-origin" => {
                Some(loop_on(&d.target.params, img, &live_name)?)
            }
            Some(d) => return err(format!("{live_name} is a {}", d.target.kind)),
            None => None,
        };
        let mut snapshot = match &frozen {
            Some(d) if d.target.kind == "snapshot" => {
                let p: Vec<&str> = d.target.params.split_whitespace().collect();
                let [origin, area, "N", _] = p[..] else {
                    return err(format!("{frozen_name} is another snapshot"));
                };
                match (&live, &b) {
                    (Some(l), Some(_)) if l.target.params == origin => {}
                    (None, None) => drop(loop_on(origin, img, &frozen_name)?),
                    _ => return err(format!("{frozen_name} is over another disk")),
                }
                let path = self.area(id);
                let c = loop_on(area, &path, &frozen_name)?;
                let ino = backing(&c.held)?;
                Some((c, Area { path, ino }))
            }
            // Dropping it was begun.
            Some(d) if d.target.kind == "error" => None,
            Some(d) => return err(format!("{frozen_name} is a {}", d.target.kind)),
            None => None,
        };
        let (Some(live), Some(b)) = (live, b) else {
            if let Some(d) = frozen {
                drop_view(&frozen_name, &d.target, &mut snapshot)?;
                removed = true;
            }
            self.clear_area(id)?;
            return Ok(if removed {
                Leftover::Removed
            } else {
                Leftover::None
            });
        };
        if snapshot.is_none() {
            if frozen.is_some() {
                remove(&frozen_name)?;
            }
            self.clear_area(id)?;
        }
        Ok(Leftover::Devices(Box::new(CopyDevices {
            id: id.to_string(),
            img: img.to_path_buf(),
            ino: backing(&b.held)?,
            b,
            loops: Loops::new(),
            live_name,
            node: live.node()?,
            live,
            frozen_name,
            frozen: frozen.map_or_else(Target::default, |d| d.target),
            watch: None,
            snapshot: Mutex::new(snapshot),
            view: Mutex::new(View::Void("its server died".into())),
        })))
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
