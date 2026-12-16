//! jkbase's own addresses on the MX (§4(l)): `u-{token}@unsub.{suffix}` (RFC 8058's mailto
//! unsubscribe) and `confirm@unsub.{suffix}` (auto-replies to jkbase's confirmations). The server
//! names them at RCPT ([`PlatformRcpt`]), with the token it verified; the edge parses nothing out
//! of the address. Such a transaction holds no tenant's recipient ([`super::InboundHandler`]
//! refuses the mix with `452`), so nothing here is spooled, authenticated, metered or delivered:
//! the unsubscribes are recorded before the `250`, or the sender gets `451` and retries.
//! Nothing is ever replied to or bounced (P0-MAIL-3), and the mailto path has no Undo.

use std::collections::BTreeSet;
use std::net::IpAddr;

use jkbase_common::mail_inbound::PlatformRcpt;
use jkbase_common::mail_marketing::UnsubResponse;

use super::policy::InboundPolicy;
use crate::smtp::Reply;

/// Record each distinct unsubscribe in `actions` (a recipient named twice counts once). Every
/// call is idempotent on the server, so after a `451` the sender's retry applies what's left
/// and changes nothing already applied.
pub(super) async fn apply(
    policy: &dyn InboundPolicy,
    peer: IpAddr,
    actions: Vec<PlatformRcpt>,
) -> Reply {
    let tokens: BTreeSet<String> = actions
        .into_iter()
        .filter_map(|a| match a {
            PlatformRcpt::Unsubscribe { token } => Some(token),
            PlatformRcpt::Discard => None,
        })
        .collect();
    for token in &tokens {
        // The token is never logged: it's the recipient's unsubscribe capability.
        match policy.unsubscribe_mailto(token).await {
            Ok(UnsubResponse::Done { changed, .. }) => {
                tracing::info!(%peer, changed, "inbound: mailto unsubscribe recorded");
            }
            // Verified at RCPT, gone since (the project was deleted): nothing left to apply.
            Ok(UnsubResponse::Unknown) => {
                tracing::info!(%peer, "inbound: mailto unsubscribe for a token no longer known");
            }
            Err(e) => {
                tracing::warn!(%peer, error = %e, "inbound: recording a mailto unsubscribe failed");
                return Reply::new(451, "4.3.0", "temporary failure; try again");
            }
        }
    }
    Reply::new(250, "2.0.0", "ok")
}
