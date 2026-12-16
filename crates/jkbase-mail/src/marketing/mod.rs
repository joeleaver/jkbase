//! The marketing stream's public side (design §4(l)): the pages on `mail.{domain}` a recipient
//! reaches from a marketing message or a tenant's signup form ([`pages`]), the re-subscribe form's
//! proof of work ([`pow`]), and the worker that sends re-subscribe confirmations ([`confirm`]).
//!
//! Like the rest of the edge this holds no state that matters: every unsubscribe, Undo and
//! confirmation is the server's, asked over the policy socket through [`MarketingClient`]. What
//! the edge owns is the shape of the answers: a GET never changes anything (link scanners
//! prefetch them), the re-subscribe form answers the same page whatever the server would decide,
//! and no page carries anything the tenant wrote (P0-MAIL-11).

pub mod confirm;
mod html;
pub mod pages;
pub mod pow;

use async_trait::async_trait;
use jkbase_common::mail_marketing::*;

use crate::policy::{PolicyError, UdsPolicyClient};

/// The server's marketing paths, as the edge uses them. Kept apart from
/// [`crate::policy::PolicyClient`] so the send path's trait (and its test doubles) doesn't grow.
#[async_trait]
pub trait MarketingClient: Send + Sync {
    async fn lookup(&self, token: &str) -> Result<LookupResponse, PolicyError>;
    async fn unsubscribe(&self, req: &UnsubRequest) -> Result<UnsubResponse, PolicyError>;
    async fn undo(&self, token: &str, nonce: &str) -> Result<UndoResponse, PolicyError>;
    /// An unsubscribe that arrived by mail at `u-{token}@unsub.m.{domain}` (the inbound MX's
    /// call; it never replies or bounces, P0-MAIL-3).
    async fn unsubscribe_mailto(&self, token: &str) -> Result<UnsubResponse, PolicyError>;
    async fn resubscribe_request(&self, req: &ResubRequest) -> Result<(), PolicyError>;
    async fn confirm_view(&self, token: &str) -> Result<ConfirmView, PolicyError>;
    async fn confirm_apply(&self, req: &ConfirmApplyRequest)
    -> Result<ConfirmApplied, PolicyError>;
    async fn confirm_lease(&self, max: u32) -> Result<ConfirmLease, PolicyError>;
    async fn confirm_submitted(&self, r: &ConfirmSubmitted) -> Result<(), PolicyError>;
    async fn confirm_failed(&self, r: &ConfirmFailed) -> Result<(), PolicyError>;
}

fn token(t: &str) -> TokenRequest {
    TokenRequest { token: t.into() }
}

#[async_trait]
impl MarketingClient for UdsPolicyClient {
    async fn lookup(&self, t: &str) -> Result<LookupResponse, PolicyError> {
        self.call(PATH_UNSUB_LOOKUP, &token(t)).await
    }

    async fn unsubscribe(&self, req: &UnsubRequest) -> Result<UnsubResponse, PolicyError> {
        self.call(PATH_UNSUB, req).await
    }

    async fn undo(&self, t: &str, nonce: &str) -> Result<UndoResponse, PolicyError> {
        let req = UndoRequest {
            token: t.into(),
            nonce: nonce.into(),
        };
        self.call(PATH_UNSUB_UNDO, &req).await
    }

    async fn unsubscribe_mailto(&self, t: &str) -> Result<UnsubResponse, PolicyError> {
        self.call(PATH_UNSUB_MAILTO, &token(t)).await
    }

    async fn resubscribe_request(&self, req: &ResubRequest) -> Result<(), PolicyError> {
        self.report(PATH_RESUB_REQUEST, req).await
    }

    async fn confirm_view(&self, t: &str) -> Result<ConfirmView, PolicyError> {
        self.call(PATH_CONFIRM_VIEW, &token(t)).await
    }

    async fn confirm_apply(
        &self,
        req: &ConfirmApplyRequest,
    ) -> Result<ConfirmApplied, PolicyError> {
        self.call(PATH_CONFIRM_APPLY, req).await
    }

    async fn confirm_lease(&self, max: u32) -> Result<ConfirmLease, PolicyError> {
        self.call(PATH_CONFIRM_LEASE, &ConfirmLeaseRequest { max })
            .await
    }

    async fn confirm_submitted(&self, r: &ConfirmSubmitted) -> Result<(), PolicyError> {
        self.report(PATH_CONFIRM_SUBMITTED, r).await
    }

    async fn confirm_failed(&self, r: &ConfirmFailed) -> Result<(), PolicyError> {
        self.report(PATH_CONFIRM_FAILED, r).await
    }
}
