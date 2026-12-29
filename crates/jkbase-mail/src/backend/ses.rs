//! [`SesBackend`]: SES v2 `SendEmail` with raw content (§4(e), D2).
//!
//! Tenancy goes only through API parameters — `TenantName`, `ConfigurationSetName` — taken from
//! the server's authorization; the raw bytes carry no `X-SES-*` header (P0-MAIL-2). The envelope
//! is explicit (`Destination.ToAddresses`) so SES never reads recipients out of headers, and
//! `FromEmailAddress` is the header From the policy gate checked.
//!
//! The credential is a send-only key pair from a 0600 drop-in, never the provider chain (no SSO,
//! STS or IMDS in this sandbox). The SDK's own retries are off: the worker owns backoff and the
//! 24 h horizon, and an SDK retry inside one attempt would only hide throttling from it.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use aws_sdk_sesv2::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_sesv2::error::{ProvideErrorMetadata as _, SdkError};
use aws_sdk_sesv2::operation::send_email::SendEmailError;
use aws_sdk_sesv2::primitives::Blob;
use aws_sdk_sesv2::types::{Destination, EmailContent, RawMessage};

use super::{DeliveryBackend, Submission, SubmitError};
use crate::letter_ids::provider_host;

/// One `SendEmail` call, end to end. Raw messages are at most 10 MiB, and letters
/// 25 MiB (a third more as sent).
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` from an env-style file: one `KEY=VALUE` per line,
/// blank lines and `#` comments allowed, anything else refused. The same format `jkbase-server`'s
/// provisioner reads. A file group or others can read is refused: it's a credential
/// ([`is_private`]).
pub fn load_credentials(path: &Path) -> anyhow::Result<Credentials> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let handed_over = std::env::var_os("CREDENTIALS_DIRECTORY");
    let by_systemd = handed_over.is_some_and(|dir| path.parent() == Some(Path::new(&dir)));
    if !is_private(meta.mode(), meta.uid(), meta.gid(), by_systemd) {
        bail!(
            "{} is readable by group or others; chmod 600 it",
            path.display()
        );
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_credentials(&text).with_context(|| format!("in {}", path.display()))
}

/// Whether only root and one user, its owner or the one systemd let in, can read a file.
///
/// `by_systemd`: it lies in the unit's `$CREDENTIALS_DIRECTORY`. There systemd leaves a
/// `LoadCredential=` file to root:root and lets the unit's user read it by an ACL, whose mask is what
/// `stat` shows as the group's bits: 0440, though no group was let in. So a root:root file there may
/// show the group reading, and nothing more. (Where it can't set an ACL it gives the user a 0400 file.)
fn is_private(mode: u32, uid: u32, gid: u32, by_systemd: bool) -> bool {
    let acl_mask = if by_systemd && (uid, gid) == (0, 0) {
        0o040
    } else {
        0
    };
    mode & 0o077 & !acl_mask == 0
}

fn parse_credentials(text: &str) -> anyhow::Result<Credentials> {
    let (mut id, mut secret) = (None, None);
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Never echo the line: it may hold the secret.
        let Some((k, v)) = line.split_once('=') else {
            bail!("line {}: not KEY=VALUE", n + 1);
        };
        let v = v.trim();
        let slot = match k.trim() {
            "AWS_ACCESS_KEY_ID" => &mut id,
            "AWS_SECRET_ACCESS_KEY" => &mut secret,
            _ => bail!("line {}: unknown key", n + 1),
        };
        if slot.is_some() {
            bail!("line {}: key given twice", n + 1);
        }
        if v.is_empty() {
            bail!("line {}: empty value", n + 1);
        }
        *slot = Some(v.to_string());
    }
    match (id, secret) {
        (Some(id), Some(secret)) => Ok(Credentials::new(id, secret, None, None, "jkbase-mail")),
        _ => bail!("needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"),
    }
}

pub struct SesBackend {
    client: aws_sdk_sesv2::Client,
    /// Of the `Message-ID`s it gives.
    host: String,
}

impl SesBackend {
    pub fn new(credentials: Credentials, region: &str) -> Self {
        let conf = aws_sdk_sesv2::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .credentials_provider(credentials)
            .retry_config(aws_sdk_sesv2::config::retry::RetryConfig::disabled())
            .timeout_config(
                aws_sdk_sesv2::config::timeout::TimeoutConfig::builder()
                    .operation_timeout(OPERATION_TIMEOUT)
                    .connect_timeout(CONNECT_TIMEOUT)
                    .build(),
            )
            .build();
        Self {
            client: aws_sdk_sesv2::Client::from_conf(conf),
            host: provider_host(region),
        }
    }
}

/// How a modelled `SendEmail` error maps. Only the error's *code* leaves here (P0-MAIL-10): SES
/// messages can quote addresses.
fn classify_service(e: &SendEmailError, status: u16) -> SubmitError {
    use SendEmailError as E;
    match e {
        // Throttled, or the account/sending is paused or over a quota: the message is fine, the
        // moment isn't.
        E::TooManyRequestsException(_) => SubmitError::Temporary("TooManyRequests".into()),
        E::LimitExceededException(_) => SubmitError::Temporary("LimitExceeded".into()),
        E::SendingPausedException(_) => SubmitError::Temporary("SendingPaused".into()),
        E::AccountSuspendedException(_) => SubmitError::Temporary("AccountSuspended".into()),
        // SES's words for an identity it hasn't verified have no code of their own. Only ever
        // read here.
        E::MessageRejected(m) if m.message().is_some_and(|m| m.contains("not verified")) => {
            SubmitError::NotVerified("MessageRejected".into())
        }
        // This message will never be taken.
        E::MessageRejected(_) => SubmitError::Permanent("MessageRejected".into()),
        E::MailFromDomainNotVerifiedException(_) => {
            SubmitError::NotVerified("MailFromDomainNotVerified".into())
        }
        // The configuration set or provider tenant we named is missing: ours, not the message's,
        // so a 202'd message waits (to the 24 h horizon, where it fails visibly) like the platform
        // faults below. Nothing here re-creates it: the provisioner skips streams it recorded,
        // and re-creates a tenant only once a pause change finds it gone (`ProviderGone`); a set
        // deleted by hand needs an operator.
        E::NotFoundException(_) => SubmitError::Temporary("NotFound".into()),
        E::BadRequestException(_) => SubmitError::Permanent("BadRequest".into()),
        // An error code this SDK doesn't model: judge by code and status.
        _ => classify_unmodelled(e.code(), status),
    }
}

/// Codes that say *our* request was refused: a stale or rotated send key, a clock out of step,
/// an IAM change. The message is fine, so a 202'd message must wait (to the 24 h horizon, where it
/// fails visibly) rather than be dropped as if the tenant had sent something bad.
const PLATFORM_FAULT_CODES: &[&str] = &[
    "AccessDenied",
    "AccessDeniedException",
    "ExpiredToken",
    "ExpiredTokenException",
    "IncompleteSignature",
    "InvalidClientTokenId",
    "InvalidSignatureException",
    "MissingAuthenticationToken",
    "RequestExpired",
    "SignatureDoesNotMatch",
    "UnrecognizedClientException",
];

fn classify_unmodelled(code: Option<&str>, status: u16) -> SubmitError {
    match code {
        Some(c) if PLATFORM_FAULT_CODES.contains(&c) => SubmitError::Temporary(c.to_owned()),
        _ => classify_status(status),
    }
}

fn classify_status(status: u16) -> SubmitError {
    // 401/403 without a code we know is still an auth refusal of our request, not of the message.
    if status == 401 || status == 403 || status == 429 || status >= 500 {
        SubmitError::Temporary(format!("HTTP{status}"))
    } else {
        SubmitError::Permanent(format!("HTTP{status}"))
    }
}

fn classify(e: &SdkError<SendEmailError>) -> SubmitError {
    match e {
        SdkError::ServiceError(s) => classify_service(s.err(), s.raw().status().as_u16()),
        SdkError::TimeoutError(_) => SubmitError::Temporary("Timeout".into()),
        SdkError::DispatchFailure(_) => SubmitError::Temporary("Dispatch".into()),
        SdkError::ResponseError(_) => SubmitError::Temporary("Response".into()),
        // Our request couldn't be built: not the tenant's fault, so keep it until the horizon
        // (where it fails visibly) rather than drop it on the first try.
        SdkError::ConstructionFailure(_) => SubmitError::Temporary("Construction".into()),
        _ => SubmitError::Temporary("Sdk".into()),
    }
}

#[async_trait]
impl DeliveryBackend for SesBackend {
    async fn submit(&self, msg: &Submission<'_>) -> Result<String, SubmitError> {
        let raw = RawMessage::builder()
            .data(Blob::new(msg.raw.to_vec()))
            .build()
            .map_err(|_| SubmitError::Permanent("BuildRaw".into()))?;
        let dest = Destination::builder()
            .set_to_addresses(Some(msg.recipients.to_vec()))
            .build();
        let out = self
            .client
            .send_email()
            .from_email_address(msg.from)
            .destination(dest)
            .content(EmailContent::builder().raw(raw).build())
            .configuration_set_name(msg.configuration_set)
            .tenant_name(msg.provider_tenant)
            .send()
            .await;
        match out {
            Ok(o) => o
                .message_id()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                // Accepted but unnamed: its events could never be attributed. Treat it as not
                // accepted rather than record a send we can't follow.
                .ok_or_else(|| SubmitError::Temporary("NoMessageId".into())),
            Err(e) => Err(classify(&e)),
        }
    }

    fn message_id(&self, provider_id: &str) -> Option<String> {
        Some(format!("{provider_id}@{}", self.host))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use aws_sdk_sesv2::types::error::{
        MailFromDomainNotVerifiedException, MessageRejected, NotFoundException,
        TooManyRequestsException,
    };

    #[test]
    fn credentials_file_format() {
        let c =
            parse_credentials("# ses\n\nAWS_ACCESS_KEY_ID=AKIA1\nAWS_SECRET_ACCESS_KEY = s3cr=t\n")
                .unwrap();
        assert_eq!(c.access_key_id(), "AKIA1");
        assert_eq!(c.secret_access_key(), "s3cr=t");
        for bad in [
            "AWS_ACCESS_KEY_ID=a\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=b\nAWS_ACCESS_KEY_ID=c\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=b\nAWS_REGION=x\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=\n",
            "AWS_ACCESS_KEY_ID=a\nsecret\n",
        ] {
            let e = parse_credentials(bad).unwrap_err().to_string();
            assert!(!e.contains("secret"), "error echoes the line: {e}");
        }
    }

    #[test]
    fn credentials_file_must_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ses.env");
        std::fs::write(&p, "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=b\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_credentials(&p).is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_credentials(&p).is_ok());
    }

    #[test]
    fn a_file_systemd_hands_over_may_show_its_acl_mask() {
        assert!(is_private(0o100440, 0, 0, true));
        assert!(is_private(0o100400, 990, 990, true));
        // Not elsewhere, not another owner's or group's, and never more than reading by the group.
        assert!(!is_private(0o100440, 0, 0, false));
        assert!(!is_private(0o100440, 990, 0, true));
        assert!(!is_private(0o100440, 0, 990, true));
        assert!(!is_private(0o100460, 0, 0, true));
        assert!(!is_private(0o100444, 0, 0, true));
    }

    #[test]
    fn error_mapping() {
        let throttled =
            SendEmailError::TooManyRequestsException(TooManyRequestsException::builder().build());
        assert!(matches!(
            classify_service(&throttled, 429),
            SubmitError::Temporary(c) if c == "TooManyRequests"
        ));
        let rejected = SendEmailError::MessageRejected(
            MessageRejected::builder()
                .message("rejected: alice@example.com")
                .build(),
        );
        // Only the code, never SES's message (which can quote an address).
        assert!(matches!(
            classify_service(&rejected, 400),
            SubmitError::Permanent(c) if c == "MessageRejected"
        ));
        let unverified = SendEmailError::MessageRejected(
            MessageRejected::builder()
                .message(
                    "Email address is not verified. The following identities failed: a.example",
                )
                .build(),
        );
        assert!(matches!(
            classify_service(&unverified, 400),
            SubmitError::NotVerified(c) if c == "MessageRejected"
        ));
        let mail_from = MailFromDomainNotVerifiedException::builder().build();
        assert!(matches!(
            classify_service(&SendEmailError::MailFromDomainNotVerifiedException(mail_from), 400),
            SubmitError::NotVerified(c) if c == "MailFromDomainNotVerified"
        ));
        // Our configuration set or tenant missing: keep the mail.
        let missing = SendEmailError::NotFoundException(NotFoundException::builder().build());
        assert!(matches!(
            classify_service(&missing, 404),
            SubmitError::Temporary(c) if c == "NotFound"
        ));
        assert!(matches!(classify_status(503), SubmitError::Temporary(_)));
        assert!(matches!(classify_status(429), SubmitError::Temporary(_)));
        // A refusal of *our* request (key, clock, IAM) keeps the mail; a bad message doesn't.
        assert!(matches!(classify_status(403), SubmitError::Temporary(_)));
        assert!(matches!(classify_status(401), SubmitError::Temporary(_)));
        assert!(matches!(classify_status(400), SubmitError::Permanent(_)));
        for c in [
            "RequestExpired",
            "SignatureDoesNotMatch",
            "InvalidClientTokenId",
        ] {
            assert!(matches!(
                classify_unmodelled(Some(c), 400),
                SubmitError::Temporary(_)
            ));
        }
        assert!(matches!(
            classify_unmodelled(Some("SomethingElse"), 400),
            SubmitError::Permanent(_)
        ));
    }

    #[test]
    fn builds_a_client_without_aws() {
        // Constructing the client makes no network call.
        let _ = SesBackend::new(
            Credentials::new("a", "b", None, None, "test"),
            "ca-central-1",
        );
    }
}
