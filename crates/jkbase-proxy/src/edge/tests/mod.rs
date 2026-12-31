//! Edge resolution against real trees on disk: what it answers, and everything it must refuse
//! or leave to the VM.

mod body_tests;
mod read_tests;
mod resolve_tests;

use super::beneath;
use super::disk::{self, Charge};
use super::limits::{ReadLimits, ReadLimitsConfig};
use super::request::EdgeRequest;
use super::resolve::{AnswerBody, Declined, EdgeAnswer, Resolved, Sources, resolve};
use super::tables::TableCache;
use jkbase_common::served_deployment::ServedDeployment;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

/// A hosting root in a fresh temp folder, removed on drop.
pub(super) struct Hosting {
    pub(super) dir: PathBuf,
    pub(super) fd: OwnedFd,
}

impl Hosting {
    pub(super) fn new(tag: &str) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("edge-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = beneath::open_base(&dir).unwrap();
        Self { dir, fd }
    }

    /// `<project>/deployments/v<version>`, created.
    pub(super) fn tree(&self, project: &str, version: u64) -> PathBuf {
        let t = self
            .dir
            .join(project)
            .join("deployments")
            .join(format!("v{version}"));
        std::fs::create_dir_all(&t).unwrap();
        t
    }
}

impl Drop for Hosting {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn write(path: &Path, body: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

pub(super) fn served(version: u64) -> ServedDeployment {
    ServedDeployment {
        deployment_id: "0123456789abcdef0123456789abcdef".to_string(),
        version,
        activated_at: 1_700_000_000,
    }
}

pub(super) fn get(path: &str) -> EdgeRequest {
    request("GET", path, &[], None)
}

pub(super) fn request(
    method: &str,
    path_and_query: &str,
    headers: &[(&str, &str)],
    site: Option<&str>,
) -> EdgeRequest {
    let mut b = hyper::Request::builder().method(method).uri(path_and_query);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    EdgeRequest::from_request(&b.body(()).unwrap(), site)
}

pub(super) fn run(h: &Hosting, project: &str, version: u64, req: &EdgeRequest) -> Resolved {
    // A cache of its own: the trees here change under one deployment id, as real ones never do.
    let from = Sources {
        tables: &TableCache::default(),
        indexes: None,
    };
    resolve(h.fd.as_fd(), &from, project, &served(version), req)
}

/// The answer, panicking on a decline.
pub(super) fn answer(r: Resolved) -> EdgeAnswer {
    match r {
        Resolved::Answer(a) => a,
        Resolved::Vm(why) => panic!("declined: {why:?}"),
    }
}

pub(super) fn declined(r: Resolved) -> Declined {
    match r {
        Resolved::Vm(why) => why,
        Resolved::Answer(a) => panic!("answered {} instead of declining", a.status),
    }
}

pub(super) fn body(a: EdgeAnswer) -> Vec<u8> {
    match a.body {
        AnswerBody::Empty => Vec::new(),
        AnswerBody::Text(t) => t.as_bytes().to_vec(),
        AnswerBody::File { file, start, len } => {
            let limits = ReadLimits::new(ReadLimitsConfig::default());
            let mut out = vec![0u8; len as usize];
            let n = disk::charged(&limits.project("t"), Charge::Data, |d| {
                file.read_at(d, &mut out, start)
            })
            .unwrap();
            out.truncate(n);
            out
        }
    }
}
