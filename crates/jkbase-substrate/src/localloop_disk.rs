//! [`LocalLoop`] — the node-local [`DataDiskProvider`]: per-project data disks as
//! ext4 image files bound to loop devices. Advertises [`Caps::NODE_LOCAL_RWO`] —
//! read-write-once is enforced only within a single host, so the factory refuses
//! it as the data-disk backend for a multi-node cluster.
//!
//! **This is the highest-risk role: a false "exclusive" attach is silent
//! multi-writer corruption.** `attach_rwo` therefore gates on a persisted holder
//! record: if a prior writer's process is still alive it REFUSES
//! ([`SubstrateError::RwoUnsafe`]) and the caller must cold-boot. Then, record or not, it
//! waits until the kernel has no loop left on the image (`loops.rs`), and only then attaches.
//!
//! The holder PID recorded is the attaching process (the lifecycle owner of the
//! microVM). On the deployed platform Firecracker children are killed with
//! jkbase-server by the systemd cgroup, so "owner dead ⇒ writer dead" holds; the
//! restore-path-fence card refines this to track the Firecracker PID directly.

use crate::disk_copy::{Copies, Place, has_open};
use crate::loops::Loops;
use crate::new_image;
use crate::pins::Pins;
use crate::writer::{pid_holds, process_alive_with_identity, process_starttime};
use crate::{
    Backend, BlockDevice, Caps, DataDiskProvider, Ensured, FenceToken, Result, SubstrateError,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long [`DataDiskProvider::close_pin`] waits for the disk's pages.
const CLOSE_WAIT: Duration = Duration::from_secs(30);

pub struct LocalLoop {
    dir: PathBuf,
    loops: Loops,
    /// What is attached, held open: until the VM has the disk open, or, where pins are kept, until it
    /// is dead. The copies have the same ones, as a copy moves the VM.
    pins: Pins,
    close_wait: Duration,
    /// The copies being taken of these disks. They give way to everything below.
    copies: Copies,
}

/// The current read-write-once holder of a disk, persisted beside its image.
struct Holder {
    /// PID of the process that owns the writer (checked for liveness on preempt).
    pid: u32,
    /// Start time of `pid` (jiffies since boot, `/proc/<pid>/stat` field 22) at the
    /// moment the holder was written. Pins the liveness check to the SAME process
    /// incarnation so a recycled PID (the kernel handing `pid` to an unrelated
    /// process) doesn't read as "prior writer still alive" and wedge the disk in
    /// `RwoUnsafe`. `0` means UNKNOWN — a legacy 4-line holder written before this
    /// field existed — and falls back to the PID-only check.
    pid_starttime: u64,
    /// Fence token the holder presented (epoch + issuing source), for diagnostics
    /// and the restore-path fence.
    epoch: u64,
    source_id: String,
    /// The loop device the image is bound to (`/dev/loopN`).
    loop_dev: String,
}

/// Ids become filenames; reject traversal so a disk id can't escape the dir.
pub(crate) fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(SubstrateError::Backend(format!(
            "invalid data-disk id {id:?} (must be a plain id)"
        )))
    }
}

pub(crate) async fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new(cmd)
        .args(args)
        .output()
        .await
        .map_err(|e| SubstrateError::Backend(format!("{cmd}: {e}")))?;
    if !out.status.success() {
        return Err(SubstrateError::Backend(format!(
            "{cmd} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl LocalLoop {
    /// Open (creating if absent) a data-disk provider rooted at `dir`. The areas of its disks' copies
    /// are beside it.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let areas = dir.as_ref().with_file_name("disk-areas");
        Self::open_with(dir, Place::new(areas))
    }

    /// As [`open`](Self::open), its copies made at `place`.
    pub fn open_with(dir: impl AsRef<Path>, place: Place) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let pins = Pins::new(Loops::new(), false);
        Ok(Self {
            copies: Copies::new(place, dir.clone(), pins.clone()),
            dir,
            loops: Loops::new(),
            pins,
            close_wait: CLOSE_WAIT,
        })
    }

    /// Keep each loop pinned for as long as its VM runs, against a VMM that turns on its host: alone
    /// on its loop it could unbind it, wait until the number is another disk's, and open that. With
    /// the pin the kernel puts the unbinding off (`loop_dev.rs`).
    ///
    /// Closing the pin is then what writes the disk's pages: see [`DataDiskProvider::close_pin`].
    pub fn keeping_pins(self) -> Self {
        let pins = Pins::new(self.loops.clone(), true);
        self.with_pins(pins)
    }

    /// Before anything is attached: the copies are to have the same ones.
    fn with_pins(mut self, pins: Pins) -> Self {
        self.copies = Copies::new(self.copies.place().clone(), self.dir.clone(), pins.clone());
        self.pins = pins;
        self
    }

    pub fn keeps_pins(&self) -> bool {
        self.pins.keeps()
    }

    /// Close what is held of `id`'s disk: see [`Pins::close`].
    async fn unpin(&self, id: &str) -> std::result::Result<(), String> {
        self.pins.close(id).await
    }

    /// `work` on the copies, which blocks, off the async threads.
    async fn on_copies<T: Send + 'static>(
        &self,
        id: &str,
        work: impl FnOnce(&Copies, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (copies, id) = (self.copies.clone(), id.to_string());
        tokio::task::spawn_blocking(move || work(&copies, &id))
            .await
            .map_err(|e| SubstrateError::Backend(format!("a disk copy: {e}")))?
    }

    fn img_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.img"))
    }
    fn holder_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.holder"))
    }

    fn read_holder(&self, id: &str) -> Option<Holder> {
        let body = std::fs::read_to_string(self.holder_path(id)).ok()?;
        let lines: Vec<&str> = body.lines().collect();
        // Two on-disk layouts, disambiguated by line count: the current 5-line
        // (pid, pid_starttime, epoch, source_id, loop_dev) and the legacy 4-line
        // (pid, epoch, source_id, loop_dev) written before start-time tracking. A
        // legacy record is read with pid_starttime=0 (UNKNOWN), preserving the prior
        // PID-only liveness behaviour for holders already on disk in production.
        match lines.as_slice() {
            [pid, pid_starttime, epoch, source_id, loop_dev] => Some(Holder {
                pid: pid.trim().parse().ok()?,
                // Lenient: a corrupt start time degrades to 0=UNKNOWN (PID-only liveness)
                // rather than failing the whole parse — returning None here would make
                // attach_rwo see "no holder" and SKIP the exclusivity gate (fail-open).
                pid_starttime: pid_starttime.trim().parse().unwrap_or(0),
                epoch: epoch.trim().parse().ok()?,
                source_id: source_id.to_string(),
                loop_dev: loop_dev.to_string(),
            }),
            [pid, epoch, source_id, loop_dev] => Some(Holder {
                pid: pid.trim().parse().ok()?,
                pid_starttime: 0,
                epoch: epoch.trim().parse().ok()?,
                source_id: source_id.to_string(),
                loop_dev: loop_dev.to_string(),
            }),
            _ => None,
        }
    }

    fn write_holder(&self, id: &str, h: &Holder) -> Result<()> {
        // Write atomically (temp + rename) so a crash mid-write never leaves a
        // truncated holder that `read_holder` would parse as "no holder" — which
        // would make the next attach skip the exclusivity/liveness gate. The temp
        // name carries our PID so a crash mid-write leaves a `{id}.holder.tmp.{pid}`
        // that the boot-time orphan sweep reaps.
        let body = format!(
            "{}\n{}\n{}\n{}\n{}",
            h.pid, h.pid_starttime, h.epoch, h.source_id, h.loop_dev
        );
        let dest = self.holder_path(id);
        let tmp = self
            .dir
            .join(format!("{id}.holder.tmp.{}", std::process::id()));
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }
}

#[async_trait]
impl DataDiskProvider for LocalLoop {
    async fn ensure(&self, id: &str, size_bytes: u64) -> Result<Ensured> {
        validate_id(id)?;
        let img = self.img_path(id);
        if tokio::fs::try_exists(&img).await? {
            // Idempotent: an existing disk keeps its data; never reformat, never shrink.
            // Grow = extend the (sparse) backing file only — the host never parses the guest
            // fs; the agent grows ext4 online to the new device size at its next mount.
            // The size first: a disk that doesn't grow is never opened for writing, which a copy
            // of it takes as a sign that somebody else may have written.
            if tokio::fs::metadata(&img).await?.len() >= size_bytes {
                return Ok(Ensured::Unchanged);
            }
            // A copy's devices have the old size. Its lease, if it had one, is the caller's by now.
            self.on_copies(id, |c, id| c.end(id)).await?;
            let f = tokio::fs::OpenOptions::new().write(true).open(&img).await?;
            f.set_len(size_bytes).await?;
            f.sync_all().await?;
            return Ok(Ensured::Grown);
        }
        if let Some(p) = img.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        new_image::create(&img, size_bytes).await?;
        Ok(Ensured::Created)
    }

    async fn exists(&self, id: &str) -> Result<bool> {
        validate_id(id)?;
        Ok(tokio::fs::try_exists(self.img_path(id))
            .await
            .unwrap_or(false))
    }

    async fn attach_rwo(&self, id: &str, token: &FenceToken) -> Result<BlockDevice> {
        validate_id(id)?;
        let img = self.img_path(id);
        if !tokio::fs::try_exists(&img).await.unwrap_or(false) {
            return Err(SubstrateError::NotFound(id.to_string()));
        }
        // Exclusivity gate. If a prior writer is still alive, REFUSE — the caller
        // must cold-boot rather than risk a second writer on the same disk.
        if let Some(h) = self.read_holder(id)
            && process_alive_with_identity(h.pid, h.pid_starttime)
        {
            return Err(SubstrateError::RwoUnsafe {
                scope: id.to_string(),
            });
        }
        // Whatever the record says, a boot waits until the disk's last user has let go. That goes by
        // what the kernel has bound to the image.
        let _ = self.unpin(id).await;
        let holder = |loop_dev: String| {
            let pid = std::process::id();
            Holder {
                pid,
                pid_starttime: process_starttime(pid).unwrap_or(0),
                epoch: token.epoch,
                source_id: token.source_id.clone(),
                loop_dev,
            }
        };
        // A new loop would pass by the view that is being read. The record names loop B, as the VM
        // ends up there.
        if let Some((path, b)) = self.on_copies(id, |c, id| c.attach(id)).await? {
            // Held as a loop is, so that its number can't become another device's either. Loop B is the
            // copy's to hold, which the VM on the live device keeps from ending.
            let live = path.clone();
            self.on_copies(id, move |c, id| c.pin_also(id, &live))
                .await?;
            self.write_holder(id, &holder(b.to_string_lossy().into_owned()))?;
            return Ok(BlockDevice { path });
        }
        let pass = |dev: &str| self.copies.passed_over(id, dev);
        self.loops.let_go(id, &img, &pass).await?;
        // Bind a fresh loop device read-write.
        let dev = run("losetup", &["--find", "--show", img.to_str().unwrap()])
            .await?
            .trim()
            .to_string();
        // Held open from here, and seen to be this image's, before anybody is told of it.
        self.copies.attached(id, &dev);
        let pin = self.loops.pin(&dev, &img).await?;
        self.pins.hold(id, Path::new(&dev), pin)?;
        self.write_holder(id, &holder(dev.clone()))?;
        Ok(BlockDevice {
            path: PathBuf::from(dev),
        })
    }

    async fn set_writer_pid(&self, id: &str, token: &FenceToken, pid: u32) -> Result<()> {
        validate_id(id)?;
        // Only the current holder may refine the writer pid; if our token no longer
        // matches the persisted holder we've been fenced.
        match self.read_holder(id) {
            Some(h) if h.epoch == token.epoch && h.source_id == token.source_id => {
                // Re-pin the liveness identity to the NEW pid's incarnation; if it's
                // already gone (None) record 0 so the holder falls back to PID-only.
                let pid_starttime = process_starttime(pid).unwrap_or(0);
                let opened = pid_holds(pid, &h.loop_dev);
                self.write_holder(
                    id,
                    &Holder {
                        pid,
                        pid_starttime,
                        ..h
                    },
                )?;
                // From here the writer's own descriptor keeps the number, if the writer is to be trusted.
                if opened && !self.pins.keeps() {
                    let _ = self.unpin(id).await;
                }
                Ok(())
            }
            _ => Err(SubstrateError::Fenced {
                scope: id.to_string(),
            }),
        }
    }

    async fn set_writer_loop(&self, id: &str, token: &FenceToken, dev: &Path) -> Result<()> {
        validate_id(id)?;
        match self.read_holder(id) {
            Some(h) if h.epoch == token.epoch && h.source_id == token.source_id => {
                let loop_dev = dev.to_string_lossy().into_owned();
                self.write_holder(id, &Holder { loop_dev, ..h })
            }
            _ => Err(SubstrateError::Fenced {
                scope: id.to_string(),
            }),
        }
    }

    async fn adopt_writer(
        &self,
        id: &str,
        token: &FenceToken,
        loop_dev: &str,
        fc_pid: u32,
        fc_starttime: u64,
    ) -> Result<()> {
        validate_id(id)?;
        let img = self.img_path(id);
        if !tokio::fs::try_exists(&img).await.unwrap_or(false) {
            return Err(SubstrateError::NotFound(id.to_string()));
        }
        // (c) The writer must be the SAME live incarnation the caller verified. Reject a
        // starttime of 0 outright (never inherit read_holder's legacy PID-only fallback —
        // that is precisely what defeats PID reuse): re-adoption demands a pinned identity.
        if fc_starttime == 0 || !process_alive_with_identity(fc_pid, fc_starttime) {
            return Err(SubstrateError::RwoUnsafe {
                scope: id.to_string(),
            });
        }
        // (a) Fresh kernel read: `loop_dev` must STILL back THIS image. Re-querying the
        // kernel (not trusting the persisted holder) catches a loop device that was torn
        // down / rebound under us across the restart.
        let backing = run("losetup", &["-j", img.to_str().unwrap()]).await?;
        let still_backs = backing
            .lines()
            .filter_map(|l| l.split(':').next())
            .any(|dev| dev == loop_dev);
        if !still_backs {
            return Err(SubstrateError::RwoUnsafe {
                scope: id.to_string(),
            });
        }
        // From here the loop stays this image's, whatever its writer does. If the adoption is refused
        // below, the pin is closed as any other: once the writer is dead.
        let dev = PathBuf::from(loop_dev);
        self.on_copies(id, move |c, id| c.pin_also(id, &dev))
            .await?;
        // (b) `fc_pid` must actually hold `loop_dev` open — proves it is the real writer,
        // not merely a live process that happens to carry the right pid+starttime. Or a copy's live
        // device over that loop, which the server before left it on: the sweep brings it back.
        let on_live = || {
            self.copies.devices(id).is_some_and(|d| {
                d.loop_dev() == Path::new(loop_dev) && has_open(fc_pid, d.node()).unwrap_or(false)
            })
        };
        if pid_holds(fc_pid, loop_dev) {
            // One that a copy bound, if the server before died right after the move back.
            let dev = PathBuf::from(loop_dev);
            self.on_copies(id, move |c, id| c.keep_bound(id, &dev))
                .await?;
        } else if on_live() {
            self.on_copies(id, |c, id| match c.devices(id) {
                Some(d) => c.pin_also(id, d.node()),
                None => Err(SubstrateError::CopyGaveWay),
            })
            .await?;
        } else {
            return Err(SubstrateError::RwoUnsafe {
                scope: id.to_string(),
            });
        }
        // Re-pin: overwrite the holder with the fresh epoch/source + the verified writer,
        // keeping the UNCHANGED, kernel-confirmed loop_dev. No losetup attach/detach.
        self.write_holder(
            id,
            &Holder {
                pid: fc_pid,
                pid_starttime: fc_starttime,
                epoch: token.epoch,
                source_id: token.source_id.clone(),
                loop_dev: loop_dev.to_string(),
            },
        )
    }

    async fn close_pin(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let closed = tokio::time::timeout(self.close_wait, self.unpin(id)).await;
        let written = closed.map_err(|_| SubstrateError::DiskInUse {
            scope: id.to_string(),
            by: "its own pages, still being written".into(),
            waited: self.close_wait,
        })?;
        written.map_err(|e| SubstrateError::Backend(format!("write out the disk of '{id}': {e}")))
    }

    async fn detach(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let _ = self.unpin(id).await;
        if let Some(h) = self.read_holder(id) {
            // The record is a hint: the loop is unbound only if it is this disk's.
            let _ = self.loops.release(&h.loop_dev, &self.img_path(id)).await;
            let _ = std::fs::remove_file(self.holder_path(id));
        }
        Ok(())
    }

    fn copies_of(&self, _: &str) -> Option<&Copies> {
        Some(&self.copies)
    }

    fn all_copies(&self) -> Vec<&Copies> {
        vec![&self.copies]
    }

    async fn destroy(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        // First, or a live device that is held here would be waited for in vain. That the end of the copy
        // may still refuse opens no gap: a caller has proven the VM dead before, so nobody is left who
        // could use a number that is let go of.
        let _ = self.unpin(id).await;
        self.on_copies(id, |c, id| c.end(id)).await?;
        self.detach(id).await?;
        // The image IS the tenant's data: a failed unlink must surface, so project teardown
        // keeps the id tombstoned (never re-registrable) until a retry removes it. Absent ⇒ done.
        for path in [self.img_path(id), self.holder_path(id)] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        new_image::clear(&self.img_path(id))
    }
}

impl Backend for LocalLoop {
    fn backend_name(&self) -> &str {
        "localloop"
    }
    fn caps(&self) -> Caps {
        Caps::NODE_LOCAL_RWO
    }
}

#[cfg(test)]
mod tests;
