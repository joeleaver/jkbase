//! [`SqsQueue`]: the event queue on SQS.
//!
//! The edge's IAM user may make exactly three calls on this one queue — `ReceiveMessage`,
//! `DeleteMessage`, `ChangeMessageVisibility` (which also allows its batch form, used for
//! renewals) — and this uses nothing else (no
//! `GetQueueAttributes`: the receive count comes with the message). Credentials are the same
//! static key pair as [`crate::backend::ses`], never the provider chain. The SDK's own retries are
//! off: the poller owns backoff.

use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use aws_sdk_sqs::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_sqs::error::DisplayErrorContext;
use aws_sdk_sqs::types::{ChangeMessageVisibilityBatchRequestEntry, MessageSystemAttributeName};

use super::{EventQueue, IN_HAND_SECS, QueueMessage};

/// SQS's longest long poll.
const WAIT_SECS: i32 = 20;
const MAX_MESSAGES: i32 = 10;
/// One call end to end; a receive takes up to [`WAIT_SECS`].
const OPERATION_TIMEOUT: Duration = Duration::from_secs(35);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// `https://sqs.<region>.amazonaws.com/<12-digit account>/<name>`, the region being the
/// configured one. Checked at boot so a typo fails loudly instead of every receive.
pub fn valid_queue_url(url: &str, region: &str) -> bool {
    let Some(rest) = url.strip_prefix(&format!("https://sqs.{region}.amazonaws.com/")) else {
        return false;
    };
    let Some((account, name)) = rest.split_once('/') else {
        return false;
    };
    let stem = name.strip_suffix(".fifo").unwrap_or(name);
    account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && (1..=80).contains(&name.len())
        && !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub struct SqsQueue {
    client: aws_sdk_sqs::Client,
    url: String,
}

impl SqsQueue {
    pub fn new(credentials: Credentials, region: &str, url: &str) -> anyhow::Result<Self> {
        if !valid_queue_url(url, region) {
            bail!(
                "SQS queue URL {url:?} is not https://sqs.{region}.amazonaws.com/<account>/<name>"
            );
        }
        let conf = aws_sdk_sqs::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .credentials_provider(credentials)
            .retry_config(aws_sdk_sqs::config::retry::RetryConfig::disabled())
            .timeout_config(
                aws_sdk_sqs::config::timeout::TimeoutConfig::builder()
                    .operation_timeout(OPERATION_TIMEOUT)
                    .connect_timeout(CONNECT_TIMEOUT)
                    .build(),
            )
            .build();
        Ok(Self {
            client: aws_sdk_sqs::Client::from_conf(conf),
            url: url.to_owned(),
        })
    }
}

#[async_trait]
impl EventQueue for SqsQueue {
    async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>> {
        let out = self
            .client
            .receive_message()
            .queue_url(&self.url)
            .max_number_of_messages(MAX_MESSAGES)
            .wait_time_seconds(WAIT_SECS)
            // The whole batch is hidden while it's in hand, whatever the queue's default.
            .visibility_timeout(IN_HAND_SECS as i32)
            .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", DisplayErrorContext(&e)))
            .context("SQS ReceiveMessage")?;
        let mut msgs = Vec::new();
        for m in out.messages() {
            // Without a receipt handle it can't be deleted or deferred; it comes back by itself.
            let Some(receipt) = m.receipt_handle() else {
                tracing::warn!("SQS message without a receipt handle");
                continue;
            };
            let receive_count = m
                .attributes()
                .and_then(|a| a.get(&MessageSystemAttributeName::ApproximateReceiveCount))
                .and_then(|n| n.parse().ok())
                .unwrap_or(1);
            msgs.push(QueueMessage {
                id: m.message_id().unwrap_or("?").to_owned(),
                receipt: receipt.to_owned(),
                // A missing body fails verification as malformed: poison, not a silent delete.
                body: m.body().unwrap_or_default().to_owned(),
                receive_count,
            });
        }
        Ok(msgs)
    }

    async fn delete(&self, receipt: &str) -> anyhow::Result<()> {
        self.client
            .delete_message()
            .queue_url(&self.url)
            .receipt_handle(receipt)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", DisplayErrorContext(&e)))
            .context("SQS DeleteMessage")?;
        Ok(())
    }

    async fn change_visibility(&self, receipt: &str, secs: u32) -> anyhow::Result<()> {
        self.client
            .change_message_visibility()
            .queue_url(&self.url)
            .receipt_handle(receipt)
            .visibility_timeout(i32::try_from(secs).unwrap_or(i32::MAX))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", DisplayErrorContext(&e)))
            .context("SQS ChangeMessageVisibility")?;
        Ok(())
    }

    async fn change_visibility_batch(
        &self,
        receipts: &[&str],
        secs: u32,
    ) -> anyhow::Result<Vec<bool>> {
        if receipts.is_empty() {
            return Ok(Vec::new());
        }
        let secs = i32::try_from(secs).unwrap_or(i32::MAX);
        let entries = receipts
            .iter()
            .enumerate()
            .map(|(i, r)| {
                ChangeMessageVisibilityBatchRequestEntry::builder()
                    .id(i.to_string())
                    .receipt_handle(*r)
                    .visibility_timeout(secs)
                    .build()
                    .context("SQS ChangeMessageVisibilityBatch entry")
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let out = self
            .client
            .change_message_visibility_batch()
            .queue_url(&self.url)
            .set_entries(Some(entries))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", DisplayErrorContext(&e)))
            .context("SQS ChangeMessageVisibilityBatch")?;
        let mut ok = vec![false; receipts.len()];
        for e in out.successful() {
            if let Some(slot) = e.id().parse::<usize>().ok().and_then(|i| ok.get_mut(i)) {
                *slot = true;
            }
        }
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_urls() {
        let r = "ca-central-1";
        assert!(valid_queue_url(
            "https://sqs.ca-central-1.amazonaws.com/315720995216/jkbase-mail-events",
            r
        ));
        assert!(valid_queue_url(
            "https://sqs.ca-central-1.amazonaws.com/315720995216/q.fifo",
            r
        ));
        for bad in [
            "https://sqs.us-east-1.amazonaws.com/315720995216/q",
            "http://sqs.ca-central-1.amazonaws.com/315720995216/q",
            "https://sqs.ca-central-1.amazonaws.com/31572099521/q",
            "https://sqs.ca-central-1.amazonaws.com/315720995216/",
            "https://sqs.ca-central-1.amazonaws.com/315720995216/a/b",
            "https://sqs.ca-central-1.amazonaws.com/315720995216/q?x",
            "https://sqs.ca-central-1.amazonaws.com.evil/315720995216/q",
            "https://sqs.ca-central-1.amazonaws.com/315720995216/.fifo",
        ] {
            assert!(!valid_queue_url(bad, r), "{bad}");
        }
    }
}
