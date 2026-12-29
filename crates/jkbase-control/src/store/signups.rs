//! Making an account: the tenant and its first token together, or neither.

use super::token_replace::TokenRow;
use super::*;
use crate::auth::NewApiToken;

/// How many new accounts the platform takes.
#[derive(Debug, Clone, Copy)]
pub struct SignupPace {
    pub per_hour: usize,
    pub per_day: usize,
}

/// Why [`Store::sign_up`] made no account. Carried inside the `anyhow::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignupRefused {
    EmailTaken,
    /// The platform's [`SignupPace`] is reached; `wait_secs` until it takes another.
    TooMany {
        wait_secs: u64,
    },
}

impl std::fmt::Display for SignupRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmailTaken => write!(f, "an account with this email already exists"),
            Self::TooMany { .. } => write!(f, "too many new accounts lately; try again later"),
        }
    }
}

impl std::error::Error for SignupRefused {}

impl Store {
    /// Make the account `tenant` with its first `token`. Refuses ([`SignupRefused`]) an email that
    /// has one, and more accounts than `pace` (`None` = any number), counted by when the others
    /// were made. All in one transaction: two sign-ups at once can't share an email or the last
    /// place.
    pub fn sign_up(
        &self,
        tenant: &Tenant,
        token: &NewApiToken,
        pace: Option<SignupPace>,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut tenants = txn.open_table(TENANTS)?;
            let mut made = Vec::new();
            for row in tenants.iter()? {
                let other: Tenant = serde_json::from_slice(row?.1.value())?;
                if other.email == tenant.email {
                    return Err(SignupRefused::EmailTaken.into());
                }
                made.push(other.created_at);
            }
            if let Some(wait_secs) = pace.and_then(|p| p.wait(made, tenant.created_at)) {
                return Err(SignupRefused::TooMany { wait_secs }.into());
            }
            tenants.insert(tenant.id.as_str(), serde_json::to_vec(tenant)?.as_slice())?;
            api_tokens::put_in(&txn, &TokenRow::of(token))?;
        }
        txn.commit()?;
        self.tokens
            .changed(Some((&token.token.id, &token.fingerprint())), &[]);
        Ok(())
    }
}

impl SignupPace {
    /// Seconds until another account may be made after those of the times `made`; `None` = now.
    /// One from the future (the clock went back) counts as just made.
    fn wait(&self, mut made: Vec<u64>, now: u64) -> Option<u64> {
        made.sort_unstable_by(|a, b| b.cmp(a));
        [(self.per_hour, 3600), (self.per_day, 24 * 3600)]
            .into_iter()
            .filter_map(|(most, window)| {
                // The one that has to be older than `window` for there to be room.
                let nth = *made.get(most.checked_sub(1)?)?;
                let age = now.saturating_sub(nth);
                (age < window).then(|| window - age)
            })
            .max()
    }
}
