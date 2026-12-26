//! The SES side of mail provisioning (design §4(e), D11, D12): [`SesProvisioner`] implements
//! `jkbase_control::mail::provision::MailProvider` over SES v2 with the `jkbase-mail-control` IAM
//! user, which can provision but never send. One provider tenant per (project, stream), with a
//! configuration set of the same name that has account-level suppression off (jkbase keeps its
//! own per-project list) and sends its events to our one SNS topic.
//!
//! Idempotency is mapped here, once: an `AlreadyExists` on an ensure re-asserts the state that
//! the create would have set (suppression, event destination, signing key), a `NotFound` on a
//! delete succeeds. The trait's caller records each step, so a crash anywhere resumes cleanly.

pub(crate) mod api;
mod credentials;
mod key;
#[cfg(test)]
mod tests;

use anyhow::{Result, anyhow, bail};
use api::{SdkSes, SesApi, SesError, SesResult};
use jkbase_control::mail::dkim::DkimKey;
use jkbase_control::mail::provision::{MailProvider, ProviderGone};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) use credentials::read_credentials;

/// The one event destination on every configuration set.
pub(crate) const EVENT_DESTINATION: &str = "jkbase-events";
/// A provisioning call that hangs must not stall the pass forever (the loop retries next pass).
const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Where our SES resources live: the account and region, taken from the configured SNS topic's
/// ARN (design §4(e): topic, configuration sets and identities are all in our one account and
/// region). Resource ARNs for associations are built from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SesScope {
    partition: String,
    region: String,
    account: String,
    topic_arn: String,
}

impl SesScope {
    /// `topic_arn` must be `arn:<partition>:sns:<region>:<12-digit account>:<topic>` in `region`.
    pub(crate) fn new(topic_arn: &str, region: &str) -> Result<Self> {
        let parts: Vec<&str> = topic_arn.split(':').collect();
        let [arn, partition, service, topic_region, account, name] = parts[..] else {
            bail!("--mail-ses-events-topic-arn is not an SNS topic ARN");
        };
        let partition_ok = matches!(partition, "aws" | "aws-cn" | "aws-us-gov");
        let name_ok = !name.is_empty()
            && name.len() <= 256
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let account_ok = account.len() == 12 && account.bytes().all(|b| b.is_ascii_digit());
        if arn != "arn" || !partition_ok || service != "sns" || !account_ok || !name_ok {
            bail!("--mail-ses-events-topic-arn is not an SNS topic ARN");
        }
        if topic_region != region {
            bail!("the mail events topic is in {topic_region}, not the SES region {region}");
        }
        Ok(Self {
            partition: partition.into(),
            region: region.into(),
            account: account.into(),
            topic_arn: topic_arn.into(),
        })
    }

    fn arn_prefix(&self) -> String {
        format!(
            "arn:{}:ses:{}:{}:",
            self.partition, self.region, self.account
        )
    }

    fn configuration_set_arn(&self, set: &str) -> String {
        format!("{}configuration-set/{set}", self.arn_prefix())
    }

    fn identity_arn(&self, domain: &str) -> String {
        format!("{}identity/{domain}", self.arn_prefix())
    }

    /// A tenant ARN GetTenant returned is ours (`…:tenant/<name>/<id>`): never pause or resume an
    /// entity outside our account, region and tenant name, whatever a response says.
    fn owns_tenant_arn(&self, arn: &str, tenant: &str) -> bool {
        arn.strip_prefix(&self.arn_prefix())
            .and_then(|rest| rest.strip_prefix("tenant/"))
            .and_then(|rest| rest.strip_prefix(tenant))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

pub(crate) struct SesProvisioner {
    api: Arc<dyn SesApi>,
    scope: SesScope,
}

impl SesProvisioner {
    pub(crate) fn with_api(api: Arc<dyn SesApi>, scope: SesScope) -> Self {
        Self { api, scope }
    }

    /// The live provisioner: static credentials from `credentials_file` (no provider chain, so no
    /// IMDS/SSO/STS lookups), the SES region, and the events topic. Reads only local files.
    pub(crate) fn from_files(
        credentials_file: &Path,
        region: &str,
        topic_arn: &str,
    ) -> Result<Self> {
        let scope = SesScope::new(topic_arn, region)?;
        let creds = read_credentials(credentials_file)?;
        let timeouts = aws_sdk_sesv2::config::timeout::TimeoutConfig::builder()
            .operation_timeout(OPERATION_TIMEOUT)
            .build();
        let conf = aws_sdk_sesv2::Config::builder()
            .behavior_version(aws_sdk_sesv2::config::BehaviorVersion::latest())
            .region(aws_sdk_sesv2::config::Region::new(region.to_string()))
            .credentials_provider(creds)
            .timeout_config(timeouts)
            .build();
        let client = aws_sdk_sesv2::Client::from_conf(conf);
        Ok(Self::with_api(Arc::new(SdkSes(client)), scope))
    }
}

/// `Ok` for success or `AlreadyExists` (an ensure that found it done).
fn exists_ok(r: SesResult<()>) -> Result<()> {
    match r {
        Ok(()) | Err(SesError::AlreadyExists) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `Ok` for success or `NotFound` (a delete that found it gone).
fn gone_ok(r: SesResult<()>) -> Result<()> {
    match r {
        Ok(()) | Err(SesError::NotFound) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// A `NotFound` on a call that acts on a resource we recorded as existing: [`ProviderGone`], so
/// the pass drops the record and re-creates the resource.
fn gone_is_gone(r: SesResult<()>) -> Result<()> {
    match r {
        Ok(()) => Ok(()),
        Err(SesError::NotFound) => Err(ProviderGone.into()),
        Err(e) => Err(e.into()),
    }
}

#[async_trait::async_trait]
impl MailProvider for SesProvisioner {
    async fn ensure_tenant(&self, tenant: &str) -> Result<()> {
        let api = &self.api;
        exists_ok(api.create_tenant(tenant).await)?;
        // The set has the tenant's name. If it already existed (a crash after creating it, or a
        // hand edit) its suppression and destination are re-asserted, not assumed.
        match api.create_configuration_set(tenant).await {
            Ok(()) => {}
            Err(SesError::AlreadyExists) => api.put_suppression_off(tenant).await?,
            Err(e) => return Err(e.into()),
        }
        let topic = &self.scope.topic_arn;
        match api
            .create_event_destination(tenant, EVENT_DESTINATION, topic)
            .await
        {
            Ok(()) => {}
            Err(SesError::AlreadyExists) => {
                api.update_event_destination(tenant, EVENT_DESTINATION, topic)
                    .await?
            }
            Err(e) => return Err(e.into()),
        }
        exists_ok(
            api.create_association(tenant, &self.scope.configuration_set_arn(tenant))
                .await,
        )
    }

    /// Association, then the set (its event destination goes with it), then the tenant.
    async fn delete_tenant(&self, tenant: &str) -> Result<()> {
        let api = &self.api;
        gone_ok(
            api.delete_association(tenant, &self.scope.configuration_set_arn(tenant))
                .await,
        )?;
        gone_ok(api.delete_configuration_set(tenant).await)?;
        gone_ok(api.delete_tenant(tenant).await)
    }

    async fn ensure_identity(&self, domain: &str, key: &DkimKey) -> Result<()> {
        let signing = key::byodkim_private_key(key)?;
        let selector = key.selector.as_str();
        match self
            .api
            .create_email_identity(domain, selector, &signing)
            .await
        {
            Ok(()) => {}
            // It exists (our crash mid-step, or a domain another project held): bring it to
            // exactly this key, which also moves an Easy-DKIM identity to BYODKIM.
            Err(SesError::AlreadyExists) => {
                self.api
                    .put_dkim_signing(domain, selector, &signing)
                    .await?
            }
            Err(e) => return Err(e.into()),
        }
        Ok(self
            .api
            .put_mail_from(domain, &format!("bounce.{domain}"))
            .await?)
    }

    async fn set_signing_key(&self, domain: &str, key: &DkimKey) -> Result<()> {
        let signing = key::byodkim_private_key(key)?;
        gone_is_gone(
            self.api
                .put_dkim_signing(domain, key.selector.as_str(), &signing)
                .await,
        )
    }

    async fn associate(&self, tenant: &str, domain: &str) -> Result<()> {
        exists_ok(
            self.api
                .create_association(tenant, &self.scope.identity_arn(domain))
                .await,
        )
    }

    async fn dissociate(&self, tenant: &str, domain: &str) -> Result<()> {
        gone_ok(
            self.api
                .delete_association(tenant, &self.scope.identity_arn(domain))
                .await,
        )
    }

    async fn delete_identity(&self, domain: &str) -> Result<()> {
        gone_ok(self.api.delete_email_identity(domain).await)
    }

    /// The tenant's customer-managed sending status: DISABLED to pause, ENABLED to resume. SES's
    /// own status (its auto-pause) is separate; ENABLED never lifts that, and REINSTATED (sending
    /// despite open findings) is never used.
    async fn set_paused(&self, tenant: &str, paused: bool) -> Result<()> {
        let arn = match self.api.get_tenant_arn(tenant).await {
            Ok(arn) => arn,
            Err(SesError::NotFound) => return Err(ProviderGone.into()),
            Err(e) => return Err(anyhow!(e).context(format!("looking up tenant {tenant}"))),
        };
        if !self.scope.owns_tenant_arn(&arn, tenant) {
            return Err(anyhow!(
                "GetTenant returned an ARN outside our account for {tenant}"
            ));
        }
        gone_is_gone(self.api.set_tenant_sending(&arn, !paused).await)
    }

    async fn identity_verified(&self, domain: &str) -> Result<bool> {
        match self.api.identity_verified(domain).await {
            Ok(verified) => Ok(verified),
            Err(SesError::NotFound) => Err(ProviderGone.into()),
            Err(e) => Err(e.into()),
        }
    }
}
