//! Room on the live server's disk: a full one stops every project, and a hostile tenant chose how
//! many files a restore writes and how large.
//!
//! - **An estimate up front**, so a restore that can't fit is refused before its first part. It
//!   counts blocks, not lengths (a one-byte object takes a whole one), and [`PER_FILE`] for each
//!   file's inode and name: a million tiny objects need gigabytes. It is only an estimate, as
//!   filesystems differ and others write to the disk too.
//! - **The free space itself, as it goes**, is what protects the disk. A part starts only if it
//!   and all in flight fit above [`SPARE_BYTES`]; if they don't, it waits for those, so room for
//!   the largest one alone is enough. A part that doesn't fit alone stops the restore.
//! - **A watch while parts are in flight**: a part can take minutes, and others may eat the
//!   spare meanwhile. Once half is gone the restore stops.
//!
//! Stopping leaves whole parts in staging, which a rerun reuses, and changes nothing live.

use crate::build_disk_budget::{blocks_to_bytes, statvfs};
use anyhow::{Result, bail};
use std::path::Path;
use std::time::Duration;

/// Never the restore's to use: the control store grows while the replaced files are counted, and
/// the server needs room to start.
pub(in crate::offsite) const SPARE_BYTES: u64 = 1 << 30;
/// The same for inodes, which run out by themselves on ext4.
pub(in crate::offsite) const SPARE_FILES: u64 = 16 << 10;
/// A file's inode and directory entry, rounded up: 200,000 segments took 691 bytes each on xfs
/// besides their blocks.
pub(in crate::offsite) const PER_FILE: u64 = 1 << 10;
/// Files a part has while it is fetched: itself, its sealed copy and that one's directory.
const FILES_IN_FLIGHT: u64 = 3;
/// How often the watch looks.
const LOOK: Duration = Duration::from_secs(1);

/// What a filesystem has left for us.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Free {
    pub(crate) bytes: u64,
    /// Inodes; `None` where the filesystem has no fixed number to report (btrfs).
    pub(crate) files: Option<u64>,
    /// What a file's size is rounded up to.
    pub(crate) block: u64,
}

impl Free {
    pub(crate) fn at(path: &Path) -> Result<Self> {
        let st = statvfs(path)?;
        Ok(Self {
            bytes: blocks_to_bytes(st.f_bavail, st.f_frsize)?,
            files: (st.f_files > 0).then_some(st.f_favail),
            block: st.f_frsize.max(1),
        })
    }
}

/// Bytes on disk, and files. Sizes come out of a copy, so sums saturate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::offsite) struct Need {
    pub(in crate::offsite) bytes: u64,
    pub(in crate::offsite) files: u64,
}

impl Need {
    pub(in crate::offsite) fn plus(self, o: Need) -> Need {
        Need {
            bytes: self.bytes.saturating_add(o.bytes),
            files: self.files.saturating_add(o.files),
        }
    }

    pub(in crate::offsite) fn minus(self, o: Need) -> Need {
        Need {
            bytes: self.bytes.saturating_sub(o.bytes),
            files: self.files.saturating_sub(o.files),
        }
    }
}

/// What a file of `len` bytes takes, in blocks of `block`.
pub(in crate::offsite) fn on_disk(len: u64, block: u64) -> u64 {
    len.div_ceil(block)
        .saturating_mul(block)
        .saturating_add(PER_FILE)
}

/// What the parts still to fetch need, fetched one by one if there is no room for more at once.
#[derive(Debug, Default)]
pub(in crate::offsite) struct Estimate {
    opened: Need,
    /// The largest sealed copy: each is on disk until its part is opened.
    sealed: u64,
}

impl Estimate {
    pub(in crate::offsite) fn add(&mut self, data: u64, sealed: u64, block: u64) {
        self.opened = self.opened.plus(Need {
            bytes: on_disk(data, block),
            files: 1,
        });
        self.sealed = self.sealed.max(on_disk(sealed, block));
    }

    pub(in crate::offsite) fn total(&self) -> Need {
        if self.opened.files == 0 {
            return Need::default();
        }
        self.opened.plus(Need {
            bytes: self.sealed,
            files: FILES_IN_FLIGHT - 1,
        })
    }
}

/// The disk a restore stages on.
#[derive(Clone, Copy)]
pub(in crate::offsite) struct Room<'a> {
    probe: &'a dyn Fn(&Path) -> Result<Free>,
    root: &'a Path,
    /// What the restore itself writes after the parts.
    later: u64,
    pub(in crate::offsite) block: u64,
}

impl<'a> Room<'a> {
    pub(in crate::offsite) fn new(
        probe: &'a dyn Fn(&Path) -> Result<Free>,
        root: &'a Path,
    ) -> Result<Self> {
        Ok(Self {
            probe,
            root,
            later: 0,
            block: probe(root)?.block,
        })
    }

    /// The same disk, `later` bytes of it spoken for.
    pub(in crate::offsite) fn keeping(self, later: u64) -> Self {
        Self { later, ..self }
    }

    /// What fetching a file takes at its height: sealed and opened, both on disk.
    pub(in crate::offsite) fn to_fetch(self, data: u64, sealed: u64) -> Need {
        Need {
            bytes: on_disk(data, self.block).saturating_add(on_disk(sealed, self.block)),
            files: FILES_IN_FLIGHT,
        }
    }

    /// Whether `need` fits above the spare: `None`, or what is short.
    fn short(&self, need: Need) -> Result<Option<String>> {
        let free = (self.probe)(self.root)?;
        let bytes = need
            .bytes
            .saturating_add(self.later)
            .saturating_add(SPARE_BYTES);
        let files = need.files.saturating_add(SPARE_FILES);
        Ok(if free.bytes < bytes {
            Some(format!("{bytes} bytes free, there are {}", free.bytes))
        } else {
            free.files
                .filter(|f| *f < files)
                .map(|f| format!("{files} inodes free, there are {f}"))
        })
    }

    pub(in crate::offsite) fn has(&self, need: Need) -> Result<bool> {
        Ok(self.short(need)?.is_none())
    }

    /// Refuse if `need` doesn't fit.
    pub(in crate::offsite) fn ensure(&self, need: Need) -> Result<()> {
        if let Some(short) = self.short(need)? {
            bail!(
                "the restore needs {short}. Nothing live was changed: make room and run it again"
            );
        }
        Ok(())
    }

    /// Refuse once others have taken half the spare. Not sooner: at the limit, what the estimate
    /// is off by would stop a restore that fits.
    pub(in crate::offsite) fn not_low(&self) -> Result<()> {
        let free = (self.probe)(self.root)?;
        if free.bytes < self.later.saturating_add(SPARE_BYTES / 2)
            || free.files.is_some_and(|f| f < SPARE_FILES / 2)
        {
            bail!(
                "stopped before the disk is full: something else is using it up. \
                 Nothing live was changed: make room and run it again"
            );
        }
        Ok(())
    }

    /// Look until the disk runs low; returns why to stop.
    pub(in crate::offsite) async fn watch(&self) -> anyhow::Error {
        loop {
            tokio::time::sleep(LOOK).await;
            if let Err(e) = self.not_low() {
                return e;
            }
        }
    }
}
