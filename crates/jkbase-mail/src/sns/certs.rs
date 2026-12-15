//! SNS signing certs: which are trusted, which are only fetched, and who may make us fetch.
//!
//! Anyone can post a body naming any `*.pem` on the pinned host, and a cert is only known to be
//! *ours* once a body for our topic verifies under it. Two earlier designs let that be abused:
//! one cache evicted in arrival order (name 32 real old SNS certs and the current one is gone),
//! and one shared fetch allowance (spend it on made-up names while the cache is cold, and real
//! events lose the race). Either way a tenant's bounces and complaints failed while it sent.
//! So:
//! - **Trusted** certs are the ones that verified a real event. Only a verified signature puts a
//!   cert there (a forger can't make one), nothing else evicts from it, and it's written to disk
//!   so a restart doesn't start cold. SNS rotates rarely: [`TRUSTED_MAX`] covers an overlap.
//! - **Fetched** certs that haven't verified anything (yet) sit in a separate bounded cache, so
//!   flooding it costs the trusted set nothing.
//! - **Fetches** are single-flight per URL and charged to the client that asked: one cache-miss
//!   fetch per client per [`FETCH_INTERVAL`]. A real event's fetch never waits on anyone else's;
//!   starving it takes [`INFLIGHT_MAX`] client addresses fetching at once.
//!
//! The file name isn't narrowed to `SimpleNotificationService-<hex>.pem`: that leaves the
//! attacker 16^32 names, so it bounds nothing, and if AWS changed the scheme every real event
//! would get a 4xx, which SNS doesn't retry.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rsa::RsaPublicKey;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{CertFetcher, SnsError, parse_cert};

/// Trusted certs kept (most recently verified first).
pub const TRUSTED_MAX: usize = 4;
/// Fetched-but-unverified certs kept. There are only so many real SNS certs to name.
pub const FETCHED_MAX: usize = 32;
/// One cache-miss fetch per client per this.
pub const FETCH_INTERVAL: Duration = Duration::from_secs(5);
/// Cert fetches in flight at once.
pub const INFLIGHT_MAX: usize = 64;
/// Clients remembered for [`FETCH_INTERVAL`]; past this, new clients' fetches wait.
const CLIENTS_MAX: usize = 16384;

#[derive(Clone)]
pub(super) struct CachedCert {
    pub key: RsaPublicKey,
    pub not_before: i64,
    pub not_after: i64,
    pub pem: Arc<[u8]>,
}

#[derive(Clone)]
enum FetchErr {
    Fetch(String),
    Bad(String),
}

type Outcome = Option<Result<CachedCert, FetchErr>>;

#[derive(Default)]
struct State {
    /// Most recently verified first.
    trusted: Vec<(String, CachedCert)>,
    fetched: HashMap<String, CachedCert>,
    fetched_order: VecDeque<String>,
    inflight: HashMap<String, watch::Receiver<Outcome>>,
    last_fetch: HashMap<String, Instant>,
    /// Bumped on every change to `trusted`; the file write with the highest wins.
    generation: u64,
}

pub(super) struct CertStore {
    fetcher: Arc<dyn CertFetcher>,
    state: Arc<Mutex<State>>,
    file: Option<PathBuf>,
    /// Serialises file writes and holds the generation last written.
    written: Arc<Mutex<u64>>,
}

#[derive(Serialize, Deserialize)]
struct SavedCert {
    url: String,
    pem: String,
}

impl CertStore {
    pub fn new(fetcher: Arc<dyn CertFetcher>) -> Self {
        Self {
            fetcher,
            state: Arc::new(Mutex::new(State::default())),
            file: None,
            written: Arc::new(Mutex::new(0)),
        }
    }

    /// Keep trusted certs in `path`, loading what's there. Entries whose URL `url_ok` refuses (a
    /// file from another region) or whose PEM doesn't parse are dropped; an unreadable file just
    /// means starting cold.
    pub fn with_file(mut self, path: &Path, url_ok: impl Fn(&str) -> bool) -> Self {
        match std::fs::read(path) {
            Ok(b) => match serde_json::from_slice::<Vec<SavedCert>>(&b) {
                Ok(saved) => {
                    let mut st = self.state.lock().unwrap();
                    for s in saved {
                        if st.trusted.len() >= TRUSTED_MAX || !url_ok(&s.url) {
                            continue;
                        }
                        match parse_cert(s.pem.as_bytes()) {
                            Ok(c) => st.trusted.push((s.url, c)),
                            Err(e) => tracing::warn!(error = %e, "saved SNS cert dropped"),
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "SNS cert file unreadable; starting cold"),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(error = %e, "SNS cert file unreadable; starting cold"),
        }
        self.file = Some(path.to_owned());
        self
    }

    /// The cert at `url` (already pinned), from either cache or fetched on `client`'s account.
    pub async fn get(&self, url: &str, client: &str) -> Result<CachedCert, SnsError> {
        let mut rx = {
            let mut st = self.state.lock().unwrap();
            if let Some((_, c)) = st.trusted.iter().find(|(u, _)| u == url) {
                return Ok(c.clone());
            }
            if let Some(c) = st.fetched.get(url) {
                return Ok(c.clone());
            }
            match st.inflight.get(url) {
                Some(rx) => rx.clone(),
                None => self.start_fetch(&mut st, url, client)?,
            }
        };
        let outcome = rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| SnsError::CertFetch("cert fetch abandoned".into()))?
            .clone();
        match outcome {
            Some(Ok(c)) => Ok(c),
            Some(Err(FetchErr::Fetch(e))) => Err(SnsError::CertFetch(e)),
            Some(Err(FetchErr::Bad(e))) => Err(SnsError::BadCert(e)),
            None => Err(SnsError::CertFetch("cert fetch abandoned".into())),
        }
    }

    /// Start the one fetch of `url`, charged to `client`. Detached: a client that hangs up
    /// doesn't cancel it for whoever is waiting on the same URL.
    fn start_fetch(
        &self,
        st: &mut State,
        url: &str,
        client: &str,
    ) -> Result<watch::Receiver<Outcome>, SnsError> {
        let now = Instant::now();
        if st
            .last_fetch
            .get(client)
            .is_some_and(|t| now.duration_since(*t) < FETCH_INTERVAL)
        {
            return Err(SnsError::Busy);
        }
        if st.inflight.len() >= INFLIGHT_MAX {
            return Err(SnsError::Busy);
        }
        if st.last_fetch.len() >= CLIENTS_MAX {
            st.last_fetch
                .retain(|_, t| now.duration_since(*t) < FETCH_INTERVAL);
            if st.last_fetch.len() >= CLIENTS_MAX {
                return Err(SnsError::Busy);
            }
        }
        st.last_fetch.insert(client.to_owned(), now);
        let (tx, rx) = watch::channel(None);
        st.inflight.insert(url.to_owned(), rx.clone());
        let fetcher = self.fetcher.clone();
        let url = url.to_owned();
        let state = self.state.clone();
        tokio::spawn(async move {
            let r = match fetcher.fetch(&url).await {
                Err(e) => Err(FetchErr::Fetch(e.to_string())),
                Ok(pem) => parse_cert(&pem).map_err(|e| FetchErr::Bad(e.to_string())),
            };
            // Cache before leaving `inflight`, under one lock: no gap where a request refetches.
            {
                let mut st = state.lock().unwrap();
                if let Ok(c) = &r {
                    insert_fetched(&mut st, &url, c.clone());
                }
                st.inflight.remove(&url);
            }
            let _ = tx.send(Some(r));
        });
        Ok(rx)
    }

    #[cfg(test)]
    pub fn trusted_urls(&self) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.trusted.iter().map(|(u, _)| u.clone()).collect()
    }

    /// A body for our topic verified under the cert at `url`: trust it.
    pub async fn verified(&self, url: &str, cert: &CachedCert) {
        let snapshot = {
            let mut st = self.state.lock().unwrap();
            match st.trusted.iter().position(|(u, _)| u == url) {
                Some(0) => return,
                Some(i) => {
                    let e = st.trusted.remove(i);
                    st.trusted.insert(0, e);
                    return;
                }
                None => {}
            }
            st.trusted.insert(0, (url.to_owned(), cert.clone()));
            st.trusted.truncate(TRUSTED_MAX);
            st.fetched.remove(url);
            st.generation += 1;
            let saved: Vec<SavedCert> = st
                .trusted
                .iter()
                .map(|(u, c)| SavedCert {
                    url: u.clone(),
                    pem: String::from_utf8_lossy(&c.pem).into_owned(),
                })
                .collect();
            (st.generation, saved)
        };
        let Some(path) = self.file.clone() else {
            return;
        };
        let written = self.written.clone();
        // Rare (once per SNS rotation); awaited so the next restart finds it, detached so a
        // client hanging up can't cut a write short.
        let job = tokio::task::spawn_blocking(move || {
            let mut last = written.lock().unwrap();
            if snapshot.0 <= *last {
                return Ok(());
            }
            write_atomically(&path, &serde_json::to_vec(&snapshot.1)?)?;
            *last = snapshot.0;
            anyhow::Ok(())
        });
        match job.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "SNS cert file not written"),
            Err(e) => tracing::warn!(error = %e, "SNS cert file write panicked"),
        }
    }
}

fn insert_fetched(st: &mut State, url: &str, c: CachedCert) {
    if st.trusted.iter().any(|(u, _)| u == url) || st.fetched.contains_key(url) {
        return;
    }
    while st.fetched.len() >= FETCHED_MAX {
        let Some(old) = st.fetched_order.pop_front() else {
            break;
        };
        st.fetched.remove(&old);
    }
    // `verified` takes entries out of `fetched` but not the order; drop those stale ids first.
    if st.fetched_order.len() >= 2 * FETCHED_MAX {
        let State {
            fetched,
            fetched_order,
            ..
        } = st;
        fetched_order.retain(|u| fetched.contains_key(u));
    }
    st.fetched_order.push_back(url.to_owned());
    st.fetched.insert(url.to_owned(), c);
}

/// Temp file, fsync, rename, fsync the directory.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}
