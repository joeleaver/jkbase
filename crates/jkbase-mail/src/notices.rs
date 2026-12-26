//! Notices to a project's owner about mail that waits for its mailboxes: leased from the server,
//! which decides what is due (`jkbase_common::mail_notice`), put into words here and sent on
//! jkbase's own provider tenant. As with the confirmations ([`crate::marketing::confirm`]), none is
//! sent close to its lease's end, and the report of one that was sent is tried a few times. If all
//! fail, the server makes a new notice: the owner hears twice, never not at all.
//!
//! Plain text, without a link: all that varies is numbers, the project's name and its mailboxes'
//! addresses. What strangers wrote stays in the console.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jkbase_common::mail_notice::*;
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address;
use mail_builder::headers::date::Date;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::text::Text;

use crate::backend::{DeliveryBackend, Submission, SubmitError};
use crate::marketing::confirm::LEASE_MARGIN;
use crate::policy::{PolicyError, UdsPolicyClient};

const POLL: Duration = Duration::from_secs(60);
const LEASE_MAX: u32 = 20;
const REPORT_TRIES: u32 = 4;

#[async_trait]
pub trait NoticeClient: Send + Sync {
    async fn lease(&self, max: u32) -> Result<NoticeLease, PolicyError>;
    async fn submitted(&self, r: &NoticeSubmitted) -> Result<(), PolicyError>;
    async fn failed(&self, r: &NoticeFailed) -> Result<(), PolicyError>;
}

#[async_trait]
impl NoticeClient for UdsPolicyClient {
    async fn lease(&self, max: u32) -> Result<NoticeLease, PolicyError> {
        self.call(PATH_NOTICE_LEASE, &NoticeLeaseRequest { max })
            .await
    }
    async fn submitted(&self, r: &NoticeSubmitted) -> Result<(), PolicyError> {
        self.report(PATH_NOTICE_SUBMITTED, r).await
    }
    async fn failed(&self, r: &NoticeFailed) -> Result<(), PolicyError> {
        self.report(PATH_NOTICE_FAILED, r).await
    }
}

fn letters(n: u64) -> String {
    match n {
        1 => "1 letter".into(),
        n => format!("{n} letters"),
    }
}

fn subject(i: &NoticeItem) -> String {
    let n = &i.news;
    let what = match (n.shut, n.lost > 0, n.set_aside > 0) {
        (true, ..) => "Mailboxes take no new mail",
        (_, true, _) => "Mail for your mailboxes was lost",
        (_, _, true) => "Mail for your mailboxes will be deleted",
        _ => "Mail for your mailboxes is waiting",
    };
    format!("{what}: project {}", i.project)
}

/// The notice's words, line by line as they are sent.
pub fn words(i: &NoticeItem) -> String {
    let n = &i.news;
    let mut t = format!(
        "About the mailboxes of your jkbase project {}.\n",
        i.project
    );
    if n.shut {
        t += "\nTheir mail server hasn't answered for an hour, so they take no new mail for now. \
              Senders'\nmail servers keep it and try again. This ends by itself once the server answers.\n";
    }
    if n.lost > 0 {
        let _ = writeln!(
            t,
            "\n{} we had accepted could not be kept and can't be delivered. The project's mail log\n\
             says for which mailbox. We are sorry.",
            letters(n.lost)
        );
    }
    if n.set_aside > 0 {
        let _ = writeln!(
            t,
            "\n{} couldn't be delivered for 14 days and we no longer try. We keep them for at least 30\n\
             more days, then they are deleted. Until then you can have them delivered.",
            letters(n.set_aside)
        );
    }
    if n.held > 0 {
        let _ = writeln!(
            t,
            "\n{} couldn't be delivered yet. We keep trying. A mailbox that is full takes mail again\n\
             once there is room.",
            letters(n.held)
        );
    }
    if !n.mailboxes.is_empty() {
        t += "\n";
    }
    for m in &n.mailboxes {
        let of: Vec<String> = [(m.held, "waiting"), (m.set_aside, "set aside")]
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        let name = match m.address.as_str() {
            "" => "(a mailbox we can't read)",
            a => a,
        };
        let _ = writeln!(t, "  {name}: {}", of.join(", "));
    }
    if n.more_mailboxes > 0 {
        let _ = writeln!(t, "  and {} more mailboxes", n.more_mailboxes);
    }
    t += "\nTo see this mail, open the project's Mail page in the jkbase console, or run:\n\n  \
          jkbase mail mailbox held list\n\n\
          You get this because the project is yours. Replies are not read.\n";
    t
}

fn build(i: &NoticeItem, now: u64) -> Option<Vec<u8>> {
    let domain = i.from.rsplit_once('@')?.1;
    MessageBuilder::new()
        .from(Address::new_address(Some("jkbase"), i.from.as_str()))
        .to(Address::new_address(None::<&str>, i.to.as_str()))
        .subject(subject(i))
        .message_id(MessageId::new(format!("{}@{domain}", i.notice_id)))
        .date(Date::new(now as i64))
        .header("Auto-Submitted", Text::new("auto-generated"))
        .text_body(words(i).replace('\n', "\r\n"))
        .write_to_vec()
        .ok()
}

pub struct NoticeWorker {
    client: Arc<dyn NoticeClient>,
    backend: Arc<dyn DeliveryBackend>,
}

impl NoticeWorker {
    pub fn new(client: Arc<dyn NoticeClient>, backend: Arc<dyn DeliveryBackend>) -> Self {
        Self { client, backend }
    }

    pub async fn run(self) {
        loop {
            match self.tick(crate::now_unix()).await {
                Ok(()) => {}
                // A server from before the notices has none.
                Err(PolicyError::Retryable(e)) if e == "HTTP 404" => {}
                Err(e) => tracing::warn!(error = %e, "asking for notices failed"),
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Lease, send and report one batch.
    pub async fn tick(&self, now: u64) -> Result<(), PolicyError> {
        let begun = tokio::time::Instant::now();
        for item in self.client.lease(LEASE_MAX).await?.items {
            self.send(&item, now + begun.elapsed().as_secs()).await;
        }
        Ok(())
    }

    async fn send(&self, i: &NoticeItem, now: u64) {
        if now.saturating_add(LEASE_MARGIN) >= i.lease_until {
            tracing::warn!(notice = %i.notice_id, "notice lease too close to its end; left");
            return;
        }
        let Some(raw) = build(i, now) else {
            tracing::error!(notice = %i.notice_id, "notice could not be built");
            return self.failed(i, true).await;
        };
        let to = [i.to.clone()];
        let sub = Submission {
            msg_id: &i.notice_id,
            raw: &raw,
            from: &i.from,
            recipients: &to,
            provider_tenant: &i.provider_tenant,
            configuration_set: &i.configuration_set,
        };
        match self.backend.submit(&sub).await {
            Ok(provider_message_id) => {
                let r = NoticeSubmitted {
                    notice_id: i.notice_id.clone(),
                    provider_message_id,
                };
                for n in 1..=REPORT_TRIES {
                    match self.client.submitted(&r).await {
                        Ok(()) => return,
                        Err(e) if n == REPORT_TRIES => {
                            tracing::warn!(notice = %i.notice_id, error = %e, "notice report failed");
                        }
                        Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
                    }
                }
            }
            Err(SubmitError::Permanent(code) | SubmitError::NotVerified(code)) => {
                tracing::warn!(notice = %i.notice_id, %code, "notice refused by provider");
                self.failed(i, true).await;
            }
            Err(SubmitError::Temporary(e)) => {
                tracing::info!(notice = %i.notice_id, error = %e, "notice deferred");
                self.failed(i, false).await;
            }
        }
    }

    async fn failed(&self, i: &NoticeItem, permanent: bool) {
        let r = NoticeFailed {
            notice_id: i.notice_id.clone(),
            permanent,
        };
        if let Err(e) = self.client.failed(&r).await {
            tracing::warn!(notice = %i.notice_id, error = %e, "notice failure report failed");
        }
    }
}

#[cfg(test)]
#[path = "notices_tests.rs"]
mod tests;
