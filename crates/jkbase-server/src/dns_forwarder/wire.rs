//! Guest DNS wire handling: the bounded question parse and the response cache keyed on the raw
//! question bytes (see the module doc of [`super`] for why the key is never a dotted string).

use super::*;

/// A parsed DNS question: the lowercased dotted name (for logging), the type/class, and `end` —
/// the byte offset just past the question (`QNAME`+`QTYPE`+`QCLASS`), used to slice the RAW wire
/// question for the collision-free cache key.
pub(super) struct Question {
    pub(super) name: String,
    pub(super) qtype: u16,
    pub(super) qclass: u16,
    pub(super) end: usize,
}

/// Response-cache bounds. The upstream (`127.0.0.53`) is itself a caching resolver over loopback, so
/// this is a marginal latency win; kept small + conservative.
const CACHE_MAX_ENTRIES: usize = 4096;
const CACHE_MIN_TTL: Duration = Duration::from_secs(1);
const CACHE_MAX_TTL: Duration = Duration::from_secs(3600);

/// Bounds-checked, read-only walk of the single question. Rejects a name > 255 B, any label > 63 B,
/// and a compression pointer in the question (questions must not use compression). Never follows a
/// pointer, so it cannot loop. `name` is the lowercased dotted form (for logging ONLY — the cache
/// keys on the raw wire bytes via `end`, so a label that itself contains a `.` cannot collide).
pub(super) fn parse_question(msg: &[u8]) -> Option<Question> {
    if msg.len() < DNS_HDR_LEN {
        return None;
    }
    let mut i = DNS_HDR_LEN;
    let mut name = String::new();
    loop {
        let len = *msg.get(i)? as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len >= 0xC0 {
            return None; // compression pointer — illegal in a question
        }
        if len > 63 {
            return None; // label too long
        }
        i += 1;
        let end = i.checked_add(len)?;
        if end > msg.len() {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        for &b in &msg[i..end] {
            name.push((b as char).to_ascii_lowercase());
        }
        i = end;
        if name.len() > 255 {
            return None;
        }
    }
    let qtype = u16::from_be_bytes([*msg.get(i)?, *msg.get(i + 1)?]);
    let qclass = u16::from_be_bytes([*msg.get(i + 2)?, *msg.get(i + 3)?]);
    Some(Question {
        name,
        qtype,
        qclass,
        end: i + 4,
    })
}

/// The collision-free cache key: the RAW wire question bytes (`QNAME`+`QTYPE`+`QCLASS`), ASCII-
/// lowercased for DNS's case-insensitivity. Two distinct wire questions always differ here (a label
/// containing a `.` byte can't collide with a multi-label name — the bug a dotted string would have).
pub(super) fn qkey(msg: &[u8], q_end: usize) -> Vec<u8> {
    let mut k = msg[DNS_HDR_LEN..q_end.min(msg.len())].to_vec();
    k.make_ascii_lowercase();
    k
}

/// Build the bytes to send for a cache hit: the cached response with (a) the live transaction id
/// grafted in, and (b) the echoed question section rewritten to the REQUESTER's exact question bytes
/// (case fidelity — closes 0x20 case-verification, which a lowercased-key cache would otherwise
/// break). The question lengths match because the cache key matched (same lowercased question bytes).
pub(super) fn serve_from_cache(cached: &[u8], query: &[u8], q_end: usize) -> Vec<u8> {
    let mut out = cached.to_vec();
    if out.len() >= 2 {
        out[0] = query[0];
        out[1] = query[1];
    }
    if q_end <= query.len() && out.len() >= q_end {
        out[DNS_HDR_LEN..q_end].copy_from_slice(&query[DNS_HDR_LEN..q_end]);
    }
    out
}

// ── response cache ──────────────────────────────────────────────────────────────────────────────

type CacheKey = Vec<u8>; // lowercased raw wire question bytes (QNAME+QTYPE+QCLASS)
type CacheVal = (Arc<Vec<u8>>, Instant); // (raw response bytes, expiry)

/// Small bounded response cache. Only successful (NOERROR/NXDOMAIN), non-truncated answers are
/// cached; the TTL is the min RR TTL (clamped). The key is the raw wire question (collision-free);
/// on a full cache the nearest-to-expiry entry is evicted so one tenant can't permanently starve it.
pub(super) struct DnsCache {
    map: Mutex<HashMap<CacheKey, CacheVal>>,
}

impl DnsCache {
    pub(super) fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        let mut m = self.map.lock().unwrap();
        if let Some((bytes, exp)) = m.get(key) {
            if Instant::now() < *exp {
                return Some(bytes.as_ref().clone());
            }
            m.remove(key);
        }
        None
    }

    pub(super) fn maybe_insert(&self, key: CacheKey, resp: &[u8]) {
        if resp.len() < DNS_HDR_LEN {
            return;
        }
        if resp[2] & 0x02 != 0 {
            return; // TC=1 truncated — never cache a partial answer
        }
        let rcode = resp[3] & 0x0f;
        if rcode != 0 && rcode != 3 {
            return; // only NOERROR / NXDOMAIN
        }
        let Some(ttl) = min_ttl(resp) else {
            return; // unparseable → fail open (don't cache)
        };
        let ttl = ttl.clamp(CACHE_MIN_TTL, CACHE_MAX_TTL);
        let mut m = self.map.lock().unwrap();
        if m.len() >= CACHE_MAX_ENTRIES && !m.contains_key(&key) {
            let now = Instant::now();
            m.retain(|_, (_, exp)| *exp > now);
            if m.len() >= CACHE_MAX_ENTRIES {
                // Evict the nearest-to-expiry live entry rather than skip, so a tenant filling the
                // cache with long-TTL entries can't permanently deny caching to everyone else.
                if let Some(k) = m
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
                {
                    m.remove(&k);
                } else {
                    return;
                }
            }
        }
        m.insert(key, (Arc::new(resp.to_vec()), Instant::now() + ttl));
    }
}

/// The minimum RR TTL across a response's answer/authority/additional sections (skipping the EDNS
/// OPT pseudo-record, whose "TTL" is flags, not a lifetime). `None` on a parse error (fail open).
/// An answer with no cacheable RRs (e.g. a bare NXDOMAIN without an SOA) floors to `CACHE_MIN_TTL`.
fn min_ttl(resp: &[u8]) -> Option<Duration> {
    use hickory_proto::op::Message;
    use hickory_proto::rr::RecordType;
    let msg = Message::from_vec(resp).ok()?;
    let mut min: Option<u32> = None;
    for r in msg
        .answers()
        .iter()
        .chain(msg.name_servers())
        .chain(msg.additionals())
    {
        if r.record_type() == RecordType::OPT {
            continue;
        }
        let t = r.ttl();
        min = Some(min.map_or(t, |m| m.min(t)));
    }
    Some(min.map_or(CACHE_MIN_TTL, |t| Duration::from_secs(u64::from(t))))
}
