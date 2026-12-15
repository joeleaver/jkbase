//! Whose key is this, asked before a send's body is read (`mail_edge::PATH_KEY`).
//!
//! That lookup is the one piece of work an unauthenticated caller can still make the edge (and the
//! server's store) do, so it is bounded three ways:
//! - **Positive cache** ([`KeyCache`]). A key the server named a sending tenant for is remembered
//!   for [`KEY_TTL`], by the SHA-256 of its secret. Only a `Known` answer adds an entry, so junk
//!   can't add or evict any; a tenant that sent within the TTL never waits on a lookup. It is
//!   admission only: `authorize` still checks every send, and a refusal there that means the key
//!   can't send at all (unknown, not approved, paused) forgets it.
//! - **Per source** (the proxy-stamped address, IPv6 by /64): at most [`SOURCE_PENDING`] lookups
//!   waiting or in flight, and [`SOURCE_RATE`] a second after a burst of [`SOURCE_BURST`]. Past
//!   either, a 429 at once that holds nothing.
//! - **Platform-wide** ([`KeyGate`]): at most [`LOOKUPS_IN_FLIGHT`] lookups at the server at once,
//!   handed out round-robin over the sources waiting. A flood from any number of addresses costs
//!   the server that much concurrent work and no more, and a real tenant waits one turn per waiting
//!   source (each has at most [`SOURCE_PENDING`] queued), never behind the flood's whole backlog.
//!   A wait past [`LOOKUP_WAIT`] is a 503.
//!
//! A per-tenant limit can't do this job: until the lookup answers there is no tenant.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::admission::{ClientId, Refused};

/// How long a `Known` answer is trusted for admission.
pub const KEY_TTL: Duration = Duration::from_secs(60);
/// Known keys remembered (a project has at most 25).
pub const KEY_CACHE_MAX: usize = 8192;
/// Lookups one source may have waiting or in flight.
pub const SOURCE_PENDING: usize = 2;
/// Cache-miss lookups per second one source earns, and how many it may save up.
pub const SOURCE_RATE: f64 = 5.0;
pub const SOURCE_BURST: f64 = 10.0;
/// Lookups at the server at once, from every source together.
pub const LOOKUPS_IN_FLIGHT: usize = 8;
/// Longest a lookup waits for its turn.
pub const LOOKUP_WAIT: Duration = Duration::from_secs(5);
/// Sources tracked. Past this, idle ones are forgotten (they come back with a full bucket; the
/// platform-wide bound still holds).
const SOURCES_MAX: usize = 65536;

fn key_hash(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// Keys the server has named a sending tenant for, each until [`KEY_TTL`] after the answer.
#[derive(Default)]
pub struct KeyCache {
    inner: Mutex<CacheInner>,
}

#[derive(Default)]
struct CacheInner {
    map: HashMap<[u8; 32], (String, Instant)>,
    order: VecDeque<[u8; 32]>,
}

impl KeyCache {
    /// The tenant `secret` sends for, if the server said so within [`KEY_TTL`].
    pub fn tenant(&self, secret: &str) -> Option<String> {
        let h = key_hash(secret);
        let mut c = self.inner.lock().unwrap();
        match c.map.get(&h) {
            Some((p, until)) if Instant::now() < *until => Some(p.clone()),
            Some(_) => {
                c.map.remove(&h);
                None
            }
            None => None,
        }
    }

    /// The server named `tenant` for `secret`.
    pub fn learn(&self, secret: &str, tenant: &str) {
        let h = key_hash(secret);
        let until = Instant::now() + KEY_TTL;
        let mut c = self.inner.lock().unwrap();
        if c.map.insert(h, (tenant.to_owned(), until)).is_some() {
            return;
        }
        // `forget` and expiry leave stale ids in `order`; sweep them before they add up.
        if c.order.len() >= 2 * KEY_CACHE_MAX {
            let CacheInner { map, order } = &mut *c;
            order.retain(|x| map.contains_key(x));
        }
        c.order.push_back(h);
        while c.map.len() > KEY_CACHE_MAX {
            let Some(old) = c.order.pop_front() else {
                break;
            };
            c.map.remove(&old);
        }
    }

    /// The server refused `secret` as one that can't send.
    pub fn forget(&self, secret: &str) {
        self.inner.lock().unwrap().map.remove(&key_hash(secret));
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GateLimits {
    pub in_flight: usize,
    pub source_pending: usize,
    pub source_rate: f64,
    pub source_burst: f64,
    pub wait: Duration,
}

pub const GATE_LIMITS: GateLimits = GateLimits {
    in_flight: LOOKUPS_IN_FLIGHT,
    source_pending: SOURCE_PENDING,
    source_rate: SOURCE_RATE,
    source_burst: SOURCE_BURST,
    wait: LOOKUP_WAIT,
};

struct Source {
    pending: usize,
    tokens: f64,
    at: Instant,
}

struct Waiter {
    id: u64,
    tx: oneshot::Sender<Slot>,
}

#[derive(Default)]
struct GateState {
    in_flight: usize,
    sources: HashMap<ClientId, Source>,
    queues: HashMap<ClientId, VecDeque<Waiter>>,
    /// Sources with a waiter, in turn order. Non-empty only while `in_flight` is at the limit.
    ring: VecDeque<ClientId>,
    next_id: u64,
}

/// Lookups to the server, shared fairly between sources.
pub struct KeyGate {
    limits: GateLimits,
    state: Mutex<GateState>,
}

/// One lookup's place at the server; dropping it hands the place to the next source in turn.
pub struct Slot {
    gate: Arc<KeyGate>,
    armed: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self.gate.state.lock().unwrap();
            st.in_flight -= 1;
            self.gate.dispatch(&mut st);
        }
    }
}

/// One of a source's [`SOURCE_PENDING`] lookups, from asking until answered (or given up, or the
/// request dropped mid-wait).
struct Pend {
    gate: Arc<KeyGate>,
    client: ClientId,
}

impl Drop for Pend {
    fn drop(&mut self) {
        if let Some(s) = self
            .gate
            .state
            .lock()
            .unwrap()
            .sources
            .get_mut(&self.client)
        {
            s.pending -= 1;
        }
    }
}

/// A turn to ask the server: the source's pending count and a place at the server.
pub struct Turn {
    _pend: Pend,
    _slot: Slot,
}

impl KeyGate {
    pub fn new(limits: GateLimits) -> Arc<KeyGate> {
        Arc::new(KeyGate {
            limits,
            state: Mutex::new(GateState::default()),
        })
    }

    /// Lookups at the server now.
    pub fn in_flight(&self) -> usize {
        self.state.lock().unwrap().in_flight
    }

    /// Wait for `client`'s turn to ask the server. Holding the [`Turn`] holds the place.
    pub async fn turn(self: &Arc<Self>, client: ClientId) -> Result<Turn, Refused> {
        let lim = self.limits;
        let (pend, id, mut rx) = {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            if st.sources.len() >= SOURCES_MAX {
                st.sources.retain(|_, s| {
                    let t = s.tokens + now.duration_since(s.at).as_secs_f64() * lim.source_rate;
                    s.pending > 0 || t < lim.source_burst
                });
                if st.sources.len() >= SOURCES_MAX {
                    st.sources.retain(|_, s| s.pending > 0);
                }
            }
            let src = st.sources.entry(client.clone()).or_insert(Source {
                pending: 0,
                tokens: lim.source_burst,
                at: now,
            });
            let earned = now.duration_since(src.at).as_secs_f64() * lim.source_rate;
            src.tokens = (src.tokens + earned).min(lim.source_burst);
            src.at = now;
            if src.pending >= lim.source_pending || src.tokens < 1.0 {
                return Err(Refused::Client);
            }
            src.tokens -= 1.0;
            src.pending += 1;
            let pend = Pend {
                gate: self.clone(),
                client: client.clone(),
            };
            if st.in_flight < lim.in_flight && st.ring.is_empty() {
                st.in_flight += 1;
                return Ok(Turn {
                    _pend: pend,
                    _slot: self.slot(),
                });
            }
            let (tx, rx) = oneshot::channel();
            let id = st.next_id;
            st.next_id += 1;
            let q = st.queues.entry(client.clone()).or_default();
            let first = q.is_empty();
            q.push_back(Waiter { id, tx });
            if first {
                st.ring.push_back(client.clone());
            }
            (pend, id, rx)
        };
        let turn = |slot| Turn {
            _pend: pend,
            _slot: slot,
        };
        match tokio::time::timeout(lim.wait, &mut rx).await {
            Ok(Ok(slot)) => Ok(turn(slot)),
            Ok(Err(_)) => Err(Refused::Full),
            Err(_) => {
                // Out of time: leave the queue, unless a place was handed over meanwhile.
                let left = self.leave(&client, id);
                match rx.try_recv() {
                    Ok(slot) if !left => Ok(turn(slot)),
                    _ => Err(Refused::Full),
                }
            }
        }
    }

    fn slot(self: &Arc<Self>) -> Slot {
        Slot {
            gate: self.clone(),
            armed: true,
        }
    }

    /// Take waiter `id` out of `client`'s queue; `false` if it was already served.
    fn leave(&self, client: &ClientId, id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(q) = st.queues.get_mut(client) else {
            return false;
        };
        let Some(i) = q.iter().position(|w| w.id == id) else {
            return false;
        };
        q.remove(i);
        if q.is_empty() {
            st.queues.remove(client);
            st.ring.retain(|c| c != client);
        }
        true
    }

    /// Hand free places out, one per source in turn.
    fn dispatch(self: &Arc<Self>, st: &mut GateState) {
        while st.in_flight < self.limits.in_flight {
            let Some(client) = st.ring.pop_front() else {
                break;
            };
            let Some(q) = st.queues.get_mut(&client) else {
                continue;
            };
            let waiter = q.pop_front();
            if q.is_empty() {
                st.queues.remove(&client);
            } else {
                st.ring.push_back(client);
            }
            let Some(w) = waiter else {
                continue;
            };
            st.in_flight += 1;
            // A waiter that gave up (or whose request was dropped) can't take it: next.
            if let Err(mut slot) = w.tx.send(self.slot()) {
                slot.armed = false;
                st.in_flight -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(i: u32) -> ClientId {
        ClientId::Addr(std::net::Ipv4Addr::from(0xc000_0200 + i).into())
    }

    fn limits(in_flight: usize) -> GateLimits {
        GateLimits {
            in_flight,
            ..GATE_LIMITS
        }
    }

    #[tokio::test(start_paused = true)]
    async fn per_source_pending_and_rate() {
        let g = KeyGate::new(limits(8));
        let a = g.turn(addr(1)).await.unwrap();
        let _b = g.turn(addr(1)).await.unwrap();
        assert_eq!(g.turn(addr(1)).await.err(), Some(Refused::Client));
        assert!(
            g.turn(addr(2)).await.is_ok(),
            "another source is unaffected"
        );
        drop(a);
        // The burst runs out, then the rate refills it.
        let mut ok = 2;
        while g.turn(addr(1)).await.is_ok() {
            ok += 1;
        }
        assert_eq!(ok, SOURCE_BURST as usize);
        tokio::time::advance(Duration::from_secs_f64(1.0 / SOURCE_RATE)).await;
        assert!(g.turn(addr(1)).await.is_ok());
        assert_eq!(g.turn(addr(1)).await.err(), Some(Refused::Client));
    }

    /// The flood's sources each get one turn before a late source; nobody waits behind the
    /// flood's whole backlog, and the platform-wide bound is never passed.
    #[tokio::test(start_paused = true)]
    async fn turns_go_round_the_sources() {
        let g = KeyGate::new(limits(1));
        let held = g.turn(addr(0)).await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        // Sources 1..=3 queue two lookups each, then source 9 queues one.
        for i in [1, 1, 2, 2, 3, 3, 9] {
            let (g, order) = (g.clone(), order.clone());
            tasks.push(tokio::spawn(async move {
                let t = g.turn(addr(i)).await.unwrap();
                assert_eq!(g.in_flight(), 1);
                order.lock().unwrap().push(i);
                tokio::time::sleep(Duration::from_millis(10)).await;
                drop(t);
            }));
            tokio::task::yield_now().await;
        }
        drop(held);
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3, 9, 1, 2, 3]);
        assert_eq!(g.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_past_the_limit_is_refused_and_frees_its_place() {
        let g = KeyGate::new(limits(1));
        let held = g.turn(addr(0)).await.unwrap();
        assert_eq!(g.turn(addr(1)).await.err(), Some(Refused::Full));
        // Its pending count went back with it.
        let w1 = tokio::spawn({
            let g = g.clone();
            async move { g.turn(addr(1)).await.map(drop) }
        });
        let w2 = tokio::spawn({
            let g = g.clone();
            async move { g.turn(addr(1)).await.map(drop) }
        });
        tokio::task::yield_now().await;
        // A dropped waiter is skipped, not handed the place.
        w1.abort();
        let _ = w1.await;
        drop(held);
        assert_eq!(w2.await.unwrap(), Ok(()));
        assert_eq!(g.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cache_answers_until_the_ttl_and_forgets() {
        let k = KeyCache::default();
        k.learn("jkmk_a", "p1");
        assert_eq!(k.tenant("jkmk_a").as_deref(), Some("p1"));
        assert_eq!(k.tenant("jkmk_b"), None);
        tokio::time::advance(KEY_TTL).await;
        assert_eq!(k.tenant("jkmk_a"), None);
        k.learn("jkmk_a", "p1");
        k.forget("jkmk_a");
        assert_eq!(k.tenant("jkmk_a"), None);
        for i in 0..KEY_CACHE_MAX + 10 {
            k.learn(&format!("jkmk_{i}"), "p");
            k.forget("jkmk_churn");
            k.learn("jkmk_churn", "p");
        }
        let inner = k.inner.lock().unwrap();
        assert!(inner.map.len() <= KEY_CACHE_MAX);
        assert!(inner.order.len() <= 2 * KEY_CACHE_MAX + 1);
    }
}
