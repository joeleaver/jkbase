//! The disks under a file system, and how long each has been busy.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// By a disk's kernel name, the milliseconds since boot in which it had a request to serve.
pub type Busy = BTreeMap<String, u64>;

/// `None` if it can't be told for every disk under `dev`, a file system's device number.
pub fn busy_ms(dev: u64) -> Option<Busy> {
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let device = Path::new("/sys/dev/block").join(format!("{major}:{minor}"));
    let mut found = Busy::new();
    under(&device, &mut found)?;
    Some(found)
}

/// Down through partitions, md, LVM and other dm devices to what lies on nothing else.
fn under(device: &Path, found: &mut Busy) -> Option<()> {
    let mut device = device.canonicalize().ok()?;
    if device.join("partition").exists() {
        device.pop();
    }
    let mut whole = true;
    if let Ok(slaves) = fs::read_dir(device.join("slaves")) {
        for slave in slaves {
            whole = false;
            under(&slave.ok()?.path(), found)?;
        }
    }
    if whole {
        // Switched off, its numbers stand still and it would always look quiet.
        let counted = fs::read_to_string(device.join("queue/iostats")).ok()?;
        if counted.trim() != "1" {
            return None;
        }
        // Field 10, `io_ticks` (the kernel's Documentation/block/stat.rst).
        let stat = fs::read_to_string(device.join("stat")).ok()?;
        let busy = stat.split_whitespace().nth(9)?.parse().ok()?;
        found.insert(device.file_name()?.to_str()?.to_string(), busy);
    }
    Some(())
}
