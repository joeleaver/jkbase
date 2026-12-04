//! The host commands a build-network lease runs (`ip`, `iptables`, `sysctl`, `conntrack`, `ss`)
//! and the TAP existence check the seal relies on, behind one seam. Production runs the real
//! tools (stdout discarded: `ss -K` lists what it killed); tests substitute a fake that keeps
//! the JKBUILD rule set and the link table, so the lease lifecycle — above all, that the
//! public-any grant is revoked on every path — is provable without root.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

/// A command's outcome: `true` iff it ran and exited 0 (a spawn failure is `false`).
pub(super) type CmdFuture<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

pub(super) trait NetHost: Send + Sync {
    /// Run `program args` to completion.
    fn run(&self, program: &'static str, args: Vec<String>) -> CmdFuture<'_>;
    /// [`NetHost::run`], blocking — for `NetLease`'s `Drop`, which can't await.
    fn run_blocking(&self, program: &'static str, args: Vec<String>) -> bool;
    /// Whether network device `dev` exists. The seal's proof that a TAP is really gone.
    fn link_exists(&self, dev: &str) -> bool;
}

/// The real host.
pub(super) struct SystemNetHost;

impl NetHost for SystemNetHost {
    fn run(&self, program: &'static str, args: Vec<String>) -> CmdFuture<'_> {
        Box::pin(async move {
            tokio::process::Command::new(program)
                .args(&args)
                .stdout(std::process::Stdio::null())
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false)
        })
    }

    fn run_blocking(&self, program: &'static str, args: Vec<String>) -> bool {
        std::process::Command::new(program)
            .args(&args)
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn link_exists(&self, dev: &str) -> bool {
        Path::new("/sys/class/net").join(dev).exists()
    }
}

/// `&["a", "b"]` → the owned argv [`NetHost::run`] takes.
pub(super) fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}
