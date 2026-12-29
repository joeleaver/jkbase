//! Where a pass is and what it has counted, in one file replaced whole: the two always agree.

use crate::{Path, Stop, failed};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;

/// Far above what [`MAX_PROJECTS`] take.
const MAX_FILE: u64 = 64 << 20;

/// Bounds the memory, the file and the output.
pub const MAX_PROJECTS: usize = 50_000;

#[derive(Clone, Copy)]
pub enum Form {
    UnsignedTrailer,
    Signed,
    SignedTrailer,
    /// No SDK is known to send it: a store takes nothing for granted.
    Unsigned,
}

impl Form {
    pub const ALL: [Form; 4] = [
        Form::UnsignedTrailer,
        Form::Signed,
        Form::SignedTrailer,
        Form::Unsigned,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Form::UnsignedTrailer => "unsigned with trailer",
            Form::Signed => "signed",
            Form::SignedTrailer => "signed with trailer",
            Form::Unsigned => "unsigned without trailer",
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Counts {
    pub looked: u64,
    /// Pieces and their bytes as stored, by [`Form`].
    pub framed: [(u64, u64); 4],
    pub errors: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Position {
    stores: Vec<u8>,
    /// Unix time.
    pub started: u64,
    pub stops: u64,
    pub done: bool,
    /// All pieces are counted by name, which comes before the first is read.
    pub counted: bool,
    pub pieces: u64,
    /// The steps that listing the directories takes while the pieces are read.
    pub listings: u64,
    /// The place in the counting or the reading, as [`crate::walk`] keeps it: hashes, no names.
    pub at: Vec<u64>,
    pub projects: BTreeMap<String, Counts>,
}

impl Position {
    pub fn new(stores: &Path, now: u64) -> Self {
        Self {
            stores: stores.as_os_str().as_encoded_bytes().to_vec(),
            started: now,
            stops: 0,
            done: false,
            counted: false,
            pieces: 0,
            listings: 0,
            at: crate::walk::START.to_vec(),
            projects: BTreeMap::new(),
        }
    }

    pub fn project(&mut self, id: &str) -> Result<&mut Counts, Stop> {
        if !self.projects.contains_key(id) {
            if self.projects.len() == MAX_PROJECTS {
                return Err(Stop::Failed("more projects than it can keep".into()));
            }
            self.projects.insert(id.to_string(), Counts::default());
        }
        Ok(self.projects.get_mut(id).expect("just made"))
    }
}

/// The position file's directory, held open, and its name in it.
pub struct Place {
    dir: OwnedFd,
    name: OsString,
}

impl Place {
    /// Refuses one in the stores, or where another user could put something in its place.
    pub fn new(file: &Path, stores: &OwnedFd) -> Result<Self, Stop> {
        let name = file
            .file_name()
            .ok_or_else(|| Stop::Failed("the position is not a file's path".into()))?;
        let parent = match file.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let what = "the position file's folder";
        let parent = parent.canonicalize().map_err(|e| failed(what, e))?;
        let stores = fs::fstat(stores).map_err(|e| failed("the stores", e))?;
        // By inode, for a second way to the same folder.
        for dir in parent.ancestors() {
            let m = dir.symlink_metadata().map_err(|e| failed(what, e))?;
            if (m.dev(), m.ino()) == (stores.st_dev, stores.st_ino) {
                return Err(Stop::Failed("the position file lies in the stores".into()));
            }
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = fs::open(&parent, flags, Mode::empty()).map_err(|e| failed(what, e))?;
        let m = fs::fstat(&dir).map_err(|e| failed(what, e))?;
        if m.st_uid != rustix::process::geteuid().as_raw() || m.st_mode & 0o022 != 0 {
            return Err(Stop::Failed(format!("{what} can be written to by others")));
        }
        Ok(Self {
            dir,
            name: name.to_os_string(),
        })
    }

    /// `None` if there is none yet. Anything that isn't a position in `stores` is refused, so
    /// never overwritten.
    pub fn load(&self, stores: &Path) -> Result<Option<Position>, Stop> {
        let what = "the position file";
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match fs::openat(&self.dir, &self.name, flags, Mode::empty()) {
            Err(Errno::NOENT) => return Ok(None),
            f => f.map_err(|e| failed(what, e))?,
        };
        let m = fs::fstat(&file).map_err(|e| failed(what, e))?;
        let mut bytes = Vec::new();
        if FileType::from_raw_mode(m.st_mode) == FileType::RegularFile {
            let mut file = File::from(file).take(MAX_FILE);
            file.read_to_end(&mut bytes).map_err(|e| failed(what, e))?;
        }
        let p: Position = serde_json::from_slice(&bytes)
            .map_err(|_| Stop::Failed("the position file holds no position".into()))?;
        let ids = p
            .projects
            .keys()
            .all(|id| crate::walk::is_project(id.as_bytes()));
        if p.stores != stores.as_os_str().as_encoded_bytes() || !ids {
            return Err(Stop::Failed("the position is of other stores".into()));
        }
        Ok(Some(p))
    }

    pub fn save(&self, p: &Position) -> Result<(), Stop> {
        self.replace(p)
            .map_err(|e| failed("saving the position", e))
    }

    fn replace(&self, p: &Position) -> std::io::Result<()> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        // A free name: what has it already is another's, or left by a run that was killed.
        let mut n = 0;
        let (scratch, mut file) = loop {
            let mut scratch = self.name.clone();
            scratch.push(format!(".new{n}"));
            match fs::openat(&self.dir, &scratch, flags, mode) {
                Err(Errno::EXIST) if n < 99 => n += 1,
                file => break (scratch, File::from(file?)),
            }
        };
        let replaced = serde_json::to_vec(p)
            .map_err(std::io::Error::from)
            .and_then(|bytes| file.write_all(&bytes))
            .and_then(|()| file.sync_all())
            .and_then(|()| Ok(fs::renameat(&self.dir, &scratch, &self.dir, &self.name)?));
        if replaced.is_err() {
            let _ = fs::unlinkat(&self.dir, &scratch, AtFlags::empty());
        }
        replaced?;
        Ok(fs::fsync(&self.dir)?)
    }
}
