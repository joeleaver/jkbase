//! What the proxy asks of the CDN's records for each fetch ([`CdnOrigin`]), out of memory, and what
//! it sent, into the records.

use jkbase_control::auth::timestamp;
use jkbase_control::cdn::{Cdn, OriginZones};
use jkbase_control::store::Store;
use jkbase_proxy::files::{CdnFetch, CdnOrigin, CdnZone, FilesAddress};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tracing::{error, info};

/// How often the zones are read. A spent budget or a deleted project is known here this late.
const EVERY: Duration = Duration::from_secs(1);
/// Zones not read anew for this long are nobody's.
const GOOD_FOR: Duration = Duration::from_secs(15);
/// How often what was sent is written down: one write a zone, whatever the number of requests. A
/// crash loses this much.
const COUNT_EVERY: Duration = Duration::from_secs(10);

pub(crate) struct Gate {
    store: Store,
    zones: RwLock<Option<(Instant, OriginZones)>>,
}

impl Gate {
    pub(crate) fn new(store: Store) -> Arc<Self> {
        Arc::new(Self {
            store,
            zones: RwLock::new(None),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&OriginZones) -> Option<T>) -> Option<T> {
        let zones = self.zones.read().unwrap_or_else(PoisonError::into_inner);
        let fresh = zones.as_ref().filter(|(at, _)| at.elapsed() < GOOD_FOR);
        fresh.and_then(|(_, zones)| f(zones))
    }

    /// Read the zones. Blocks.
    pub(crate) fn refresh(&self, cdn: &Cdn, now: u64) -> anyhow::Result<()> {
        let at = Instant::now();
        let zones = cdn.origin_zones(now)?;
        *self.zones.write().unwrap_or_else(PoisonError::into_inner) = Some((at, zones));
        Ok(())
    }

    pub(crate) async fn keep_fresh(self: Arc<Self>, cdn: Arc<Cdn>) {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failing = false;
        loop {
            tick.tick().await;
            let (gate, cdn) = (self.clone(), cdn.clone());
            let read = tokio::task::spawn_blocking(move || gate.refresh(&cdn, timestamp())).await;
            let read = read.unwrap_or_else(|e| Err(e.into()));
            if let Err(e) = &read
                && !failing
            {
                error!("cdn: the zones can't be read, so soon none is sent anything: {e:#}");
            }
            failing = read.is_err();
        }
    }
}

impl CdnOrigin for Gate {
    fn zone(&self, secret: &str) -> Option<CdnZone> {
        self.with(|zones| {
            zones.of(secret).map(|z| CdnZone {
                project: z.project_id.clone(),
                zone_id: z.zone_id,
                may_fetch: z.may_fetch,
            })
        })
    }

    fn may_fetch(&self, zone_id: u64) -> bool {
        self.with(|zones| Some(zones.may_fetch(zone_id))) == Some(true)
    }

    fn fetch(&self, project: &str, path: String) -> Box<dyn CdnFetch> {
        Box::new(Running(self.store.cdn_fetch(project, path)))
    }
}

struct Running(jkbase_control::store::CdnFetch);

impl CdnFetch for Running {
    fn is_stale(&self) -> bool {
        self.0.is_stale()
    }
}

/// Write down what `files` sent the zones, for as long as the server runs.
pub(crate) async fn count(files: FilesAddress, store: Store) {
    let mut tick = tokio::time::interval(COUNT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Of a zone whose row couldn't be written.
    let mut left: HashMap<String, u64> = HashMap::new();
    loop {
        tick.tick().await;
        for (zone, (_, sent)) in files.cdn_meter().map(|m| m.drain()).unwrap_or_default() {
            *left.entry(zone).or_default() += sent;
        }
        if !left.is_empty() {
            let (store, sent) = (store.clone(), left.clone());
            let wrote = tokio::task::spawn_blocking(move || write(&store, sent)).await;
            left = wrote.unwrap_or(left);
        }
        let stats = files.drain_cdn_stats();
        if stats != Default::default() {
            info!(?stats, "cdn: fetches from the files address (tick)");
        }
    }
}

/// Returns what couldn't be written.
pub(crate) fn write(store: &Store, mut sent: HashMap<String, u64>) -> HashMap<String, u64> {
    sent.retain(|zone, bytes| {
        let Ok(id) = zone.parse() else {
            return false;
        };
        let wrote = store.cdn_add_origin_bytes(id, *bytes, timestamp());
        if let Err(e) = &wrote {
            error!(zone, bytes, "cdn: what it fetched can't be recorded: {e:#}");
        }
        wrote.is_err()
    });
    sent
}
