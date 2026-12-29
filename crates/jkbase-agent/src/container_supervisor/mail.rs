//! The mail server (Stalwart) of a `.mail` VM as a supervised process: made ready by
//! [`crate::mailbox::first_boot`], then run like every other layered server.

use super::start::{Spec, off_runtime};
use super::{ContainerSupervisor, ServerManifest, restart_backoff};
use crate::mailbox::{Paths, Run, first_boot, manifest};
use anyhow::{Context, Result, bail};
use jkbase_common::mailbox::MailboxFacts;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{error, info};

/// No tenant server can have it: a `.` is not allowed in their names. The host may reach the mail
/// server's ports; no route may.
pub(crate) const MAIL_SERVER_NAME: &str = "stalwart.mail";

/// Whether something is mounted at `path`, as opposed to a directory of the parent's filesystem.
fn is_mount_point(path: &Path) -> bool {
    let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    match (device(path), path.parent().and_then(device)) {
        (Some(own), Some(parent)) => own != parent,
        _ => false,
    }
}

impl ContainerSupervisor {
    /// Get the mail server up, trying again until it is. Its own task, so that a first boot that
    /// can't get through never holds up the agent, nor lets anything be served instead.
    pub(crate) async fn run_mail_server(
        self: Arc<Self>,
        facts: MailboxFacts,
        lowerdirs: Vec<PathBuf>,
    ) {
        for attempt in 1u32.. {
            match self.start_mail_server(&facts, &lowerdirs).await {
                Ok(()) => return,
                Err(e) => {
                    let wait = restart_backoff(attempt);
                    error!(
                        attempt,
                        ?wait,
                        error = format!("{e:#}"),
                        "mail server not started"
                    );
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    async fn start_mail_server(&self, facts: &MailboxFacts, lowerdirs: &[PathBuf]) -> Result<()> {
        // Spawning degrades to a server without its volume: here that would be an empty, unlocked
        // mail server in memory.
        if !off_runtime(|| is_mount_point(Path::new("/mnt/data"))).await? {
            bail!("no data disk mounted");
        }
        let layer = lowerdirs.first().context("the mail server has no layers")?;
        let paths = Paths::in_vm(layer);
        let spec = |manifest: ServerManifest| Spec {
            name: MAIL_SERVER_NAME.to_string(),
            manifest,
            rootfs_dir: PathBuf::from("/"),
            layers: Some(lowerdirs.to_vec()),
        };
        first_boot::prepare(facts, &paths, |m| self.spawn(spec(m))).await?;

        // The one the supervisor starts again after a crash.
        let serve = spec(manifest(&Run::Serve, facts, &paths));
        info!(port = serve.manifest.port, "starting mail server");
        let process = self.spawn(serve.clone()).await?;
        self.supervise(serve, process);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_directory_is_not_a_mounted_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        assert!(!is_mount_point(&dir.path().join("data")));
        assert!(!is_mount_point(&dir.path().join("absent")));
        assert!(is_mount_point(Path::new("/proc")));
    }
}
