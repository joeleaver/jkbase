//! The compressed copies of static files (static-edge design, Part A): the thread that has them
//! made, and the child it starts for each file.

use crate::disk_io_priority::OPS_CGROUP;
use jkbase_common::storage::project_reserved_bytes;
use jkbase_control::store::Store;
use jkbase_proxy::edge::{self, Maker, Program, Room, StaticEdge};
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
    let (dir, store) = (data_dir.to_path_buf(), store.clone());
    let room = Box::new(move |project: &str| {
        let most = store.get_quota(project)?.storage_bytes_max;
        let disk = fs_room::statvfs(&dir)?;
        Ok(Room {
            bytes: most.saturating_sub(project_reserved_bytes(&dir, project)),
            disk_full: disk.f_bavail as u64 * 100 < disk.f_blocks as u64 * DISK_FREE_PERCENT,
        })
    });
    let maker = match Maker::new(edge, &data_dir.join("hosting"), program, room) {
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
    // The children inherit it.
    if let Err(e) = jkbase_pace::priority::lower_this_thread() {
        return error!(error = %e, "static files are not compressed: the thread can't be lowered");
    }
    loop {
        if !maker.round() {
            std::thread::sleep(EVERY);
        }
    }
}
