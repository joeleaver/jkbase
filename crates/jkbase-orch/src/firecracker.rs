use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::net::UnixStream;

/// Firecracker's answers are a few KiB at most.
const MAX_ANSWER: usize = 1 << 20;

pub struct FirecrackerClient {
    socket_path: PathBuf,
    /// The process every connection has to end at, if [pinned](Self::pinned).
    pid: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct BootSource {
    pub kernel_image_path: String,
    pub boot_args: String,
}

#[derive(Debug, Serialize)]
pub struct Drive {
    pub drive_id: String,
    pub path_on_host: String,
    pub is_root_device: bool,
    pub is_read_only: bool,
}

#[derive(Debug, Serialize)]
pub struct MachineConfig {
    pub vcpu_count: u32,
    pub mem_size_mib: u32,
}

#[derive(Debug, Serialize)]
pub struct NetworkInterface {
    pub iface_id: String,
    pub guest_mac: String,
    pub host_dev_name: String,
}

#[derive(Debug, Serialize)]
pub struct VsockConfig {
    pub guest_cid: u32,
    pub uds_path: String,
}

#[derive(Debug, Serialize)]
struct ActionBody {
    action_type: String,
}

#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub fault_message: Option<String>,
}

/// Firecracker answered, and with an error: it is alive and did look at the request.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

impl FirecrackerClient {
    pub fn new(socket_path: &Path) -> Self {
        Self {
            socket_path: socket_path.to_owned(),
            pid: None,
        }
    }

    /// A client for a socket in a directory the VMM can write: every connection must end at
    /// process `pid`, which made the socket. Otherwise a symlink put in its place would send the
    /// host's requests to another VM's Firecracker.
    pub fn pinned(socket_path: &Path, pid: u32) -> Self {
        Self {
            socket_path: socket_path.to_owned(),
            pid: Some(pid),
        }
    }

    /// The same socket under the same rule, for a pause.
    pub(crate) fn api(&self) -> crate::pause::Api {
        crate::pause::Api {
            socket: self.socket_path.clone(),
            pid: self.pid,
        }
    }

    /// One request. A [pinned](Self::pinned) VMM may be the attacker's, so its answer also has a
    /// deadline: a long one where Firecracker writes or reads the guest's whole memory.
    async fn request(&self, method: &str, path: &str, body: Option<String>) -> Result<String> {
        if self.pid.is_none() {
            return self.exchange(method, path, body).await;
        }
        let limit = std::time::Duration::from_secs(match path {
            "/snapshot/load" => 300,
            // On a busy disk these wait for the guest's writes. `vm::snapshot` gives up long before,
            // unless a snapshot on the disk keeps growing; this ends one that is made to grow for ever.
            "/snapshot/create" | "/vm" => 3600,
            // Starting reads the kernel, from a disk that may be busy.
            "/actions" => 60,
            _ => 10,
        });
        tokio::time::timeout(limit, self.exchange(method, path, body))
            .await
            .with_context(|| format!("Firecracker didn't answer {path} in {limit:?}"))?
    }

    /// Whether it accepts connections yet: the socket's file is there a moment before that.
    pub(crate) async fn listens(&self) -> Result<bool> {
        let refused = |e: &std::io::Error| e.kind() == std::io::ErrorKind::ConnectionRefused;
        match self.connect().await {
            Err(e) if e.downcast_ref().is_some_and(refused) => Ok(false),
            connected => connected.map(|_| true),
        }
    }

    async fn connect(&self) -> Result<UnixStream> {
        // The jailer's socket can sit deeper than sun_path allows; `UdsAddr` reaches the same
        // inode through a short name (see `crate::uds`). Held until the connect returns.
        let addr = crate::uds::UdsAddr::resolve(&self.socket_path).with_context(|| {
            format!(
                "failed to address Firecracker socket at {}",
                self.socket_path.display()
            )
        })?;
        let stream = UnixStream::connect(addr.path()).await.with_context(|| {
            format!(
                "failed to connect to Firecracker socket at {}",
                self.socket_path.display()
            )
        })?;

        if let Some(pid) = self.pid {
            let peer = stream.peer_cred().context("who answers the socket")?.pid();
            anyhow::ensure!(
                peer.and_then(|p| u32::try_from(p).ok()) == Some(pid),
                "the socket at {} is answered by {peer:?}, not by Firecracker {pid}",
                self.socket_path.display()
            );
        }

        Ok(stream)
    }

    async fn exchange(&self, method: &str, path: &str, body: Option<String>) -> Result<String> {
        let io = TokioIo::new(self.connect().await?);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .context("HTTP handshake with Firecracker failed")?;

        tokio::spawn(conn);

        let body_bytes = body.unwrap_or_default();
        let req = Request::builder()
            .method(method)
            .uri(format!("http://localhost{path}"))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(Full::new(Bytes::from(body_bytes)))
            .context("failed to build request")?;

        let resp = sender
            .send_request(req)
            .await
            .context("failed to send request to Firecracker")?;

        let status = resp.status();
        let body = Limited::new(resp.into_body(), MAX_ANSWER)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("failed to read response body: {e}"))?
            .to_bytes();
        let body_str = String::from_utf8_lossy(&body).to_string();

        if !status.is_success() {
            let detail = serde_json::from_str::<ApiError>(&body_str)
                .ok()
                .and_then(|e| e.fault_message)
                .unwrap_or(body_str.clone());
            return Err(Refused(format!("Firecracker API error ({status}): {detail}")).into());
        }

        Ok(body_str)
    }

    async fn put(&self, path: &str, body: &impl Serialize) -> Result<()> {
        let json = serde_json::to_string(body)?;
        self.request("PUT", path, Some(json)).await?;
        Ok(())
    }

    pub async fn set_machine_config(&self, config: &MachineConfig) -> Result<()> {
        self.put("/machine-config", config)
            .await
            .context("failed to set machine config")
    }

    /// PUT a **custom CPU template** (`/cpu-config`) — a pre-boot CPUID/MSR modifier set
    /// that masks features from the guest. Unlike a static template it has no host-model
    /// permission gate, so it applies on any CPU; a modifier that clears a bit already
    /// absent on the host is a harmless no-op. Must be set before `InstanceStart`.
    pub async fn set_cpu_config(&self, template: &serde_json::Value) -> Result<()> {
        self.put("/cpu-config", template)
            .await
            .context("failed to set custom CPU template")
    }

    pub async fn set_boot_source(&self, boot: &BootSource) -> Result<()> {
        self.put("/boot-source", boot)
            .await
            .context("failed to set boot source")
    }

    pub async fn set_drive(&self, drive: &Drive) -> Result<()> {
        self.put(&format!("/drives/{}", drive.drive_id), drive)
            .await
            .context("failed to set drive")
    }

    pub async fn set_network_interface(&self, iface: &NetworkInterface) -> Result<()> {
        self.put(&format!("/network-interfaces/{}", iface.iface_id), iface)
            .await
            .context("failed to set network interface")
    }

    pub async fn set_vsock(&self, vsock: &VsockConfig) -> Result<()> {
        self.put("/vsock", vsock)
            .await
            .context("failed to set vsock")
    }

    pub async fn start(&self) -> Result<()> {
        let action = ActionBody {
            action_type: "InstanceStart".to_string(),
        };
        let json = serde_json::to_string(&action)?;
        self.request("PUT", "/actions", Some(json))
            .await
            .context("failed to start instance")?;
        Ok(())
    }

    pub async fn pause_vm(&self) -> Result<()> {
        let json = serde_json::to_string(&serde_json::json!({"state": "Paused"}))?;
        self.request("PATCH", "/vm", Some(json))
            .await
            .context("failed to pause VM")?;
        Ok(())
    }

    pub async fn create_snapshot(&self, snapshot_path: &str, mem_file_path: &str) -> Result<()> {
        #[derive(Serialize)]
        struct SnapshotCreate {
            snapshot_type: String,
            snapshot_path: String,
            mem_file_path: String,
        }
        self.put(
            "/snapshot/create",
            &SnapshotCreate {
                snapshot_type: "Full".to_string(),
                snapshot_path: snapshot_path.to_string(),
                mem_file_path: mem_file_path.to_string(),
            },
        )
        .await
        .context("failed to create snapshot")
    }

    /// Load a snapshot. When `resume` is false the VM is loaded **paused**, so the
    /// caller can repoint drives ([`patch_drive`](Self::patch_drive)) — e.g. to a
    /// freshly-fenced data device — before [`resume_vm`](Self::resume_vm) lets the
    /// guest run again.
    pub async fn load_snapshot(
        &self,
        snapshot_path: &str,
        mem_file_path: &str,
        resume: bool,
    ) -> Result<()> {
        let body = serde_json::json!({
            "snapshot_path": snapshot_path,
            "mem_backend": {
                "backend_type": "File",
                "backend_path": mem_file_path
            },
            "resume_vm": resume
        });
        let json = serde_json::to_string(&body)?;
        self.request("PUT", "/snapshot/load", Some(json))
            .await
            .context("failed to load snapshot")?;
        Ok(())
    }

    /// Repoint a drive's host backing file (PATCH `/drives/{id}`). Valid post-restore
    /// while the VM is paused — used to bind the restored guest to the host device
    /// the data disk was just fenced+attached onto, instead of the path baked into
    /// the snapshot.
    pub async fn patch_drive(&self, drive_id: &str, path_on_host: &str) -> Result<()> {
        let body = serde_json::json!({
            "drive_id": drive_id,
            "path_on_host": path_on_host,
        });
        let json = serde_json::to_string(&body)?;
        self.request("PATCH", &format!("/drives/{drive_id}"), Some(json))
            .await
            .context("failed to patch drive")?;
        Ok(())
    }

    /// The drive ids currently configured on the VM, from `GET /vm/config`
    /// (`FullVmConfiguration.drives`). Used post-restore to verify a drive the
    /// snapshot was expected to carry is actually present before
    /// [`patch_drive`](Self::patch_drive) repoints it — a fail-closed check against
    /// a future Firecracker that might CREATE (rather than reject) a PATCH for an
    /// absent drive. Returns an empty list if the config reports no drives.
    pub async fn loaded_drive_ids(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct DriveId {
            drive_id: String,
        }
        #[derive(Deserialize)]
        struct FullVmConfig {
            #[serde(default)]
            drives: Vec<DriveId>,
        }
        let body = self.request("GET", "/vm/config", None).await?;
        let cfg: FullVmConfig =
            serde_json::from_str(&body).context("failed to parse GET /vm/config")?;
        Ok(cfg.drives.into_iter().map(|d| d.drive_id).collect())
    }

    /// Resume a paused VM (PATCH `/vm` `{state: Resumed}`).
    pub async fn resume_vm(&self) -> Result<()> {
        let json = serde_json::to_string(&serde_json::json!({"state": "Resumed"}))?;
        self.request("PATCH", "/vm", Some(json))
            .await
            .context("failed to resume VM")?;
        Ok(())
    }
}
