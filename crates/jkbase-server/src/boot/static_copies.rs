//! The compressed copies of static files (static-edge design, Part A): the thread that has them
//! made, and the child it starts for each file.

use crate::disk_io_priority::OPS_CGROUP;
use anyhow::{Context, Result};
use jkbase_common::storage::project_reserved_bytes;
use jkbase_control::store::Store;
use jkbase_pace::priority;
use jkbase_proxy::edge::{self, CopiesHost, Maker, Program, Room, StaticEdge};
use jkbase_substrate::fs_room;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{error, info};

const CHILD: &str = "compress-static";
/// How soon a new deployment is noticed.
const EVERY: Duration = Duration::from_secs(10);
/// Copies are made only while the host's disk is emptier than this: builds and databases go first.
const DISK_FREE_PERCENT: u64 = 15;

/// Become the child and end, if this process was started as one.
pub(crate) fn run_if_child() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some(CHILD) {
        std::process::exit(edge::compress_child(args));
    }
}

struct Projects {
    data_dir: PathBuf,
    store: Store,
}

impl CopiesHost for Projects {
    fn owner(&self, project: &str) -> Result<String> {
        let found = self.store.get_project(project)?;
        let owner = found.context("no such project")?.tenant_id;
        // One from before accounts is on its own.
        Ok(owner.unwrap_or_else(|| format!("project {project}")))
    }

    fn room(&self, project: &str) -> Result<Room> {
        let most = self.store.get_quota(project)?.storage_bytes_max;
        let disk = fs_room::statvfs(&self.data_dir)?;
        Ok(Room {
            bytes: most.saturating_sub(project_reserved_bytes(&self.data_dir, project)),
            disk_full: disk.f_bavail as u64 * 100 < disk.f_blocks as u64 * DISK_FREE_PERCENT,
        })
    }
}

/// Without it the edge sends files as they are: a host that can't confine the work doesn't do it.
pub(crate) fn start(edge: &StaticEdge, data_dir: &Path, store: &Store) {
    let cgroup = Path::new("/sys/fs/cgroup").join(OPS_CGROUP);
    if !cgroup.join("cgroup.procs").exists() {
        error!(cgroup = %cgroup.display(), "static files are not compressed: no cgroup for it");
        return;
    }
    let program = Program {
        // This very program, also once a deploy has replaced the file.
        path: PathBuf::from("/proc/self/exe"),
        args: vec![CHILD.into()],
        cgroup: Some(cgroup),
    };
    let host = Box::new(Projects {
        data_dir: data_dir.to_path_buf(),
        store: store.clone(),
    });
    let maker = match Maker::new(edge, &data_dir.join("hosting"), program, host) {
        Ok(maker) => maker,
        Err(e) => return error!(error = %e, "static files are not compressed"),
    };
    let thread = std::thread::Builder::new().name("static-copies".into());
    match thread.spawn(move || run(maker)) {
        Ok(_) => info!("static files are compressed in the background"),
        Err(e) => error!(error = %e, "static files are not compressed: no thread"),
    }
}

fn run(mut maker: Maker) {
    // The children inherit it. Not the idle I/O class: they and this thread change the file system.
    let lowered =
        priority::lower_this_thread().and_then(|()| priority::normal_io_for_this_thread());
    if let Err(e) = lowered {
        return error!(error = %e, "static files are not compressed: the thread can't be lowered");
    }
    loop {
        if !maker.round() {
            std::thread::sleep(EVERY);
        }
    }
}
