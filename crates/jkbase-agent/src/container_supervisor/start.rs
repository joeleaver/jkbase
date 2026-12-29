//! Starting a server's process, apart from everything that has to go on meanwhile.
//!
//! A start makes directories, mounts and executes, and the data disk may keep any of these waiting
//! for as long as it likes. So each one runs on a thread of its own: it holds neither the list of
//! servers nor a runtime worker, of which a VM with one CPU has one.
//!
//! - **One start per server at a time** ([`ManagedServer::starting`]), and none beside a live
//!   process. One that hangs is waited for, not tried again.
//! - **What it started belongs to somebody**: to its server; if that is to be replaced by now, it is
//!   killed there and the next one waits for its end; with nobody left to own it, it is killed.

use super::spawn::{spawn_server_chroot, spawn_server_layered};
use super::{ContainerSupervisor, ManagedServer, ServerManifest};
use crate::log_sink::LogSink;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::process::Child;
use tracing::{error, info};

/// The supervised servers. Locked only to read and change what is in memory: never while the disk
/// is touched, and, as its guard can't cross an `await`, never while anything is waited for.
pub(super) type Servers = Mutex<Vec<ManagedServer>>;

pub(super) fn lock(servers: &Servers) -> MutexGuard<'_, Vec<ManagedServer>> {
    servers.lock().unwrap_or_else(|p| p.into_inner())
}

/// What a server's process is started from.
#[derive(Clone)]
pub(super) struct Spec {
    pub name: String,
    pub manifest: ServerManifest,
    /// See [`ManagedServer`] on these two.
    pub rootfs_dir: PathBuf,
    pub layers: Option<Vec<PathBuf>>,
}

/// Starts a process. May take as long as the disk does.
pub(super) type Spawn = dyn Fn(&Spec) -> Result<Child> + Send + Sync;

pub(super) fn spawner(logs: Arc<LogSink>) -> Arc<Spawn> {
    Arc::new(move |s| match &s.layers {
        Some(layers) => spawn_server_layered(&s.name, &s.manifest, layers, &logs),
        None => spawn_server_chroot(&s.name, &s.manifest, &s.rootfs_dir, &logs),
    })
}

/// Run `work`, which may wait for the disk, off the runtime's workers.
pub(crate) async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.context("work on the disk ended early")
}

/// A thread for one start, inside the runtime, which the process and its log readers need. Not of
/// the runtime's pool: that has a limit, which work that hangs could fill.
fn on_a_thread(work: impl FnOnce() + Send + 'static) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("start-server".into())
        .spawn(move || {
            let _inside = runtime.enter();
            work();
        })
        .context("no thread to start a server with")?;
    Ok(())
}

impl ContainerSupervisor {
    pub(super) fn servers(&self) -> MutexGuard<'_, Vec<ManagedServer>> {
        lock(&self.servers)
    }

    /// Begin to start `server`, whose last process is gone. How it went is on the server once it
    /// isn't `starting` any more.
    pub(super) fn begin_start(&self, server: &mut ManagedServer) {
        debug_assert!(server.process.is_none() && !server.starting);
        server.starting = true;
        server.replacing = false;
        server.start_error = None;
        server.next_turn(None); // visitors wait for the start
        let spec = Spec {
            name: server.name.clone(),
            manifest: server.manifest.clone(),
            rootfs_dir: server.rootfs_dir.clone(),
            layers: server.layers.clone(),
        };
        let (spawn, servers) = (self.spawn.clone(), Arc::downgrade(&self.servers));
        let begun = on_a_thread(move || {
            let mut start = Start {
                servers,
                name: spec.name.clone(),
                ended: None,
            };
            start.ended = Some(spawn(&spec));
        });
        if let Err(e) = begun {
            server.started(Err(e));
        }
    }

    /// Start a process that isn't in the list, or not yet. It is the caller's; if that has gone
    /// away meanwhile, it is killed.
    pub(super) async fn spawn(&self, spec: Spec) -> Result<Child> {
        let spawn = self.spawn.clone();
        let (tell, told) = tokio::sync::oneshot::channel();
        on_a_thread(move || {
            if let Err(Ok(unowned)) = tell.send(spawn(&spec)) {
                kill(unowned);
            }
        })?;
        told.await.context("the start ended early")?
    }
}

/// A start under way. Dropped, it tells the server how it `ended`, a panic included: else the server
/// would be `starting` for good.
struct Start {
    servers: Weak<Servers>,
    name: String,
    ended: Option<Result<Child>>,
}

impl Drop for Start {
    fn drop(&mut self) {
        let ended = self.ended.take();
        let ended = ended.unwrap_or_else(|| Err(anyhow::anyhow!("the start panicked")));
        hand_over(&self.servers, &self.name, ended);
    }
}

fn hand_over(servers: &Weak<Servers>, name: &str, started: Result<Child>) {
    let servers = servers.upgrade();
    let mut servers = servers.as_deref().map(lock);
    let owner = (servers.iter_mut())
        .flat_map(|s| s.iter_mut())
        .find(|s| s.name == name && s.starting);
    match (owner, started) {
        (Some(server), started) => server.started(started),
        (None, Ok(unowned)) => kill(unowned),
        (None, Err(_)) => {}
    }
}

/// The runtime reaps it, as it does any child that is dropped.
fn kill(mut process: Child) {
    let _ = process.start_kill();
}

impl ManagedServer {
    /// The start begun last has ended.
    fn started(&mut self, started: Result<Child>) {
        self.starting = false;
        match started {
            // Asked for after this start began, so it was started from what is out of date.
            Ok(mut process) if self.replacing => {
                info!(server = %self.name, "server is to be replaced: stopping the one just started");
                let _ = process.start_kill();
                self.process = Some(process);
            }
            Ok(process) => {
                info!(server = %self.name, attempt = self.restart_count, "restarted server");
                self.set_process(process);
            }
            Err(e) => {
                error!(server = %self.name, attempt = self.restart_count, error = %e, "failed to restart server; retrying after backoff");
                self.start_error = Some(e);
                self.readiness.mark_exited(); // lets those waiting go
            }
        }
    }
}

#[cfg(test)]
mod tests;
