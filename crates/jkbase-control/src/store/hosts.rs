//! The host fleet registry (HA cluster; schema only at P0).

use super::*;

/// A host's declared scheduling capacity — the placement bin-packing input (P3).
/// Zero means "unset/auto": a scheduler treats 0 as no declared bound.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HostCapacity {
    pub vcpus: u32,
    pub mem_mib: u64,
    pub max_vms: u32,
}

/// One cluster host: a `jkbase-server` instance, keyed by `host_id` in `HOSTS`. The
/// fleet's source of truth for placement and failover — the leader reads
/// `last_heartbeat` for dead-host detection and `capacity` for least-loaded-in-region
/// placement (P3), and `cpu_template_id`/`kernel_id` decide warm-vs-cold cross-host
/// restore (P5). Schema only at HA P0: no loop writes or reads these yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRecord {
    /// Stable, cluster-unique id for this server instance (`--host-id`).
    pub host_id: String,
    /// Placement region; projects are placed least-loaded WITHIN a region.
    pub region: String,
    /// Address peers/the proxy use to forward to this host (deploy forwarding in P3,
    /// routing `Backend.host_addr` in P4). `None` until declared.
    #[serde(default)]
    pub public_addr: Option<String>,
    /// Epoch seconds of this host's last heartbeat; the leader treats a stale value
    /// as a dead host (P3). 0 = never beaten.
    #[serde(default)]
    pub last_heartbeat: u64,
    /// Firecracker CPU template this host bakes into its VMs from first boot; a warm
    /// cross-host snapshot restore (P5) is only safe when source+target match. `None`
    /// = no template pinned (cold-boot only).
    #[serde(default)]
    pub cpu_template_id: Option<String>,
    /// Guest-kernel identity; a warm restore also requires matching kernels (P5).
    #[serde(default)]
    pub kernel_id: Option<String>,
    /// Declared scheduling capacity for placement bin-packing (P3).
    #[serde(default)]
    pub capacity: HostCapacity,
}

impl Store {
    // -- Hosts (HA cluster fleet; schema only at P0) --

    pub fn save_host(&self, host: &HostRecord) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(HOSTS)?;
            let data = serde_json::to_vec(host)?;
            table.insert(host.host_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_host(&self, host_id: &str) -> Result<Option<HostRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(HOSTS)?;
        match table.get(host_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    pub fn list_hosts(&self) -> Result<Vec<HostRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(HOSTS)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (_k, v) = entry?;
            out.push(serde_json::from_slice::<HostRecord>(v.value())?);
        }
        Ok(out)
    }

    pub fn remove_host(&self, host_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(HOSTS)?;
            table.remove(host_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Read-modify-write just `last_heartbeat` (the P3 heartbeat loop's hot path);
    /// preserves every other field. No-op if the host was removed concurrently.
    pub fn touch_host_heartbeat(&self, host_id: &str, ts: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(HOSTS)?;
            // Own the bytes so the read guard's borrow ends before the insert.
            let existing = table.get(host_id)?.map(|d| d.value().to_vec());
            if let Some(bytes) = existing {
                let mut rec: HostRecord = serde_json::from_slice(&bytes)?;
                rec.last_heartbeat = ts;
                let out = serde_json::to_vec(&rec)?;
                table.insert(host_id, out.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }
}
