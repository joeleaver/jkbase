//! A jail's limits, and whether a process is in it as asked.

use super::Jail;
use super::ram::{self, RamFiles};
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use tokio::sync::Mutex;

impl Jail {
    pub(super) fn limits(&self) -> [(&'static str, String); 4] {
        [
            ("memory.max", self.config.memory_max_bytes.to_string()),
            ("memory.swap.max", self.config.swap_max_bytes.to_string()),
            ("cpu.max", self.config.cpu_max.clone()),
            ("pids.max", self.config.pids_max.to_string()),
        ]
    }

    /// P0-JAIL-3: what the kernel says, not what we asked for.
    pub(super) fn verify(&self, pid: u32) -> Result<()> {
        self.verify_process(pid)?;
        crate::own_sockets::verify(pid)?;
        self.verify_limits()
    }

    /// What nobody can put right later: who it runs as, where, and what it may write.
    pub(super) fn verify_process(&self, pid: u32) -> Result<()> {
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits"))?;
        ensure!(
            file_size_limited(&limits),
            "Firecracker may write files of any size"
        );
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        let uid = self.config.uid;
        ensure!(
            runs_as(&status, uid),
            "Firecracker doesn't run as uid {uid}"
        );
        let procs = std::fs::read_to_string(self.layout.cgroup_dir.join("cgroup.procs"))
            .context("read the jail's cgroup")?;
        ensure!(
            procs.lines().any(|l| l == pid.to_string()),
            "Firecracker is not in its cgroup"
        );
        Ok(())
    }

    fn verify_limits(&self) -> Result<()> {
        for (file, want) in self.limits() {
            let got = std::fs::read_to_string(self.layout.cgroup_dir.join(file))
                .with_context(|| format!("read the jail's {file}"))?;
            ensure!(
                got.trim() == want,
                "the jail's {file} is {:?}, not {want:?}",
                got.trim()
            );
        }
        Ok(())
    }

    /// Have a VM of an earlier server under this one's limits, which may be others by now, or still be
    /// raised for a snapshot nobody waits for any more. That one's files are emptied first
    /// (P0-JAIL-RAM-2). Blocks.
    pub(super) fn settle(&mut self) -> Result<()> {
        self.settle_with(RamFiles::find(&self.layout.chroot_root)?)
    }

    fn settle_with(&mut self, files: Option<RamFiles>) -> Result<()> {
        ram::empty_leftovers(files.as_ref())?;
        for (file, value) in self.limits() {
            std::fs::write(self.layout.cgroup_dir.join(file), &value)
                .with_context(|| format!("set the jail's {file} to {value:?}"))?;
        }
        self.verify_limits()?;
        let files = files.filter(|_| self.config.ram_snapshots);
        self.ram = files.map(|f| Arc::new(Mutex::new(f)));
        Ok(())
    }
}

/// Whether a `/proc/<pid>/limits` has both the soft and the hard limit on a file's size.
pub(super) fn file_size_limited(limits: &str) -> bool {
    let line = limits.lines().find_map(|l| l.strip_prefix("Max file size"));
    line.is_some_and(|l| {
        let mut values = l.split_whitespace().map(|v| v.parse::<u64>().is_ok());
        values.next() == Some(true) && values.next() == Some(true)
    })
}

/// All four ids (real, effective, saved, filesystem) of a `/proc/<pid>/status` are `uid`, for user
/// and group, and no supplementary group is left.
pub(super) fn runs_as(status: &str, uid: u32) -> bool {
    let line = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
    };
    let uid = uid.to_string();
    let all =
        |ids: Option<Vec<&str>>| ids.is_some_and(|v| v.len() == 4 && v.iter().all(|i| *i == uid));
    all(line("Uid:"))
        && all(line("Gid:"))
        && line("Groups:").is_some_and(|g| g.iter().all(|i| *i == uid))
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
