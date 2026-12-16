//! What a send may cost the edge while it is being read.
//!
//! By the time a body is read its key has been looked up ([`super::keygate`]), so every request
//! and byte is charged to a **tenant** in a [`Pool`]: bytes reserved as they arrive
//! ([`Ticket::reserve`]), against a per-tenant cap and a total cap, and requests against a
//! per-tenant and a total count. Per tenant, not per project or key: projects and keys are cheap
//! to make, so a cap on either is a cap on nothing. A client that sends nothing holds only its
//! request, and one that sends slowly is cut off by [`super::body`]'s minimum rate. Parsing needs ~3 more copies of a body; that comes from a separate budget taken
//! only once the whole body is here, held for CPU work and the server's answer, never for a slow
//! client.
//!
//! A pool with no byte budget also counts requests in progress per **source address** (the
//! proxy-stamped `X-Real-IP`, an IPv6 /64 as one): that caps what one address can hold before its
//! key is known. Only the proxy reaches the edge's loopback listener, and it *replaces*
//! `X-Real-IP` with the address it accepted the connection from, so the header can't be forged.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Who a request is charged to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClientId {
    /// The client's address; IPv6 masked to its /64 (one host's usual allocation).
    Addr(IpAddr),
    /// A tenant, whose key the server named as able to send now.
    Tenant(String),
    /// No `X-Real-IP`: a local caller that bypassed the proxy. They share one bucket.
    Unknown,
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientId::Addr(a) => write!(f, "addr:{a}"),
            ClientId::Tenant(t) => write!(f, "tenant:{t}"),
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
            Some(ip) => ClientId::from_ip(ip),
        }
    }

    /// A peer address, IPv6 masked to its /64 and IPv4-mapped IPv6 as IPv4.
    pub fn from_ip(ip: IpAddr) -> ClientId {
        match ip {
            IpAddr::V4(v4) => ClientId::Addr(IpAddr::V4(v4)),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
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

/// A pool's limits. Memory held by a pool's readers is at most `total_bytes`, in at most
/// `total_requests` requests; one client's share at most `client_bytes` and `client_requests`.
#[derive(Clone, Copy, Debug)]
pub struct PoolLimits {
    pub total_bytes: usize,
    pub total_requests: usize,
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
    requests: usize,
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

    /// Requests in progress now.
    pub fn requests(&self) -> usize {
        self.state.lock().unwrap().requests
    }

    /// Admit one request from `client`; it holds nothing yet but its request count. Its own cap
    /// is checked first, so a client at its cap is told so (429) even when the pool is full.
    /// Parse budget for a complete body of `len` bytes: `None` if it isn't free within
    /// [`PROCESS_WAIT`]. A pool without parse budget hands out an empty permit. Taken only once
    /// the whole body is here, so a slow client never holds it.
    pub async fn process(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        let cap = self.limits.process_bytes;
        let want = len.saturating_mul(PROCESS_COPIES).min(cap);
        let want = u32::try_from(want).unwrap_or(u32::MAX);
        let acquire = self.process.clone().acquire_many_owned(want);
        tokio::time::timeout(PROCESS_WAIT, acquire)
            .await
            .ok()
            .and_then(Result::ok)
    }

    pub fn enter(self: &Arc<Self>, client: ClientId) -> Result<Ticket, Refused> {
        let mut st = self.state.lock().unwrap();
        let mine = st.clients.get(&client).map_or(0, |u| u.requests);
        if mine >= self.limits.client_requests {
            return Err(Refused::Client);
        }
        if st.requests >= self.limits.total_requests {
            return Err(Refused::Full);
        }
        st.requests += 1;
        st.clients.entry(client.clone()).or_default().requests += 1;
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

    /// Give back `n` of this ticket's bytes (an SMTP session keeps its ticket across messages).
    pub fn release(&mut self, n: usize) {
        let n = n.min(self.bytes);
        let mut st = self.pool.state.lock().unwrap();
        st.used -= n;
        if let Some(u) = st.clients.get_mut(&self.client) {
            u.bytes -= n;
        }
        self.bytes -= n;
    }

    /// Parse budget for a complete body of `len` bytes ([`Pool::process`]).
    pub async fn process(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        self.pool.process(len).await
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut st = self.pool.state.lock().unwrap();
        st.used -= self.bytes;
        st.requests -= 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> Arc<Pool> {
        Pool::new(PoolLimits {
            total_bytes: 100,
            total_requests: 5,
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
        // Five requests in progress: a sixth client is refused for the pool, not itself.
        let _e = p.enter(addr("192.0.2.5")).unwrap();
        assert_eq!(p.enter(addr("192.0.2.6")).err(), Some(Refused::Full));
        assert_eq!(p.enter(addr("192.0.2.1")).err(), Some(Refused::Client));
        assert_eq!(p.requests(), 5);
        drop((a1, a2, b, c, _e));
        assert_eq!((p.used(), p.requests()), (0, 0));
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
}
