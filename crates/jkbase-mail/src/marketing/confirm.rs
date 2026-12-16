//! The re-subscribe confirmation worker (design §4(l), D16). The server decides which
//! confirmations are due (its queue, the project's cap, each address's 30-day window) and leases
//! them here; this worker builds each one from jkbase's fixed text and hands it to the delivery
//! backend on the project's own marketing tenant and configuration set (`prj-…-mk`), then reports
//! the outcome.
//!
//! A confirmation is jkbase's mail, not the tenant's: From and envelope sender are
//! `confirm@unsub.m.{domain}` (whose MAIL FROM is jkbase's, so bounces and auto-replies come back
//! to jkbase and are discarded), there is no Reply-To, and the only variable text is the verified
//! sender domain and the link. It never goes through the send gate and never counts against the
//! project's send cap.
//!
//! A lease the worker doesn't report on in time (a crash between submit and report) is handed out
//! again, so a confirmation can, rarely, be sent twice; it is never lost.

use std::sync::Arc;
use std::time::Duration;

use jkbase_common::mail_marketing::{ConfirmFailed, ConfirmItem, ConfirmSubmitted};
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address;
use mail_builder::headers::date::Date;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::text::Text;

use super::MarketingClient;
use crate::backend::{DeliveryBackend, Submission, SubmitError};

/// How often the worker asks for due confirmations.
pub const CONFIRM_POLL: Duration = Duration::from_secs(60);
/// Confirmations asked for per lease.
const LEASE_MAX: u32 = 20;

/// The confirmation's fixed text.
pub fn build(item: &ConfirmItem, now_unix: u64) -> Option<Vec<u8>> {
    let domain = item.from.rsplit_once('@')?.1;
    let text = format!(
        "Someone, hopefully you, asked to get mail from {d} again at this address.\r\n\r\n\
To choose what to receive, open this link within 7 days:\r\n\r\n{link}\r\n\r\n\
If it wasn't you, ignore this email: nothing changes unless you open the link and save.\r\n\r\n\
This message was sent by jkbase, which delivers mail for {d}. Replies are not read.\r\n",
        d = item.sender_domain,
        link = item.link,
    );
    MessageBuilder::new()
        .from(Address::new_address(None::<&str>, item.from.as_str()))
        .to(Address::new_address(None::<&str>, item.to.as_str()))
        .subject(format!("Get mail from {} again?", item.sender_domain))
        .message_id(MessageId::new(format!("{}@{domain}", item.conf_id)))
        .date(Date::new(now_unix as i64))
        .header("Auto-Submitted", Text::new("auto-generated"))
        .text_body(text)
        .write_to_vec()
        .ok()
}

pub struct ConfirmWorker {
    client: Arc<dyn MarketingClient>,
    backend: Arc<dyn DeliveryBackend>,
}

impl ConfirmWorker {
    pub fn new(client: Arc<dyn MarketingClient>, backend: Arc<dyn DeliveryBackend>) -> Self {
        Self { client, backend }
    }

    pub async fn run(self) {
        loop {
            match self.tick(crate::now_unix()).await {
                // A full lease all sent: there may be more due now. (Not after a provider
                // hiccup, which would only lease the same ones straight back.)
                Ok(sent) if sent as u32 >= LEASE_MAX => continue,
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "confirmation lease failed"),
            }
            tokio::time::sleep(CONFIRM_POLL).await;
        }
    }

    /// Lease, send and report one batch; how many the provider took.
    pub async fn tick(&self, now: u64) -> Result<usize, crate::policy::PolicyError> {
        let lease = self.client.confirm_lease(LEASE_MAX).await?;
        let mut sent = 0;
        for item in lease.items {
            sent += usize::from(self.send_one(&item, now).await);
        }
        Ok(sent)
    }

    async fn send_one(&self, item: &ConfirmItem, now: u64) -> bool {
        let Some(raw) = build(item, now) else {
            tracing::error!(conf_id = %item.conf_id, "confirmation could not be built");
            self.failed(&item.conf_id, true).await;
            return false;
        };
        let rcpt = [item.to.clone()];
        let sub = Submission {
            msg_id: &item.conf_id,
            raw: &raw,
            from: &item.from,
            recipients: &rcpt,
            provider_tenant: &item.provider_tenant,
            configuration_set: &item.configuration_set,
        };
        match self.backend.submit(&sub).await {
            Ok(provider_message_id) => {
                let r = ConfirmSubmitted {
                    conf_id: item.conf_id.clone(),
                    provider_message_id,
                };
                if let Err(e) = self.client.confirm_submitted(&r).await {
                    // The lease runs out and the confirmation may be sent again (see the module).
                    tracing::warn!(conf_id = %item.conf_id, error = %e, "confirmation report failed");
                }
                true
            }
            Err(SubmitError::Permanent(code)) => {
                tracing::warn!(conf_id = %item.conf_id, code = %code, "confirmation refused by provider");
                self.failed(&item.conf_id, true).await;
                false
            }
            Err(SubmitError::Temporary(e)) => {
                tracing::info!(conf_id = %item.conf_id, error = %e, "confirmation deferred");
                self.failed(&item.conf_id, false).await;
                false
            }
        }
    }

    async fn failed(&self, conf_id: &str, permanent: bool) {
        let r = ConfirmFailed {
            conf_id: conf_id.into(),
            permanent,
        };
        if let Err(e) = self.client.confirm_failed(&r).await {
            tracing::warn!(conf_id, error = %e, "confirmation failure report failed");
        }
    }
}
