//! The SES v2 calls the provisioner makes, one method per operation, behind [`SesApi`] so the call
//! order and the idempotency mapping are testable without the network. [`SdkSes`] is the only
//! real implementation; every error it returns is reduced to the operation and SES's error code
//! (never the message, which can echo request content), so nothing a tenant controls and no key
//! material reaches a log line.

use aws_sdk_sesv2::Client;
use aws_sdk_sesv2::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_sesv2::operation::get_email_identity::GetEmailIdentityOutput;
use aws_sdk_sesv2::types::{
    BehaviorOnMxFailure, DkimSigningAttributes, DkimSigningAttributesOrigin, DkimStatus,
    EventDestinationDefinition, EventType, MailFromDomainStatus, ReputationEntityType, SendingStatus, SnsDestination,
    SuppressionOptions,
};

/// Every SES event jkbase-mail consumes (design §4(e)); opens and clicks are never tracked.
pub(crate) const EVENT_TYPES: [EventType; 6] = [
    EventType::Send,
    EventType::Reject,
    EventType::Bounce,
    EventType::Complaint,
    EventType::Delivery,
    EventType::DeliveryDelay,
];

/// What a call's failure means to the idempotent caller. `Failed` carries `"<Operation>: <code>"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SesError {
    AlreadyExists,
    NotFound,
    Failed(String),
}

impl std::fmt::Display for SesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SesError::AlreadyExists => f.write_str("already exists"),
            SesError::NotFound => f.write_str("not found"),
            SesError::Failed(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for SesError {}

pub(crate) type SesResult<T> = Result<T, SesError>;

/// A BYODKIM private key as SES takes it: base64 PKCS#1 DER. Deliberately not `Debug` or
/// `Display` (P0-MAIL-8: it leaves the host only in the request body).
pub(crate) struct SigningKey(pub(crate) String);

/// The SES v2 operations used, each named for its API action (the IAM action is `ses:<same>`).
#[async_trait::async_trait]
pub(crate) trait SesApi: Send + Sync {
    async fn create_tenant(&self, tenant: &str) -> SesResult<()>;
    /// The tenant's ARN (`…:tenant/<name>/<id>`), from GetTenant.
    async fn get_tenant_arn(&self, tenant: &str) -> SesResult<String>;
    async fn delete_tenant(&self, tenant: &str) -> SesResult<()>;
    /// CreateConfigurationSet with account-level suppression off (an empty `SuppressedReasons`).
    async fn create_configuration_set(&self, set: &str) -> SesResult<()>;
    /// PutConfigurationSetSuppressionOptions to an empty `SuppressedReasons`.
    async fn put_suppression_off(&self, set: &str) -> SesResult<()>;
    async fn delete_configuration_set(&self, set: &str) -> SesResult<()>;
    async fn create_event_destination(
        &self,
        set: &str,
        dest: &str,
        topic_arn: &str,
    ) -> SesResult<()>;
    async fn update_event_destination(
        &self,
        set: &str,
        dest: &str,
        topic_arn: &str,
    ) -> SesResult<()>;
    async fn create_association(&self, tenant: &str, resource_arn: &str) -> SesResult<()>;
    async fn delete_association(&self, tenant: &str, resource_arn: &str) -> SesResult<()>;
    async fn create_email_identity(
        &self,
        domain: &str,
        selector: &str,
        key: &SigningKey,
    ) -> SesResult<()>;
    /// PutEmailIdentityDkimSigningAttributes, origin EXTERNAL (BYODKIM).
    async fn put_dkim_signing(
        &self,
        domain: &str,
        selector: &str,
        key: &SigningKey,
    ) -> SesResult<()>;
    /// PutEmailIdentityMailFromAttributes, behaviour on MX failure RejectMessage.
    async fn put_mail_from(&self, domain: &str, mail_from: &str) -> SesResult<()>;
    async fn delete_email_identity(&self, domain: &str) -> SesResult<()>;
    /// GetEmailIdentity: see [`verified`].
    async fn identity_verified(&self, domain: &str) -> SesResult<bool>;
    /// UpdateReputationEntityCustomerManagedStatus on the tenant (a RESOURCE entity).
    async fn set_tenant_sending(&self, tenant_arn: &str, enabled: bool) -> SesResult<()>;
}

/// Map an SDK error to [`SesError`], keeping only the operation and SES's error code.
fn classify<E: ProvideErrorMetadata, R>(op: &'static str, e: SdkError<E, R>) -> SesError {
    match e.code() {
        Some("AlreadyExistsException") => SesError::AlreadyExists,
        Some("NotFoundException") => SesError::NotFound,
        Some(code) => SesError::Failed(format!("{op}: {}", printable(code))),
        None => SesError::Failed(format!(
            "{op}: {}",
            match e {
                SdkError::ConstructionFailure(_) => "request construction failed",
                SdkError::TimeoutError(_) => "timed out",
                SdkError::DispatchFailure(_) => "dispatch failed",
                SdkError::ResponseError(_) => "unreadable response",
                _ => "service error without a code",
            }
        )),
    }
}

/// An error code as SES sends it is `[A-Za-z]+`; anything else is truncated to that shape so a
/// hostile middlebox can't put arbitrary text in our logs.
fn printable(code: &str) -> String {
    code.chars()
        .take(64)
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn signing(selector: &str, key: &SigningKey) -> DkimSigningAttributes {
    DkimSigningAttributes::builder()
        .domain_signing_selector(selector)
        .domain_signing_private_key(key.0.as_str())
        .build()
}

fn event_destination(topic_arn: &str) -> SesResult<EventDestinationDefinition> {
    let sns = SnsDestination::builder()
        .topic_arn(topic_arn)
        .build()
        .map_err(|_| SesError::Failed("SnsDestination: incomplete".into()))?;
    Ok(EventDestinationDefinition::builder()
        .enabled(true)
        .set_matching_event_types(Some(EVENT_TYPES.to_vec()))
        .sns_destination(sns)
        .build())
}

fn suppression_off() -> SuppressionOptions {
    SuppressionOptions::builder()
        .set_suppressed_reasons(Some(Vec::new()))
        .build()
}

/// SES takes mail from an identity once it may send at all, its key is found in DNS and so is its
/// MAIL FROM domain (we have SES reject mail without one). A key that can't be looked up right now
/// was found before.
fn verified(r: &GetEmailIdentityOutput) -> bool {
    let dkim = r.dkim_attributes().and_then(|d| d.status());
    let mail_from = r.mail_from_attributes();
    r.verified_for_sending_status()
        && matches!(
            dkim,
            Some(DkimStatus::Success | DkimStatus::TemporaryFailure)
        )
        && mail_from
            .is_some_and(|m| *m.mail_from_domain_status() == MailFromDomainStatus::Success)
}

/// The live SES v2 client.
pub(crate) struct SdkSes(pub(crate) Client);

#[async_trait::async_trait]
impl SesApi for SdkSes {
    async fn create_tenant(&self, tenant: &str) -> SesResult<()> {
        let r = self.0.create_tenant().tenant_name(tenant).send().await;
        r.map(drop).map_err(|e| classify("CreateTenant", e))
    }
    async fn get_tenant_arn(&self, tenant: &str) -> SesResult<String> {
        let r = self.0.get_tenant().tenant_name(tenant).send().await;
        let out = r.map_err(|e| classify("GetTenant", e))?;
        out.tenant
            .and_then(|t| t.tenant_arn)
            .ok_or_else(|| SesError::Failed("GetTenant: no tenant ARN".into()))
    }
    async fn delete_tenant(&self, tenant: &str) -> SesResult<()> {
        let r = self.0.delete_tenant().tenant_name(tenant).send().await;
        r.map(drop).map_err(|e| classify("DeleteTenant", e))
    }
    async fn create_configuration_set(&self, set: &str) -> SesResult<()> {
        let r = self
            .0
            .create_configuration_set()
            .configuration_set_name(set)
            .suppression_options(suppression_off())
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("CreateConfigurationSet", e))
    }
    async fn put_suppression_off(&self, set: &str) -> SesResult<()> {
        let r = self
            .0
            .put_configuration_set_suppression_options()
            .configuration_set_name(set)
            .set_suppressed_reasons(Some(Vec::new()))
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("PutConfigurationSetSuppressionOptions", e))
    }
    async fn delete_configuration_set(&self, set: &str) -> SesResult<()> {
        let r = self
            .0
            .delete_configuration_set()
            .configuration_set_name(set)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("DeleteConfigurationSet", e))
    }
    async fn create_event_destination(
        &self,
        set: &str,
        dest: &str,
        topic_arn: &str,
    ) -> SesResult<()> {
        let r = self
            .0
            .create_configuration_set_event_destination()
            .configuration_set_name(set)
            .event_destination_name(dest)
            .event_destination(event_destination(topic_arn)?)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("CreateConfigurationSetEventDestination", e))
    }
    async fn update_event_destination(
        &self,
        set: &str,
        dest: &str,
        topic_arn: &str,
    ) -> SesResult<()> {
        let r = self
            .0
            .update_configuration_set_event_destination()
            .configuration_set_name(set)
            .event_destination_name(dest)
            .event_destination(event_destination(topic_arn)?)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("UpdateConfigurationSetEventDestination", e))
    }
    async fn create_association(&self, tenant: &str, resource_arn: &str) -> SesResult<()> {
        let r = self
            .0
            .create_tenant_resource_association()
            .tenant_name(tenant)
            .resource_arn(resource_arn)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("CreateTenantResourceAssociation", e))
    }
    async fn delete_association(&self, tenant: &str, resource_arn: &str) -> SesResult<()> {
        let r = self
            .0
            .delete_tenant_resource_association()
            .tenant_name(tenant)
            .resource_arn(resource_arn)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("DeleteTenantResourceAssociation", e))
    }
    async fn create_email_identity(
        &self,
        domain: &str,
        selector: &str,
        key: &SigningKey,
    ) -> SesResult<()> {
        let r = self
            .0
            .create_email_identity()
            .email_identity(domain)
            .dkim_signing_attributes(signing(selector, key))
            .send()
            .await;
        r.map(drop).map_err(|e| classify("CreateEmailIdentity", e))
    }
    async fn put_dkim_signing(
        &self,
        domain: &str,
        selector: &str,
        key: &SigningKey,
    ) -> SesResult<()> {
        let r = self
            .0
            .put_email_identity_dkim_signing_attributes()
            .email_identity(domain)
            .signing_attributes_origin(DkimSigningAttributesOrigin::External)
            .signing_attributes(signing(selector, key))
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("PutEmailIdentityDkimSigningAttributes", e))
    }
    async fn put_mail_from(&self, domain: &str, mail_from: &str) -> SesResult<()> {
        let r = self
            .0
            .put_email_identity_mail_from_attributes()
            .email_identity(domain)
            .mail_from_domain(mail_from)
            .behavior_on_mx_failure(BehaviorOnMxFailure::RejectMessage)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("PutEmailIdentityMailFromAttributes", e))
    }
    async fn delete_email_identity(&self, domain: &str) -> SesResult<()> {
        let r = self
            .0
            .delete_email_identity()
            .email_identity(domain)
            .send()
            .await;
        r.map(drop).map_err(|e| classify("DeleteEmailIdentity", e))
    }
    async fn identity_verified(&self, domain: &str) -> SesResult<bool> {
        let r = self.0.get_email_identity().email_identity(domain).send();
        let r = r.await.map_err(|e| classify("GetEmailIdentity", e))?;
        Ok(verified(&r))
    }
    async fn set_tenant_sending(&self, tenant_arn: &str, enabled: bool) -> SesResult<()> {
        let status = if enabled {
            SendingStatus::Enabled
        } else {
            SendingStatus::Disabled
        };
        let r = self
            .0
            .update_reputation_entity_customer_managed_status()
            .reputation_entity_type(ReputationEntityType::Resource)
            .reputation_entity_reference(tenant_arn)
            .sending_status(status)
            .send()
            .await;
        r.map(drop)
            .map_err(|e| classify("UpdateReputationEntityCustomerManagedStatus", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_sesv2::types::{DkimAttributes, MailFromAttributes};

    #[test]
    fn verified_takes_all_three() {
        use {DkimStatus as D, MailFromDomainStatus as M};
        let says = |sending: bool, dkim: D, from: M| {
            let from = MailFromAttributes::builder()
                .mail_from_domain("bounce.a.example")
                .mail_from_domain_status(from)
                .behavior_on_mx_failure(BehaviorOnMxFailure::RejectMessage);
            verified(
                &GetEmailIdentityOutput::builder()
                    .verified_for_sending_status(sending)
                    .dkim_attributes(DkimAttributes::builder().status(dkim).build())
                    .mail_from_attributes(from.build().unwrap())
                    .build(),
            )
        };
        assert!(says(true, D::Success, M::Success));
        assert!(says(true, D::TemporaryFailure, M::Success));
        assert!(!says(false, D::Success, M::Success));
        assert!(!says(true, D::Pending, M::Success));
        assert!(!says(true, D::Failed, M::Success));
        assert!(!says(true, D::Success, M::Pending));
        assert!(!says(true, D::Success, M::Failed));
        assert!(!verified(&GetEmailIdentityOutput::builder().build()));
    }
}
