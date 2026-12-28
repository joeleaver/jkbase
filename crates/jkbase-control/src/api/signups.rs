//! How fast new accounts may be made: from one address, and on the whole platform. Making one is
//! open to anyone, and each may have projects of its own.
//!
//! Only accounts that were made count. A refused try (a taken email, a weak password) uses nothing
//! up, and signing in to an account that exists never comes here.
//!
//! - **Per address** ([`Signups`]): in memory, so that no address is written down; a restart starts
//!   it anew. An office, school or mobile network may share one address, so there is room for a
//!   group to sign up together.
//! - **Overall** ([`SignupPace`]): counted from the accounts themselves, in the transaction that
//!   makes the next one, so neither a restart nor requests at once get past it.

use super::mailbox_setup::caller;
use super::*;
use crate::store::{SignupPace, SignupRefused};
use axum::http::header;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);
/// New accounts from one address (IPv6: one /64).
const PER_ADDRESS: [(usize, Duration); 2] = [(10, HOUR), (20, DAY)];
/// New accounts on the platform.
pub(super) const OVERALL: SignupPace = SignupPace {
    per_hour: 30,
    per_day: 100,
};

/// When each address made its accounts of the last day. Bounded by [`OVERALL`]: a place not kept
/// is given back.
#[derive(Default)]
pub struct Signups(Mutex<HashMap<Option<IpAddr>, Vec<Instant>>>);

impl Signups {
    /// Take a place for one new account from `address`, or how long until there is one. Those
    /// without an address share a count.
    fn take(&self, address: Option<IpAddr>, now: Instant) -> Result<Place<'_>, Duration> {
        let mut made = self.0.lock().unwrap_or_else(|e| e.into_inner());
        made.retain(|_, times| {
            times.retain(|t| now.duration_since(*t) < DAY);
            !times.is_empty()
        });
        let times = made.entry(address).or_default();
        let wait = PER_ADDRESS
            .iter()
            .filter_map(|(most, window)| {
                // Oldest first, so the `most`th from the end is the one that has to age out.
                let oldest = times.len().checked_sub(*most).map(|i| times[i])?;
                window.checked_sub(now.duration_since(oldest))
            })
            .filter(|wait| !wait.is_zero())
            .max();
        if let Some(wait) = wait {
            return Err(wait);
        }
        times.push(now);
        Ok(Place {
            signups: self,
            address,
            at: now,
            kept: false,
        })
    }
}

/// A place taken by [`Signups::take`]; given back on drop unless the account was made.
struct Place<'a> {
    signups: &'a Signups,
    address: Option<IpAddr>,
    at: Instant,
    kept: bool,
}

impl Place<'_> {
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let mut made = self.signups.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(times) = made.get_mut(&self.address) {
            if let Some(i) = times.iter().position(|t| *t == self.at) {
                times.remove(i);
            }
            if times.is_empty() {
                made.remove(&self.address);
            }
        }
    }
}

/// 429, with when to come back.
fn too_many(whose: &str, wait: Duration) -> Response {
    let secs = wait.as_secs().max(1);
    let when = match secs.div_ceil(60) {
        1 => "a minute".to_string(),
        m if m < 120 => format!("{m} minutes"),
        m => format!("{} hours", m.div_ceil(60)),
    };
    let error = format!(
        "too many new accounts {whose} lately; try again in {when}. Signing in to an account you \
         have works as always"
    );
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, secs.to_string())],
        Json(ErrorResponse { error }),
    )
        .into_response()
}

/// Make the account `email`, whose password `hash` makes the hash of, for the caller that `headers`
/// name. The answer to give if it wasn't made.
pub(super) fn sign_up(
    state: &AppState,
    headers: &HeaderMap,
    email: &str,
    hash: impl FnOnce() -> anyhow::Result<String>,
) -> Result<(String, String), Box<Response>> {
    let place = state
        .signups
        .take(caller(headers), Instant::now())
        .map_err(|wait| Box::new(too_many("from your network", wait)))?;
    let made = hash().and_then(|hash| {
        accounts::create_tenant_and_token(&state.store, email, Some(&hash), Some(OVERALL))
    });
    match made {
        Ok(account) => {
            place.keep();
            Ok(account)
        }
        Err(e) => Err(Box::new(match e.downcast_ref::<SignupRefused>() {
            Some(SignupRefused::EmailTaken) => {
                let error = e.to_string();
                (StatusCode::CONFLICT, Json(ErrorResponse { error })).into_response()
            }
            Some(SignupRefused::TooMany { wait_secs }) => {
                tracing::warn!("new accounts refused: the platform's limit is reached");
                too_many("on the platform", Duration::from_secs(*wait_secs))
            }
            None => internal_error(e),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn an_address_gets_ten_an_hour_and_twenty_a_day() {
        let s = Signups::default();
        let t0 = Instant::now();
        let a = ip("192.0.2.1");
        for _ in 0..10 {
            s.take(a, t0).unwrap().keep();
        }
        assert_eq!(s.take(a, t0).err(), Some(HOUR));
        assert_eq!(s.take(a, t0 + HOUR / 2).err(), Some(HOUR / 2));
        // Another address has its own count, and so do those without one.
        s.take(ip("192.0.2.2"), t0).unwrap().keep();
        s.take(None, t0).unwrap().keep();

        for _ in 0..10 {
            s.take(a, t0 + HOUR).unwrap().keep();
        }
        assert_eq!(s.take(a, t0 + 3 * HOUR).err(), Some(21 * HOUR));
        s.take(a, t0 + DAY).unwrap().keep();
    }

    #[test]
    fn a_place_not_kept_is_given_back() {
        let s = Signups::default();
        let now = Instant::now();
        let a = ip("192.0.2.1");
        for _ in 0..30 {
            drop(s.take(a, now).unwrap());
        }
        assert!(s.0.lock().unwrap().is_empty());
        // Places in use count: requests at once can't share the last one.
        let held: Vec<_> = (0..10).map(|_| s.take(a, now).unwrap()).collect();
        assert!(s.take(a, now).is_err());
        drop(held);
        assert!(s.take(a, now).is_ok());
    }

    #[test]
    fn addresses_are_forgotten_after_a_day() {
        let s = Signups::default();
        let t0 = Instant::now();
        s.take(ip("192.0.2.1"), t0).unwrap().keep();
        s.take(ip("192.0.2.2"), t0 + DAY).unwrap().keep();
        assert_eq!(s.0.lock().unwrap().len(), 1);
    }
}
