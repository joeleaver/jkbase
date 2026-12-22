//! A bound on how often one tenant may ask for something that costs the platform more than the
//! request.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Per-tenant token bucket: `burst` back-to-back, then one per `refill_secs`. In memory (a
/// restart refilling it is not tenant-triggerable); entries for tenants back at full burst are
/// pruned so the map stays bounded by active tenants.
pub struct TenantBucket {
    burst: f64,
    refill_secs: f64,
    tokens: Mutex<HashMap<String, (f64, Instant)>>,
}

impl TenantBucket {
    pub fn new(burst: u32, refill_secs: u32) -> Self {
        Self {
            burst: f64::from(burst),
            refill_secs: f64::from(refill_secs),
            tokens: Mutex::default(),
        }
    }

    /// Take one for `tenant`; `false` = over the limit.
    pub(super) fn try_take(&self, tenant: &str) -> bool {
        let now = Instant::now();
        let mut map = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let refill = |(tokens, last): (f64, Instant)| {
            (tokens + now.duration_since(last).as_secs_f64() / self.refill_secs).min(self.burst)
        };
        if map.len() > 4096 {
            map.retain(|_, v| refill(*v) < self.burst);
        }
        let tokens = map.get(tenant).copied().map_or(self.burst, refill);
        if tokens < 1.0 {
            return false;
        }
        map.insert(tenant.to_string(), (tokens - 1.0, now));
        true
    }
}
