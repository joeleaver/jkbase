//! The second half of freeing a runtime VM's slot (its address and TAP). Whoever removes a VM proves
//! it dead and removes its allocation, which only retires the slot (`jkbase_control::store`'s
//! `vm_slots`). Here, without the platform lock, the host drops what it still has open to the
//! address, and only then may the next VM have it:
//!
//! 1. The TAP is gone, so nothing reaches or leaves the old guest.
//! 2. The slot has rested for [`REST`] since this server first saw it retired. Host code looks an
//!    address up and connects at once, or gives up within seconds ([`REST`] is well above every such
//!    limit), so whoever looked it up before it was retired has connected by now, or never will.
//! 3. After that, every host socket to the address is destroyed, whichever process has or had it, and
//!    every flow tracked from or to it is dropped, with the builds' own [`purge_ip`].
//!
//! The VM that last had the slot may take it back until then, but not in the middle of this work: the
//! slot is claimed for it, and let go again after each pass.
//!
//! Whatever fails keeps the slot retired, and is tried again every [`EVERY`]. The slots are in the
//! store, so a restart changes nothing but that the rest begins anew.

use crate::build_orchestrator::lease::{destroys_sockets, purge_ip};
use crate::build_orchestrator::net_host::{NetHost, SystemNetHost, argv};
use crate::platform::PlatformState;
use jkbase_control::store::{Store, VmAllocation};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, error, info};

const EVERY: Duration = Duration::from_secs(15);
const REST: Duration = Duration::from_secs(60);

/// Release the retired slots of this host, for good.
pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    let mut releaser = {
        let plat = platform.lock().await;
        Releaser::new(
            plat.store.clone(),
            plat.host_id.clone(),
            Arc::new(SystemNetHost),
        )
    };
    drop(platform);
    loop {
        releaser.pass(Instant::now()).await;
        tokio::time::sleep(EVERY).await;
    }
}

/// A retired slot, as this server has seen it.
struct Resting {
    /// Which retirement of the slot this is.
    id: String,
    since: Instant,
    /// That it can't be released has been said.
    told: bool,
}

struct Releaser {
    store: Store,
    host_id: String,
    host: Arc<dyn NetHost>,
    /// By address.
    resting: HashMap<String, Resting>,
    /// `ss -K` was seen to work here. It exits 0 where it doesn't.
    destroys_sockets: bool,
}

impl Releaser {
    fn new(store: Store, host_id: String, host: Arc<dyn NetHost>) -> Self {
        Self {
            store,
            host_id,
            host,
            resting: HashMap::new(),
            destroys_sockets: false,
        }
    }

    async fn pass(&mut self, now: Instant) {
        let retired = match self.store.retired_slots(&self.host_id) {
            Ok(r) => r,
            Err(e) => return error!(error = %e, "retired VM slots can't be read; none is released"),
        };
        // One that isn't listed now begins its rest anew if it is again.
        self.resting
            .retain(|ip, r| retired.iter().any(|s| s.alloc.ip == *ip && s.id == r.id));
        if !retired.is_empty() && !self.destroys_sockets {
            self.destroys_sockets = destroys_sockets(&*self.host).await;
        }
        for retired in retired {
            let slot = &retired.alloc;
            let claimed = match self.store.claim_retired(&retired, &self.host_id) {
                Ok(Some(claimed)) => claimed,
                Ok(None) => continue, // its VM is back
                Err(e) => {
                    error!(ip = %slot.ip, error = %e, "retired VM slot can't be claimed; kept");
                    continue;
                }
            };
            let resting = self.resting.entry(slot.ip.clone()).or_insert(Resting {
                id: retired.id.clone(),
                since: now,
                told: false,
            });
            let rested = now.duration_since(resting.since) >= REST;
            // Before it has rested too: nothing is to be sent there any longer than need be.
            let clean = self.clean(slot, rested).await;
            if !rested {
                continue;
            }
            match clean.and_then(|()| self.store.release_slot(claimed).map_err(|e| e.to_string())) {
                Ok(()) => info!(vm = %slot.project_id, ip = %slot.ip, "VM slot released"),
                Err(e) => {
                    let resting = self.resting.get_mut(&slot.ip);
                    if resting.is_some_and(|r| !std::mem::replace(&mut r.told, true)) {
                        error!(vm = %slot.project_id, ip = %slot.ip, error = %e,
                               "VM slot can't be released; kept, and tried again");
                    } else {
                        debug!(ip = %slot.ip, error = %e, "VM slot still can't be released");
                    }
                }
            }
        }
    }

    /// Drop all the host has open to `slot`. `Ok` = there is nothing left.
    async fn clean(&self, slot: &VmAllocation, rested: bool) -> Result<(), String> {
        let host = &self.host;
        if host.link_exists(&slot.tap_device) {
            // Whoever retired it may be about to delete it.
            if rested {
                let delete = argv(&["link", "delete", &slot.tap_device]);
                host.run("ip", delete).await;
            }
            if host.link_exists(&slot.tap_device) {
                return Err(format!("{} is still there", slot.tap_device));
            }
        }
        if !self.destroys_sockets {
            return Err("this host can't destroy sockets by peer (`ss -K`)".into());
        }
        for (program, args) in purge_ip(&slot.ip) {
            // `conntrack -D` fails if there was nothing to delete, too: looked at below.
            if !host.run(program, args).await && program == "ss" {
                return Err("`ss -K` failed".into());
            }
        }
        for side in ["-s", "-d"] {
            let list = argv(&["-L", side, &slot.ip]);
            match host.output("conntrack", list).await {
                Some(flows) if flows.is_empty() => {}
                Some(_) => return Err("flows are still tracked".into()),
                None => return Err("`conntrack -L` failed (is conntrack installed?)".into()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "slot_release_tests.rs"]
mod tests;
