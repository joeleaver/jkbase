//! Whose token a request came with, and who may have one checked against the **old tokens**, those
//! the store can't find by fingerprint yet (`store/api_tokens.rs`).
//!
//! Every token made or used since fingerprints is found by one lookup and never comes to the
//! [`Gate`]. A token that lookup doesn't know may be an old one, which takes an Argon2 check of each
//! old token to tell. That is needed once for each, so it may be slow, but it must not be refused
//! for long, nor called wrong without having been checked: clients forget a token on a 401.
//!
//! - **Few at a time:** [`AT_ONCE`] scans on the whole server, on blocking threads. Those waiting go
//!   in the order they came.
//! - **One at a time per network** (IPv4 address; IPv6 /48, as one customer may hold that much), so
//!   that networks take turns: each waits for one scan of another at most, not for all it asked for.
//! - **[`FAILURES`] per [`WINDOW`] and network.** Only a scan that found nothing counts, so a client
//!   with an old token never uses it up. There is no limit over all networks: one network's failures
//!   must not stop another's sign-in, and [`AT_ONCE`] already bounds the work.
//! - **A token found wrong is wrong for good**, as old tokens only become fewer. It is remembered and
//!   refused at once, so a forgotten job that goes on with an ended token doesn't use up the
//!   failures of the network it shares.
//!
//! So an old token may have to wait, for [`WINDOW`] at most if nothing on its network goes on
//! failing. It is then told "not now" (429, 503), never "wrong". Signing in with the password doesn't
//! come here and gives a token that never will.
//!
//! All of this goes when the old tokens do.

use super::*;
use axum::http::header;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const AT_ONCE: usize = 2;
const FAILURES: usize = 10;
const WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long a request waits for its turn.
const WAIT: Duration = Duration::from_secs(30);
/// How many wrong tokens are remembered. Beyond it they are forgotten, and cost a scan again.
const WRONG: usize = 4096;
const SWEEP: Duration = Duration::from_secs(60);

/// When a network's last scans found nothing. Held during one, which makes it the network's turn.
type Turn = Arc<tokio::sync::Mutex<Vec<Instant>>>;

pub struct Gate {
    networks: Mutex<Networks>,
    scans: Arc<Semaphore>,
    /// Fingerprints.
    wrong: Arc<Mutex<HashSet<String>>>,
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
            scans: Arc::new(Semaphore::new(AT_ONCE)),
            wrong: Default::default(),
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The network of an address as [`mailbox_setup::caller`] gives it. Those without share one.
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
pub(super) enum NotChecked {
    TooManyFailures(Duration),
    Busy,
}

impl IntoResponse for NotChecked {
    fn into_response(self) -> Response {
        let (status, why, secs) = match self {
            Self::TooManyFailures(wait) => (
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed sign-ins from your network",
                wait.as_secs().max(1),
            ),
            Self::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "too many sign-ins at the moment",
                10,
            ),
        };
        let error = format!(
            "{why}, so your token was not checked; try again in {secs} seconds, or sign in with \
             your password"
        );
        let retry = [(header::RETRY_AFTER, secs.to_string())];
        (status, retry, Json(ErrorResponse { error })).into_response()
    }
}

type Found = anyhow::Result<Option<(Tenant, String)>>;

/// Whose token `token` is, and its id, for a request from `address`.
pub(super) async fn authenticate(
    state: &AppState,
    address: Option<IpAddr>,
    token: String,
) -> Result<Found, NotChecked> {
    // In this order: see `Store::has_old_tokens`.
    let old = state.store.has_old_tokens();
    match state.store.find_api_token(&token) {
        Ok(None) if old => state.old_tokens.scan(&state.store, address, token).await,
        found => Ok(found),
    }
}

impl Gate {
    async fn scan(
        &self,
        store: &Store,
        address: Option<IpAddr>,
        token: String,
    ) -> Result<Found, NotChecked> {
        let fingerprint = auth::token_fingerprint(&token);
        if locked(&self.wrong).contains(&fingerprint) {
            return Ok(Ok(None));
        }
        let turn = locked(&self.networks).turn(network(address), Instant::now());
        let until = tokio::time::Instant::now() + WAIT;
        let Ok(mut turn) = tokio::time::timeout_at(until, turn.lock_owned()).await else {
            return Err(NotChecked::Busy);
        };
        // Requests come in bunches: the one before may have settled this token.
        match store.find_api_token(&token) {
            Ok(None) if locked(&self.wrong).contains(&fingerprint) => return Ok(Ok(None)),
            Ok(None) => {}
            found => return Ok(found),
        }
        if let Some(wait) = wait_after(&mut turn, Instant::now()) {
            return Err(NotChecked::TooManyFailures(wait));
        }
        let scans = self.scans.clone().acquire_owned();
        let Ok(Ok(permit)) = tokio::time::timeout_at(until, scans).await else {
            return Err(NotChecked::Busy);
        };
        let (store, wrong) = (store.clone(), self.wrong.clone());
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
#[path = "old_tokens_tests.rs"]
mod tests;
