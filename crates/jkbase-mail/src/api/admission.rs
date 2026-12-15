//! What a request may cost the edge before anyone has vouched for it.
//!
//! A send's bearer is only shape-checked here; the server's gate needs the parsed message, so a
//! fake `jkmk_` key costs a full body read and parse before it is refused. The earlier bound — 16
//! send slots taken *before* the body was read — let 16 sockets that sent nothing hold every slot.
//! So nothing here is held for a body that hasn't arrived:
//! - **Bytes are reserved as they arrive** ([`Ticket::reserve`]), from a [`Pool`] with a total cap
//!   and a per-client cap. A client that sends nothing holds nothing; to hold `n` bytes it must
//!   send them, and keep sending ([`super::body`]'s minimum rate).
//! - **The client** is the proxy-stamped `X-Real-IP` (an IPv6 /64 counts as one client), or, for a
//!   send whose key the server has authorized before ([`KnownKeys`]), its project. Known keys draw
//!   on their own pool, so unauthenticated junk — however much of it — never stands in the way of
//!   a tenant that has sent before; a hostile tenant holds at most its own per-project share.
//! - **Parsing** needs ~3 more copies of a body. That comes from a separate per-pool budget, taken
//!   only once the whole body is here: it is held for CPU work and the server's answer, never for
//!   a slow client.
//!
//! Only the proxy reaches the edge's loopback listener, and it *replaces* `X-Real-IP` with the
//! address it accepted the connection from, so the header can't be forged from outside.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Who a request is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClientId {
    /// The client's address; IPv6 masked to its /64 (one host's usual allocation).
    Addr(IpAddr),
    /// A project whose key the server has authorized.
    Project(String),
    /// No `X-Real-IP`: a local caller that bypassed the proxy. They share one bucket.
    Unknown,
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientId::Addr(a) => write!(f, "addr:{a}"),
            ClientId::Project(p) => write!(f, "project:{p}"),
            ClientId::Unknown => f.write_str("unknown"),
        }
    }
}

impl ClientId {
    /// The proxy-stamped client address of a request.
    pub fn from_headers(headers: &HeaderMap) -> ClientId {
        let ip = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok());
        match ip {
            None => ClientId::Unknown,
            Some(IpAddr::V4(v4)) => ClientId::Addr(IpAddr::V4(v4)),
            Some(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
                Some(v4) => ClientId::Addr(IpAddr::V4(v4)),
                None => {
                    let s = v6.segments();
                    let net = Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
                    ClientId::Addr(IpAddr::V6(net))
                }
            },
        }
    }
}

/// A pool's limits. Memory held by a pool's readers is at most `total_bytes`; one client's share
/// at most `client_bytes` and `client_requests` requests at once.
#[derive(Clone, Copy, Debug)]
pub struct PoolLimits {
    pub total_bytes: usize,
    pub client_bytes: usize,
    pub client_requests: usize,
    /// Bytes of parse work in flight (0: this pool's bodies need none beyond the read).
    pub process_bytes: usize,
}

/// Why a request (or its next chunk) was turned away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// This client is over its own share: its problem, a 429.
    Client,
    /// The pool is full: a 503, retry shortly.
    Full,
}

#[derive(Default)]
struct Usage {
    bytes: usize,
    requests: usize,
}

#[derive(Default)]
struct PoolState {
    used: usize,
    clients: HashMap<ClientId, Usage>,
}

pub struct Pool {
    limits: PoolLimits,
    state: Mutex<PoolState>,
    process: Arc<Semaphore>,
}

/// How long a complete body waits for parse budget before a 503. Parse budget is held only for
/// CPU work and the server's answer, so a wait this long means the server is stuck.
pub const PROCESS_WAIT: Duration = Duration::from_secs(30);
/// A body's parse holds about this many more copies of it (the parsed JSON, the decoded `raw`,
/// the canonical form).
pub const PROCESS_COPIES: usize = 3;

impl Pool {
    pub fn new(limits: PoolLimits) -> Arc<Pool> {
        Arc::new(Pool {
            limits,
            state: Mutex::new(PoolState::default()),
            // `Semaphore::MAX_PERMITS` is `usize::MAX >> 3`: any real byte budget fits.
            process: Arc::new(Semaphore::new(limits.process_bytes)),
        })
    }

    pub fn limits(&self) -> PoolLimits {
        self.limits
    }

    /// Bytes the pool's readers hold now.
    pub fn used(&self) -> usize {
        self.state.lock().unwrap().used
    }

    /// Admit one request from `client`; it holds nothing yet but its request count.
    pub fn enter(self: &Arc<Self>, client: ClientId) -> Result<Ticket, Refused> {
        let mut st = self.state.lock().unwrap();
        let u = st.clients.entry(client.clone()).or_default();
        if u.requests >= self.limits.client_requests {
            if u.requests == 0 && u.bytes == 0 {
                st.clients.remove(&client);
            }
            return Err(Refused::Client);
        }
        u.requests += 1;
        Ok(Ticket {
            pool: self.clone(),
            client,
            bytes: 0,
        })
    }
}

/// One admitted request. Dropping it gives back its bytes and its request count.
pub struct Ticket {
    pool: Arc<Pool>,
    client: ClientId,
    bytes: usize,
}

impl Ticket {
    /// Reserve `n` more bytes for data that has just arrived.
    pub fn reserve(&mut self, n: usize) -> Result<(), Refused> {
        let lim = self.pool.limits;
        let mut st = self.pool.state.lock().unwrap();
        let mine = st.clients.get(&self.client).map_or(0, |u| u.bytes);
        if mine + n > lim.client_bytes {
            return Err(Refused::Client);
        }
        if st.used + n > lim.total_bytes {
            return Err(Refused::Full);
        }
        st.used += n;
        if let Some(u) = st.clients.get_mut(&self.client) {
            u.bytes += n;
        }
        self.bytes += n;
        Ok(())
    }

    /// Parse budget for a complete body of `len` bytes: `None` if it isn't free within
    /// [`PROCESS_WAIT`]. A pool without parse budget hands out an empty permit.
    pub async fn process(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        let cap = self.pool.limits.process_bytes;
        let want = len.saturating_mul(PROCESS_COPIES).min(cap);
        let want = u32::try_from(want).unwrap_or(u32::MAX);
        let acquire = self.pool.process.clone().acquire_many_owned(want);
        tokio::time::timeout(PROCESS_WAIT, acquire)
            .await
            .ok()
            .and_then(Result::ok)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut st = self.pool.state.lock().unwrap();
        st.used -= self.bytes;
        let gone = match st.clients.get_mut(&self.client) {
            Some(u) => {
                u.bytes -= self.bytes;
                u.requests -= 1;
                u.requests == 0
            }
            None => false,
        };
        if gone {
            st.clients.remove(&self.client);
        }
    }
}

/// Keys the server has authorized, by SHA-256 of the secret, to their project: the only thing
/// here that can move a send out of the anonymous pool. Entries come only from an `Authorized`
/// answer, so junk can't add any; a project has at most 25 keys, so evicting others' entries
/// takes hundreds of real projects (and an evicted tenant just falls back to its address).
pub struct KnownKeys {
    inner: Mutex<KnownInner>,
}

#[derive(Default)]
struct KnownInner {
    map: HashMap<[u8; 32], String>,
    order: VecDeque<[u8; 32]>,
}

/// Known keys remembered.
pub const KNOWN_KEYS_MAX: usize = 8192;

fn key_hash(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

impl Default for KnownKeys {
    fn default() -> Self {
        KnownKeys {
            inner: Mutex::new(KnownInner::default()),
        }
    }
}

impl KnownKeys {
    pub fn project(&self, secret: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .map
            .get(&key_hash(secret))
            .cloned()
    }

    /// The server authorized `secret` for `project`.
    pub fn learn(&self, secret: &str, project: &str) {
        let h = key_hash(secret);
        let mut k = self.inner.lock().unwrap();
        if k.map.insert(h, project.to_owned()).is_some() {
            return;
        }
        // `forget` leaves stale ids in `order`; sweep them before they add up.
        if k.order.len() >= 2 * KNOWN_KEYS_MAX {
            let KnownInner { map, order } = &mut *k;
            order.retain(|x| map.contains_key(x));
        }
        k.order.push_back(h);
        while k.map.len() > KNOWN_KEYS_MAX {
            let Some(old) = k.order.pop_front() else {
                break;
            };
            k.map.remove(&old);
        }
    }

    /// The server refused `secret` as unknown or revoked.
    pub fn forget(&self, secret: &str) {
        self.inner.lock().unwrap().map.remove(&key_hash(secret));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> Arc<Pool> {
        Pool::new(PoolLimits {
            total_bytes: 100,
            client_bytes: 40,
            client_requests: 2,
            process_bytes: 0,
        })
    }

    fn addr(s: &str) -> ClientId {
        ClientId::Addr(s.parse().unwrap())
    }

    #[test]
    fn per_client_and_total_caps() {
        let p = pool();
        let mut a1 = p.enter(addr("192.0.2.1")).unwrap();
        let mut a2 = p.enter(addr("192.0.2.1")).unwrap();
        assert_eq!(p.enter(addr("192.0.2.1")).err(), Some(Refused::Client));
        a1.reserve(30).unwrap();
        assert_eq!(a2.reserve(11), Err(Refused::Client));
        a2.reserve(10).unwrap();
        let mut b = p.enter(addr("192.0.2.2")).unwrap();
        let mut c = p.enter(addr("192.0.2.3")).unwrap();
        b.reserve(40).unwrap();
        assert_eq!(c.reserve(21), Err(Refused::Full));
        c.reserve(20).unwrap();
        assert_eq!(p.used(), 100);
        drop((a1, a2, b, c));
        assert_eq!(p.used(), 0);
        assert!(p.state.lock().unwrap().clients.is_empty());
    }

    #[test]
    fn client_is_the_proxy_stamped_address() {
        let mut h = HeaderMap::new();
        assert_eq!(ClientId::from_headers(&h), ClientId::Unknown);
        h.insert("x-real-ip", "2001:db8:1:2:3:4:5:6".parse().unwrap());
        assert_eq!(ClientId::from_headers(&h), addr("2001:db8:1:2::"));
        h.insert("x-real-ip", "::ffff:192.0.2.9".parse().unwrap());
        assert_eq!(ClientId::from_headers(&h), addr("192.0.2.9"));
        h.insert("x-real-ip", "not an ip".parse().unwrap());
        assert_eq!(ClientId::from_headers(&h), ClientId::Unknown);
    }

    #[test]
    fn known_keys_are_bounded_and_forgettable() {
        let k = KnownKeys::default();
        k.learn("jkmk_a", "p1");
        assert_eq!(k.project("jkmk_a").as_deref(), Some("p1"));
        assert_eq!(k.project("jkmk_b"), None);
        k.forget("jkmk_a");
        assert_eq!(k.project("jkmk_a"), None);
        for i in 0..KNOWN_KEYS_MAX + 10 {
            k.learn(&format!("jkmk_{i}"), "p");
            k.forget("jkmk_churn");
            k.learn("jkmk_churn", "p");
        }
        let inner = k.inner.lock().unwrap();
        assert!(inner.map.len() <= KNOWN_KEYS_MAX);
        assert!(inner.order.len() <= 2 * KNOWN_KEYS_MAX + 1);
    }
}
