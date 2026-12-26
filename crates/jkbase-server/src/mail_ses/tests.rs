//! `SesProvisioner` against a recorded fake: the exact call sequence, and how each SES outcome
//! maps to the idempotent `MailProvider` contract. No network.

use super::api::{SesApi, SesError, SesResult, SigningKey};
use super::*;
use jkbase_control::mail::dkim::{Selector, generate_dkim_key};
use std::collections::HashMap;
use std::sync::Mutex;

const TOPIC: &str = "arn:aws:sns:ca-central-1:315720995216:jkbase-mail-events";
const PREFIX: &str = "arn:aws:ses:ca-central-1:315720995216:";
const T: &str = "prj-m1-tx";

/// Records every call as `"<Operation> <args>"` and answers from a per-operation script (default
/// `Ok`). Keys are recorded as `key=<selector>:<base64 len>` so a test sees the key was passed
/// without the log holding it.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    script: Mutex<HashMap<&'static str, Vec<SesError>>>,
    tenant_arn: Mutex<Option<String>>,
    keys: Mutex<Vec<String>>,
}

impl Fake {
    fn fail(&self, op: &'static str, e: SesError) {
        self.script.lock().unwrap().entry(op).or_default().push(e);
    }
    fn answer(&self, op: &'static str, call: String) -> SesResult<()> {
        self.calls.lock().unwrap().push(format!("{op} {call}"));
        match self.script.lock().unwrap().get_mut(op) {
            Some(q) if !q.is_empty() => Err(q.remove(0)),
            _ => Ok(()),
        }
    }
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
    fn key(&self, selector: &str, key: &SigningKey) -> String {
        self.keys.lock().unwrap().push(key.0.clone());
        format!("key={selector}:{}", key.0.len())
    }
}

#[async_trait::async_trait]
impl SesApi for Fake {
    async fn create_tenant(&self, t: &str) -> SesResult<()> {
        self.answer("CreateTenant", t.into())
    }
    async fn get_tenant_arn(&self, t: &str) -> SesResult<String> {
        self.answer("GetTenant", t.into())?;
        let arn = self.tenant_arn.lock().unwrap().clone();
        Ok(arn.unwrap_or_else(|| format!("{PREFIX}tenant/{t}/tn-0123")))
    }
    async fn delete_tenant(&self, t: &str) -> SesResult<()> {
        self.answer("DeleteTenant", t.into())
    }
    async fn create_configuration_set(&self, s: &str) -> SesResult<()> {
        self.answer("CreateConfigurationSet", format!("{s} suppress=[]"))
    }
    async fn put_suppression_off(&self, s: &str) -> SesResult<()> {
        self.answer(
            "PutConfigurationSetSuppressionOptions",
            format!("{s} suppress=[]"),
        )
    }
    async fn delete_configuration_set(&self, s: &str) -> SesResult<()> {
        self.answer("DeleteConfigurationSet", s.into())
    }
    async fn create_event_destination(&self, s: &str, d: &str, topic: &str) -> SesResult<()> {
        self.answer(
            "CreateConfigurationSetEventDestination",
            format!("{s} {d} {topic}"),
        )
    }
    async fn update_event_destination(&self, s: &str, d: &str, topic: &str) -> SesResult<()> {
        self.answer(
            "UpdateConfigurationSetEventDestination",
            format!("{s} {d} {topic}"),
        )
    }
    async fn create_association(&self, t: &str, arn: &str) -> SesResult<()> {
        self.answer("CreateTenantResourceAssociation", format!("{t} {arn}"))
    }
    async fn delete_association(&self, t: &str, arn: &str) -> SesResult<()> {
        self.answer("DeleteTenantResourceAssociation", format!("{t} {arn}"))
    }
    async fn create_email_identity(&self, d: &str, sel: &str, k: &SigningKey) -> SesResult<()> {
        let k = self.key(sel, k);
        self.answer("CreateEmailIdentity", format!("{d} {k}"))
    }
    async fn put_dkim_signing(&self, d: &str, sel: &str, k: &SigningKey) -> SesResult<()> {
        let k = self.key(sel, k);
        self.answer(
            "PutEmailIdentityDkimSigningAttributes",
            format!("{d} EXTERNAL {k}"),
        )
    }
    async fn put_mail_from(&self, d: &str, from: &str) -> SesResult<()> {
        self.answer(
            "PutEmailIdentityMailFromAttributes",
            format!("{d} {from} RejectMessage"),
        )
    }
    async fn delete_email_identity(&self, d: &str) -> SesResult<()> {
        self.answer("DeleteEmailIdentity", d.into())
    }
    async fn identity_verified(&self, d: &str) -> SesResult<bool> {
        self.answer("GetEmailIdentity", d.into()).map(|()| true)
    }
    async fn set_tenant_sending(&self, arn: &str, enabled: bool) -> SesResult<()> {
        let s = if enabled { "ENABLED" } else { "DISABLED" };
        self.answer(
            "UpdateReputationEntityCustomerManagedStatus",
            format!("RESOURCE {arn} {s}"),
        )
    }
}

fn setup() -> (Arc<Fake>, SesProvisioner) {
    let fake = Arc::new(Fake::default());
    let scope = SesScope::new(TOPIC, "ca-central-1").unwrap();
    (fake.clone(), SesProvisioner::with_api(fake, scope))
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn ensure_tenant_creates_tenant_set_destination_then_associates() {
    let (fake, p) = setup();
    p.ensure_tenant(T).await.unwrap();
    assert_eq!(
        fake.calls(),
        strs(&[
            "CreateTenant prj-m1-tx",
            "CreateConfigurationSet prj-m1-tx suppress=[]",
            &format!("CreateConfigurationSetEventDestination prj-m1-tx jkbase-events {TOPIC}"),
            &format!(
                "CreateTenantResourceAssociation prj-m1-tx {PREFIX}configuration-set/prj-m1-tx"
            ),
        ])
    );
}

#[tokio::test]
async fn ensure_tenant_after_a_crash_reasserts_what_already_exists() {
    let (fake, p) = setup();
    for op in [
        "CreateTenant",
        "CreateConfigurationSet",
        "CreateConfigurationSetEventDestination",
        "CreateTenantResourceAssociation",
    ] {
        fake.fail(op, SesError::AlreadyExists);
    }
    p.ensure_tenant(T).await.unwrap();
    let calls = fake.calls();
    assert_eq!(
        calls[2],
        "PutConfigurationSetSuppressionOptions prj-m1-tx suppress=[]"
    );
    assert_eq!(
        calls[4],
        format!("UpdateConfigurationSetEventDestination prj-m1-tx jkbase-events {TOPIC}")
    );
    assert_eq!(calls.len(), 6);
}

#[tokio::test]
async fn ensure_tenant_stops_at_a_real_failure() {
    let (fake, p) = setup();
    fake.fail(
        "CreateConfigurationSet",
        SesError::Failed("CreateConfigurationSet: LimitExceededException".into()),
    );
    let err = p.ensure_tenant(T).await.unwrap_err();
    assert!(format!("{err:#}").contains("LimitExceededException"));
    assert_eq!(fake.calls().len(), 2, "nothing after the failed step");
    // A NotFound is not success on an ensure.
    fake.fail("CreateTenantResourceAssociation", SesError::NotFound);
    assert!(p.ensure_tenant(T).await.is_err());
}

#[tokio::test]
async fn delete_tenant_dissociates_the_set_then_deletes_set_then_tenant_and_is_idempotent() {
    let (fake, p) = setup();
    p.delete_tenant(T).await.unwrap();
    let want = strs(&[
        &format!("DeleteTenantResourceAssociation prj-m1-tx {PREFIX}configuration-set/prj-m1-tx"),
        "DeleteConfigurationSet prj-m1-tx",
        "DeleteTenant prj-m1-tx",
    ]);
    assert_eq!(fake.calls(), want);
    // Everything already gone: still Ok, same order.
    for op in [
        "DeleteTenantResourceAssociation",
        "DeleteConfigurationSet",
        "DeleteTenant",
    ] {
        fake.fail(op, SesError::NotFound);
    }
    p.delete_tenant(T).await.unwrap();
    assert_eq!(fake.calls(), want);
    // Any other failure is reported, and the tenant is not deleted under a live set.
    fake.fail("DeleteConfigurationSet", SesError::Failed("x".into()));
    assert!(p.delete_tenant(T).await.is_err());
    assert_eq!(fake.calls().len(), 2);
}

#[tokio::test]
async fn ensure_identity_is_byodkim_with_custom_mail_from() {
    let (fake, p) = setup();
    let key = generate_dkim_key(Selector::Jk2, 1).unwrap();
    p.ensure_identity("example.com", &key).await.unwrap();
    let calls = fake.calls();
    assert!(
        calls[0].starts_with("CreateEmailIdentity example.com key=jk2:"),
        "{calls:?}"
    );
    assert_eq!(
        calls[1],
        "PutEmailIdentityMailFromAttributes example.com bounce.example.com RejectMessage"
    );
    assert_eq!(calls.len(), 2);
    // The key SES got is the PKCS#1 form of ours.
    let sent = fake.keys.lock().unwrap()[0].clone();
    assert_eq!(sent, key::byodkim_private_key(&key).unwrap().0);
    assert_ne!(sent, key.private_pkcs8_b64);
}

#[tokio::test]
async fn ensure_identity_that_exists_is_brought_to_our_key() {
    let (fake, p) = setup();
    let key = generate_dkim_key(Selector::Jk1, 1).unwrap();
    fake.fail("CreateEmailIdentity", SesError::AlreadyExists);
    p.ensure_identity("example.com", &key).await.unwrap();
    let calls = fake.calls();
    assert!(
        calls[1].starts_with("PutEmailIdentityDkimSigningAttributes example.com EXTERNAL key=jk1:")
    );
    assert!(calls[2].starts_with("PutEmailIdentityMailFromAttributes"));
}

#[tokio::test]
async fn rotation_switches_the_signing_key() {
    let (fake, p) = setup();
    let key = generate_dkim_key(Selector::Jk2, 1).unwrap();
    p.set_signing_key("example.com", &key).await.unwrap();
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].starts_with("PutEmailIdentityDkimSigningAttributes example.com EXTERNAL key=jk2:")
    );
    // The identity must exist: NotFound is an error here, and says the identity is gone.
    fake.fail("PutEmailIdentityDkimSigningAttributes", SesError::NotFound);
    let e = p.set_signing_key("example.com", &key).await.unwrap_err();
    assert!(e.is::<ProviderGone>());
    fake.fail(
        "PutEmailIdentityDkimSigningAttributes",
        SesError::Failed("x".into()),
    );
    let e = p.set_signing_key("example.com", &key).await.unwrap_err();
    assert!(!e.is::<ProviderGone>(), "only a NotFound means gone");
}

#[tokio::test]
async fn identity_associations_and_deletion_are_idempotent() {
    let (fake, p) = setup();
    fake.fail("CreateTenantResourceAssociation", SesError::AlreadyExists);
    p.associate(T, "example.com").await.unwrap();
    fake.fail("DeleteTenantResourceAssociation", SesError::NotFound);
    p.dissociate(T, "example.com").await.unwrap();
    fake.fail("DeleteEmailIdentity", SesError::NotFound);
    p.delete_identity("example.com").await.unwrap();
    assert_eq!(
        fake.calls(),
        strs(&[
            &format!("CreateTenantResourceAssociation prj-m1-tx {PREFIX}identity/example.com"),
            &format!("DeleteTenantResourceAssociation prj-m1-tx {PREFIX}identity/example.com"),
            "DeleteEmailIdentity example.com",
        ])
    );
    fake.fail("DeleteEmailIdentity", SesError::Failed("x".into()));
    assert!(p.delete_identity("example.com").await.is_err());
}

#[tokio::test]
async fn pause_and_resume_set_the_tenants_customer_managed_status() {
    let (fake, p) = setup();
    p.set_paused(T, true).await.unwrap();
    p.set_paused(T, false).await.unwrap();
    let arn = format!("{PREFIX}tenant/prj-m1-tx/tn-0123");
    assert_eq!(
        fake.calls(),
        strs(&[
            "GetTenant prj-m1-tx",
            &format!("UpdateReputationEntityCustomerManagedStatus RESOURCE {arn} DISABLED"),
            "GetTenant prj-m1-tx",
            &format!("UpdateReputationEntityCustomerManagedStatus RESOURCE {arn} ENABLED"),
        ])
    );
    // A missing tenant can't be paused: the error says it is gone, so the pass re-creates it.
    fake.fail("GetTenant", SesError::NotFound);
    let e = p.set_paused(T, true).await.unwrap_err();
    assert!(e.is::<ProviderGone>());
    fake.fail(
        "UpdateReputationEntityCustomerManagedStatus",
        SesError::NotFound,
    );
    let e = p.set_paused(T, true).await.unwrap_err();
    assert!(e.is::<ProviderGone>());
}

#[tokio::test]
async fn pause_refuses_a_tenant_arn_that_is_not_ours() {
    let (fake, p) = setup();
    for foreign in [
        "arn:aws:ses:ca-central-1:999999999999:tenant/prj-m1-tx/tn-1",
        "arn:aws:ses:us-east-1:315720995216:tenant/prj-m1-tx/tn-1",
        "arn:aws:ses:ca-central-1:315720995216:tenant/prj-m1-txx/tn-1",
        "arn:aws:ses:ca-central-1:315720995216:configuration-set/prj-m1-tx",
    ] {
        *fake.tenant_arn.lock().unwrap() = Some(foreign.into());
        assert!(p.set_paused(T, true).await.is_err(), "{foreign}");
    }
    assert!(fake.calls().iter().all(|c| c.starts_with("GetTenant")));
}

#[test]
fn topic_arn_fixes_account_and_region() {
    assert!(SesScope::new(TOPIC, "ca-central-1").is_ok());
    assert!(
        SesScope::new(TOPIC, "us-east-1").is_err(),
        "topic outside the SES region"
    );
    for bad in [
        "arn:aws:sqs:ca-central-1:315720995216:jkbase-mail-events",
        "arn:aws:sns:ca-central-1:31572099521:jkbase-mail-events",
        "arn:aws:sns:ca-central-1:315720995216:",
        "arn:aws:sns:ca-central-1:315720995216:a/b",
        "arn:aws:sns:ca-central-1:315720995216:topic:extra",
        "jkbase-mail-events",
    ] {
        assert!(SesScope::new(bad, "ca-central-1").is_err(), "{bad}");
    }
}

/// Asking changes nothing at SES, and "it isn't there" is told apart from "it can't say".
#[tokio::test]
async fn identity_verified_is_one_read() {
    let (fake, p) = setup();
    assert!(p.identity_verified("a.example").await.unwrap());
    assert_eq!(fake.calls(), strs(&["GetEmailIdentity a.example"]));
    let is_gone = |e: anyhow::Error| e.chain().any(|c| c.is::<ProviderGone>());
    fake.fail("GetEmailIdentity", SesError::NotFound);
    assert!(is_gone(p.identity_verified("a.example").await.unwrap_err()));
    let denied = "GetEmailIdentity: AccessDeniedException".to_string();
    fake.fail("GetEmailIdentity", SesError::Failed(denied));
    assert!(!is_gone(
        p.identity_verified("a.example").await.unwrap_err()
    ));
}
