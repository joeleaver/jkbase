//! The re-subscribe form's proof of work (design §4(l), D16): a puzzle jkbase issues, about a
//! second of browser work, bound to the request and single use. No third-party CAPTCHA.
//!
//! A challenge is `v1.{issued}.{bits}.{nonce}.{mac}`: the MAC (HMAC-SHA256 under a key that lives
//! only in this process, truncated to 128 bits) covers the project it was issued for, the time,
//! the difficulty and a fresh nonce, so none of them can be changed. A solution is a counter `c`
//! for which `SHA-256(challenge "\n" address "\n" c)` starts with `bits` zero bits: it is for this
//! challenge **and this address**, so one solved puzzle can't be spent on another address. Each
//! nonce is accepted once, within [`CHALLENGE_TTL`].
//!
//! **A busy source pays more, never gets refused.** A source (IPv4 /32, IPv6 /64, as
//! [`crate::api::ClientId`] reads it) that has fetched more than [`FREE_ISSUES`] challenges in
//! [`SOURCE_WINDOW`] gets one more bit per doubling, up to [`MAX_BITS`] (16× the work), so users
//! behind one CGNAT address pay seconds, not a lockout. A restart forgets the key: challenges
//! issued before it fail, and the page simply hands out a new one.
//!
//! **Neither table can be filled into a refusal.** The puzzle is plain SHA-256, so a GPU solves
//! 2^18 of them in seconds: the spent-nonce memory is bounded, and when it is full the oldest
//! spent nonces are forgotten rather than new answers refused. A forgotten nonce can be answered
//! again within its TTL, which buys nothing: the server keeps one pending request per address and
//! one confirmation per 30 days, so a replay is the request it already has. Likewise a source the
//! tracker has no room for is asked the base difficulty (it could have come from a fresh /64
//! anyway), never [`MAX_BITS`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// Bits of work for a source in good standing: 2^19 hashes expected, about a second in a desktop
/// browser (`pow.js` runs some 0.65M hashes/s under V8), a few on a phone.
pub const BASE_BITS: u8 = 19;
/// The most a busy source is asked for.
pub const MAX_BITS: u8 = 23;
/// Challenges a source may fetch in [`SOURCE_WINDOW`] before the difficulty rises.
pub const FREE_ISSUES: u32 = 8;
pub const SOURCE_WINDOW: u64 = 600;
/// How long a challenge may be answered.
pub const CHALLENGE_TTL: u64 = 600;
/// Spent nonces remembered at once (~16 B each, plus the set's overhead: a few MiB). Past it the
/// oldest are forgotten (see the module doc), so this bounds memory, not answers.
const USED_MAX: usize = 1 << 18;
/// Sources tracked at once. Past it an unseen source is asked the base difficulty, untracked.
const SOURCES_MAX: usize = 1 << 16;
/// Spent nonces are grouped by the minute their challenge expires, so the oldest are dropped
/// together.
const USED_BUCKET: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PowError {
    #[error("malformed challenge or answer")]
    Malformed,
    /// Not ours, or for another project (the MAC covers it).
    #[error("challenge not issued here")]
    Forged,
    #[error("challenge expired")]
    Expired,
    #[error("challenge already used")]
    Reused,
    /// Not enough zero bits: no work, or work for another address.
    #[error("answer does not solve the challenge")]
    Unsolved,
}

/// Spent nonces, grouped by expiry minute: [`Spent::spend`] never refuses for room.
#[derive(Default)]
struct Spent {
    by_expiry: BTreeMap<u64, HashSet<[u8; 16]>>,
    len: usize,
}

impl Spent {
    /// `false` = already spent (and remembered).
    fn spend(&mut self, id: [u8; 16], expires: u64, now: u64) -> bool {
        if self.by_expiry.values().any(|b| b.contains(&id)) {
            return false;
        }
        // Drop expired minutes, then, if still full, the oldest ones until there is room.
        while let Some((&k, _)) = self.by_expiry.first_key_value() {
            let expired = (k + 1) * USED_BUCKET <= now;
            if !expired && self.len < USED_MAX {
                break;
            }
            let (_, b) = self.by_expiry.pop_first().expect("a first entry");
            self.len -= b.len();
        }
        if self
            .by_expiry
            .entry(expires / USED_BUCKET)
            .or_default()
            .insert(id)
        {
            self.len += 1;
        }
        true
    }
}

pub struct PowGate {
    key: [u8; 32],
    base: u8,
    max: u8,
    used: Mutex<Spent>,
    sources: Mutex<HashMap<String, (u64, u32)>>,
}

impl Default for PowGate {
    fn default() -> Self {
        Self::new()
    }
}

impl PowGate {
    pub fn new() -> Self {
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).expect("the OS RNG is available");
        Self {
            key,
            base: BASE_BITS,
            max: MAX_BITS,
            used: Mutex::default(),
            sources: Mutex::default(),
        }
    }

    /// A gate asking `base..=max` bits instead of [`BASE_BITS`]..=[`MAX_BITS`]: for tests, which
    /// solve puzzles in a debug build. Every other rule is the same.
    pub fn with_bits(base: u8, max: u8) -> Self {
        assert!(base <= max && max <= 64, "bits out of range");
        Self {
            base,
            max,
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(crate) fn easy() -> Self {
        Self::with_bits(BASE_BITS - 8, MAX_BITS - 8)
    }

    fn mac(&self, project: &str, issued: u64, bits: u8, nonce: &str) -> String {
        let mut m = <Hmac<Sha256>>::new_from_slice(&self.key).expect("any key length");
        m.update(format!("jkbase-pow-v1:{project}:{issued}:{bits}:{nonce}").as_bytes());
        hex(&m.finalize().into_bytes()[..16])
    }

    /// The difficulty for `source`'s next challenge, counting this one.
    fn bits_for(&self, source: &str, now: u64) -> u8 {
        let mut s = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if s.len() >= SOURCES_MAX && !s.contains_key(source) {
            s.retain(|_, (start, _)| now.saturating_sub(*start) < SOURCE_WINDOW);
            if s.len() >= SOURCES_MAX {
                return self.base;
            }
        }
        let e = s.entry(source.to_string()).or_insert((now, 0));
        if now.saturating_sub(e.0) >= SOURCE_WINDOW {
            *e = (now, 0);
        }
        e.1 = e.1.saturating_add(1);
        let over = e.1 / FREE_ISSUES;
        let extra = if over == 0 { 0 } else { over.ilog2() as u8 + 1 };
        self.base.saturating_add(extra).min(self.max)
    }

    /// A new challenge for the re-subscribe form of `project`, asked from `source`.
    pub fn issue(&self, project: &str, source: &str, now: u64) -> String {
        let bits = self.bits_for(source, now);
        let nonce = crate::random_hex(16);
        let mac = self.mac(project, now, bits, &nonce);
        format!("v1.{now}.{bits}.{nonce}.{mac}")
    }

    /// Check an answer, and spend its challenge if it is good.
    pub fn verify(
        &self,
        challenge: &str,
        project: &str,
        address: &str,
        counter: &str,
        now: u64,
    ) -> Result<(), PowError> {
        let p: Vec<&str> = challenge.split('.').collect();
        let [v, issued, bits, nonce, mac] = p[..] else {
            return Err(PowError::Malformed);
        };
        let issued: u64 = issued.parse().map_err(|_| PowError::Malformed)?;
        let bits: u8 = bits.parse().map_err(|_| PowError::Malformed)?;
        let ok_shape = v == "v1"
            && nonce.len() == 32
            && mac.len() == 32
            && (self.base..=self.max).contains(&bits)
            && !counter.is_empty()
            && counter.len() <= 20
            && counter.bytes().all(|b| b.is_ascii_digit());
        if !ok_shape {
            return Err(PowError::Malformed);
        }
        let want = self.mac(project, issued, bits, nonce);
        if !constant_eq(want.as_bytes(), mac.as_bytes()) {
            return Err(PowError::Forged);
        }
        if issued > now.saturating_add(5) || now.saturating_sub(issued) > CHALLENGE_TTL {
            return Err(PowError::Expired);
        }
        if leading_zero_bits(&work(challenge, address, counter)) < u32::from(bits) {
            return Err(PowError::Unsolved);
        }
        let mut id = [0u8; 16];
        for (i, b) in id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&nonce[2 * i..2 * i + 2], 16)
                .map_err(|_| PowError::Malformed)?;
        }
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if !used.spend(id, issued + CHALLENGE_TTL + 5, now) {
            return Err(PowError::Reused);
        }
        Ok(())
    }
}

/// The address as the browser hashes it: ASCII whitespace trimmed, nothing else changed.
pub fn trim_address(a: &str) -> &str {
    a.trim_matches([' ', '\t', '\r', '\n'])
}

fn work(challenge: &str, address: &str, counter: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(challenge.as_bytes());
    h.update(b"\n");
    h.update(address.as_bytes());
    h.update(b"\n");
    h.update(counter.as_bytes());
    h.finalize().into()
}

fn leading_zero_bits(h: &[u8]) -> u32 {
    let mut n = 0;
    for b in h {
        if *b == 0 {
            n += 8;
        } else {
            return n + b.leading_zeros();
        }
    }
    n
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Solve a challenge the slow way (tests, and the live proof's scripted client).
pub fn solve(challenge: &str, address: &str) -> Option<String> {
    let bits: u32 = challenge.split('.').nth(2)?.parse().ok()?;
    (0u64..)
        .map(|c| c.to_string())
        .find(|c| leading_zero_bits(&work(challenge, address, c)) >= bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A solved challenge whose answer doesn't happen to solve it for `b@x.test` too (1 in 2^11
    /// at the easy gate's difficulty), so the wrong-address check below can't pass by luck.
    fn solved(g: &PowGate, project: &str, addr: &str, now: u64) -> (String, String) {
        loop {
            let c = g.issue(project, "addr:192.0.2.1", now);
            let s = solve(&c, addr).unwrap();
            let bits: u32 = c.split('.').nth(2).unwrap().parse().unwrap();
            if leading_zero_bits(&work(&c, "b@x.test", &s)) < bits {
                return (c, s);
            }
        }
    }

    #[test]
    fn a_solution_works_once_for_its_project_and_address() {
        let g = PowGate::easy();
        let (c, s) = solved(&g, "p1", "a@x.test", 1000);
        assert_eq!(
            g.verify(&c, "p2", "a@x.test", &s, 1001),
            Err(PowError::Forged)
        );
        assert_eq!(
            g.verify(&c, "p1", "b@x.test", &s, 1001),
            Err(PowError::Unsolved)
        );
        assert_eq!(g.verify(&c, "p1", "a@x.test", &s, 1001), Ok(()));
        assert_eq!(
            g.verify(&c, "p1", "a@x.test", &s, 1002),
            Err(PowError::Reused)
        );
    }

    #[test]
    fn expired_tampered_and_missing_are_refused() {
        let g = PowGate::easy();
        let (c, s) = solved(&g, "p", "a@x.test", 1000);
        assert_eq!(
            g.verify(&c, "p", "a@x.test", &s, 1000 + CHALLENGE_TTL + 1),
            Err(PowError::Expired)
        );
        let easier = c.replacen(".11.", ".1.", 1);
        assert_ne!(easier, c);
        assert!(g.verify(&easier, "p", "a@x.test", "0", 1001).is_err());
        let p: Vec<&str> = c.split('.').collect();
        let forged = format!("v1.{}.{}.{}.{}", p[1], p[2], p[3], "0".repeat(32));
        assert_eq!(
            g.verify(&forged, "p", "a@x.test", &s, 1001),
            Err(PowError::Forged)
        );
        assert_eq!(
            g.verify("", "p", "a@x.test", &s, 1001),
            Err(PowError::Malformed)
        );
        assert_eq!(
            g.verify(&c, "p", "a@x.test", "", 1001),
            Err(PowError::Malformed)
        );
        // An answer the other gate's key never signed (a restart) is refused.
        let other = PowGate::easy();
        assert_eq!(
            other.verify(&c, "p", "a@x.test", &s, 1001),
            Err(PowError::Forged)
        );
    }

    /// The browser's solver (`pow.js`) and this verifier agree: these counters are what `pow.js`
    /// finds under node for the same challenge and address (non-ASCII and padded included).
    #[test]
    fn the_browser_solver_agrees() {
        let ch = "v1.1700000000.16.0123456789abcdef0123456789abcdef.ffff";
        assert_eq!(solve(ch, "a@b.test").as_deref(), Some("376000"));
        assert_eq!(
            solve(ch, trim_address("  Zoë@exämple.org ")).as_deref(),
            Some("19370")
        );
    }

    #[test]
    fn a_busy_source_gets_harder_puzzles_never_a_refusal() {
        let g = PowGate::new();
        let bits = |c: &str| c.split('.').nth(2).unwrap().parse::<u8>().unwrap();
        let mut seen = vec![];
        for _ in 0..200 {
            seen.push(bits(&g.issue("p", "addr:198.51.100.7", 5000)));
        }
        assert_eq!(seen[0], BASE_BITS);
        assert_eq!(seen[FREE_ISSUES as usize - 2], BASE_BITS);
        assert!(seen.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*seen.last().unwrap(), MAX_BITS);
        // Another source is unaffected, and the window resets.
        assert_eq!(bits(&g.issue("p", "addr:198.51.100.8", 5000)), BASE_BITS);
        assert_eq!(
            bits(&g.issue("p", "addr:198.51.100.7", 5000 + SOURCE_WINDOW)),
            BASE_BITS
        );
    }

    #[test]
    fn a_full_spent_set_forgets_the_oldest_and_never_refuses() {
        let mut sp = Spent::default();
        let now = 1_000_000;
        for i in 0..USED_MAX as u32 {
            let mut id = [0u8; 16];
            id[..4].copy_from_slice(&i.to_le_bytes());
            // The first half expires a minute before the second.
            let exp = now + 600 + if i < (USED_MAX / 2) as u32 { 0 } else { 60 };
            assert!(sp.spend(id, exp, now));
        }
        assert_eq!(sp.len, USED_MAX);
        let fresh = [0xff; 16];
        assert!(sp.spend(fresh, now + 700, now), "full is never a refusal");
        assert!(!sp.spend(fresh, now + 700, now), "still single use");
        // The oldest minute went; the newer one is still remembered.
        let mut newest = [0u8; 16];
        newest[..4].copy_from_slice(&(USED_MAX as u32 - 1).to_le_bytes());
        assert!(!sp.spend(newest, now + 660, now));
        assert!(sp.len <= USED_MAX);
        // Expired minutes are dropped whole.
        assert!(sp.spend([1; 16], now + 2000, now + 1000));
        assert_eq!(sp.len, 1);
    }
}
