//! Whose token a request came with ([`Store::sign_in`]), and who may have one checked against the
//! **old tokens**, those the store can't find by fingerprint yet (`store/api_tokens.rs`).
//!
//! **One gate for every way in.** The control API and the storage console both take these tokens.
//! The [`Gate`] is on the [`Store`] handle, so all its clones count together, and nothing outside
//! this crate gets to the old tokens but through it.
//!
//! Every token made or used since fingerprints is found by one lookup and never comes to the gate.
//! A token that lookup doesn't know may be an old one, which takes an Argon2 check of each old token
//! to tell. That is needed once for each, so it may be slow, but it must not be refused for long,
//! nor called wrong without having been checked: clients forget a token on a 401.
//!
//! - **Few at a time:** two scans on the whole server, on blocking threads ([`Scans`]). One of them
//!   is kept for networks that had no failure lately, so those that do never hold them up. Those
//!   waiting for the same go in the order they came.
//! - **One at a time per network** (IPv4 address; IPv6 /48, as one customer may hold that much), so
//!   that networks take turns, however much each asks for.
//! - **[`FAILURES`] per [`WINDOW`] and network.** Only a scan that found nothing counts, so a client
//!   with an old token never uses it up. There is no limit over all networks: one network's failures
//!   must not stop another's sign-in, and [`Scans`] already bounds the work.
//! - **A token found wrong is wrong for good**, as old tokens only become fewer. It is remembered and
//!   refused at once, so a forgotten job that goes on with an ended token doesn't use up the
//!   failures of the network it shares.
//!
//! So an old token may have to wait, for [`WINDOW`] at most if nothing on its network goes on
//! failing. It is then told "not now" (429, 503), never "wrong". Signing in with the password doesn't
//! come here and gives a token that never will.
//!
//! All of this goes when the old tokens do, or at [`SCANS_END`].

use crate::api::{ErrorResponse, caller};
use crate::auth::{self, Tenant};
use crate::store::Store;
use axum::Json;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};

/// When old tokens stop being checked, in unix seconds. From then on one that was never used since
/// fingerprints is unknown like any other (401); its row stays. `None`: no end yet. The date is the
/// owner's decision, as it signs out whoever still holds such a token.
const SCANS_END: Option<u64> = None;
const FAILURES: usize = 10;
const WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long a request waits for its turn.
const WAIT: Duration = Duration::from_secs(30);
/// How many wrong tokens are remembered. Beyond it they are forgotten, and cost a scan again.
const WRONG: usize = 4096;
const SWEEP: Duration = Duration::from_secs(60);

/// When a network's last scans found nothing. Held during one, which makes it the network's turn.
type Turn = Arc<tokio::sync::Mutex<Vec<Instant>>>;

pub(crate) struct Gate {
    networks: Mutex<Networks>,
    scans: Scans,
    /// Fingerprints.
    wrong: Arc<Mutex<HashSet<String>>>,
    /// [`SCANS_END`].
    end: Option<u64>,
}

struct Networks {
    turns: HashMap<Option<IpAddr>, Turn>,
    swept: Instant,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            networks: Mutex::new(Networks {
                turns: HashMap::new(),
                swept: Instant::now(),
            }),
            scans: Scans::default(),
            wrong: Default::default(),
            end: SCANS_END,
        }
    }
}

/// The scans that may run at once, one of each.
struct Scans {
    anyone: Arc<Semaphore>,
    /// For networks without a failure in the last [`WINDOW`].
    kept: Arc<Semaphore>,
}

impl Default for Scans {
    fn default() -> Self {
        let one = || Arc::new(Semaphore::new(1));
        Self {
            anyone: one(),
            kept: one(),
        }
    }
}

impl Scans {
    async fn next(&self, failed_lately: bool) -> Result<OwnedSemaphorePermit, AcquireError> {
        let anyone = self.anyone.clone().acquire_owned();
        if failed_lately {
            return anyone.await;
        }
        // With both free, leave the kept one to the next such network.
        tokio::select! {
            biased;
            permit = anyone => permit,
            permit = self.kept.clone().acquire_owned() => permit,
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The network of an address as [`caller`] gives it. Those without share one.
fn network(address: Option<IpAddr>) -> Option<IpAddr> {
    Some(match address? {
        IpAddr::V6(v6) => {
            let [a, b, c, ..] = v6.segments();
            Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0).into()
        }
        v4 => v4,
    })
}

/// Forget the failures that no longer count; how long until another scan if there are too many.
fn wait_after(failures: &mut Vec<Instant>, now: Instant) -> Option<Duration> {
    failures.retain(|t| now.duration_since(*t) < WINDOW);
    // Oldest first: the one that has to age out for there to be room.
    let oldest = failures.len().checked_sub(FAILURES).map(|i| failures[i])?;
    Some(WINDOW - now.duration_since(oldest))
}

impl Networks {
    fn turn(&mut self, network: Option<IpAddr>, now: Instant) -> Turn {
        if now.duration_since(self.swept) >= SWEEP {
            self.swept = now;
            // Clones are made under this lock alone: one that isn't shared has nobody waiting.
            self.turns.retain(|_, turn| {
                Arc::strong_count(turn) > 1
                    || turn.try_lock().is_ok_and(|mut failures| {
                        wait_after(&mut failures, now);
                        !failures.is_empty()
                    })
            });
        }
        self.turns.entry(network).or_default().clone()
    }
}

/// A token that was not checked, so not called wrong either.
#[derive(Debug, PartialEq, Eq)]
pub enum NotChecked {
    TooManyFailures(Duration),
    Busy,
}

impl NotChecked {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::TooManyFailures(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub fn retry_secs(&self) -> u64 {
        match self {
            Self::TooManyFailures(wait) => wait.as_secs().max(1),
            Self::Busy => 10,
        }
    }

    pub fn message(&self) -> String {
        let why = match self {
            Self::TooManyFailures(_) => "too many failed sign-ins from your network",
            Self::Busy => "too many sign-ins at the moment",
        };
        format!(
            "{why}, so your token was not checked; try again in {} seconds, or sign in with your \
             password",
            self.retry_secs()
        )
    }
}

/// `{"error": …}` with `Retry-After`, the form the API and the storage console share.
impl IntoResponse for NotChecked {
    fn into_response(self) -> Response {
        let retry = [(header::RETRY_AFTER, self.retry_secs().to_string())];
        let error = self.message();
        (self.status(), retry, Json(ErrorResponse { error })).into_response()
    }
}

/// The token's account and id; none if it is wrong.
pub type Found = anyhow::Result<Option<(Tenant, String)>>;

impl Store {
    /// Whose token `token` is, for a request with `headers`. They must have come through our proxy,
    /// which names the caller in them.
    pub async fn sign_in(&self, headers: &HeaderMap, token: &str) -> Result<Found, NotChecked> {
        // In this order: see `Store::has_old_tokens`.
        let old = self.has_old_tokens() && self.gate.is_open(auth::timestamp());
        match self.find_api_token(token) {
            Ok(None) if old => self.gate.scan(self, caller(headers), token).await,
            found => Ok(found),
        }
    }
}

impl Gate {
    fn is_open(&self, now: u64) -> bool {
        self.end.is_none_or(|end| now < end)
    }

    async fn scan(
        &self,
        store: &Store,
        address: Option<IpAddr>,
        token: &str,
    ) -> Result<Found, NotChecked> {
        let fingerprint = auth::token_fingerprint(token);
        if locked(&self.wrong).contains(&fingerprint) {
            return Ok(Ok(None));
        }
        let turn = locked(&self.networks).turn(network(address), Instant::now());
        let until = tokio::time::Instant::now() + WAIT;
        let Ok(mut turn) = tokio::time::timeout_at(until, turn.lock_owned()).await else {
            return Err(NotChecked::Busy);
        };
        // Requests come in bunches: the one before may have settled this token.
        match store.find_api_token(token) {
            Ok(None) if locked(&self.wrong).contains(&fingerprint) => return Ok(Ok(None)),
            Ok(None) => {}
            found => return Ok(found),
        }
        if let Some(wait) = wait_after(&mut turn, Instant::now()) {
            return Err(NotChecked::TooManyFailures(wait));
        }
        let scan = self.scans.next(!turn.is_empty());
        let Ok(Ok(permit)) = tokio::time::timeout_at(until, scan).await else {
            return Err(NotChecked::Busy);
        };
        let (store, wrong, token) = (store.clone(), self.wrong.clone(), token.to_string());
        // The scan goes on if the client hangs up, so all that counts it goes with it.
        let scan = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let found = store.authenticate_old_token(&token);
            if !matches!(found, Ok(Some(_))) {
                turn.push(Instant::now());
            }
            if matches!(found, Ok(None)) {
                let mut wrong = locked(&wrong);
                if wrong.len() >= WRONG {
                    wrong.clear();
                }
                wrong.insert(fingerprint);
            }
            found
        });
        Ok(scan.await.unwrap_or_else(|e| Err(e.into())))
    }
}

#[cfg(test)]
#[path = "sign_in_tests.rs"]
mod tests;
