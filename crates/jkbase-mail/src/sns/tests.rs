//! End-to-end verifier tests against a self-signed RSA cert we mint here, signed exactly as SNS
//! signs (SHA256withRSA over the canonical string).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rsa::RsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::signature::{SignatureEncoding, Signer};
use serde_json::{Value, json};

use super::*;

mod certs;

const REGION: &str = "ca-central-1";
const TOPIC: &str = "arn:aws:sns:ca-central-1:123456789012:jkbase-mail-events";
const CERT_URL: &str = "https://sns.ca-central-1.amazonaws.com/SimpleNotificationService-9c6465fa7f48f5cacd23014631ec1136.pem";
const NOW: u64 = 1_797_328_800; // 2026-12-15T10:00:00Z
const TS: &str = "2026-12-15T10:00:00.000Z";

struct Fixture {
    key: RsaPrivateKey,
    cert_pem: String,
}

/// One 2048-bit key + cert per test binary (keygen is the slow part).
fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        let pkcs8 = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let kp =
            rcgen::KeyPair::from_pkcs8_pem_and_sign_algo(&pkcs8, &rcgen::PKCS_RSA_SHA256).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["sns.amazonaws.com".into()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2027, 6, 1);
        let cert_pem = params.self_signed(&kp).unwrap().pem();
        Fixture { key, cert_pem }
    })
}

#[derive(Default)]
struct FakeFetcher {
    calls: AtomicUsize,
    urls: Mutex<Vec<String>>,
    body: Option<Vec<u8>>,
}

#[async_trait::async_trait]
impl CertFetcher for FakeFetcher {
    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.urls.lock().unwrap().push(url.to_owned());
        Ok(self
            .body
            .clone()
            .unwrap_or_else(|| fixture().cert_pem.clone().into_bytes()))
    }
}

fn verifier() -> (SnsVerifier, Arc<FakeFetcher>) {
    let f = Arc::new(FakeFetcher::default());
    let cfg = SnsConfig {
        region: REGION.into(),
        topic_arn: TOPIC.into(),
    };
    (SnsVerifier::new(cfg, f.clone()).unwrap(), f)
}

fn notification(topic: &str) -> Value {
    json!({
        "Type": "Notification",
        "MessageId": "22b80b92-fdea-4c2c-8f9d-bdfb0c7bf324",
        "TopicArn": topic,
        "Message": r#"{"eventType":"Complaint","mail":{"messageId":"m"}}"#,
        "Timestamp": TS,
        "SignatureVersion": "2",
        "SigningCertURL": CERT_URL,
        "UnsubscribeURL": "https://sns.ca-central-1.amazonaws.com/?Action=Unsubscribe&SubscriptionArn=x",
    })
}

/// Sign `v` as SNS does and return the body bytes. Signing happens over the canonical string of
/// the fields *as they are now*, so tests can sign first and tamper after.
fn sign(v: &mut Value) -> Vec<u8> {
    let mut unsigned = v.clone();
    unsigned["Signature"] = json!("");
    let env: Envelope = serde_json::from_value(unsigned).unwrap();
    let s = string_to_sign(&env);
    let sk = SigningKey::<Sha256>::new(fixture().key.clone());
    let sig = sk.sign(s.as_bytes()).to_vec();
    v["Signature"] = json!(base64::engine::general_purpose::STANDARD.encode(sig));
    serde_json::to_vec(v).unwrap()
}

fn body(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

#[test]
fn canonical_string_matches_aws_form() {
    let mut v = notification(TOPIC);
    v["Signature"] = json!("x");
    v["Subject"] = json!("Hi");
    let env: Envelope = serde_json::from_value(v).unwrap();
    assert_eq!(
        string_to_sign(&env),
        format!(
            "Message\n{}\nMessageId\n22b80b92-fdea-4c2c-8f9d-bdfb0c7bf324\nSubject\nHi\nTimestamp\n{TS}\nTopicArn\n{TOPIC}\nType\nNotification\n",
            r#"{"eventType":"Complaint","mail":{"messageId":"m"}}"#
        )
    );
}

#[tokio::test]
async fn valid_notification() {
    let (v, f) = verifier();
    let mut n = notification(TOPIC);
    let b = sign(&mut n);
    let got = v.verify(&b, NOW).await.unwrap();
    assert_eq!(
        got,
        Verified {
            message_id: "22b80b92-fdea-4c2c-8f9d-bdfb0c7bf324".into(),
            message: n["Message"].as_str().unwrap().into()
        }
    );
    assert_eq!(*f.urls.lock().unwrap(), [CERT_URL]);
    // With a Subject, it's signed too.
    let mut n = notification(TOPIC);
    n["Subject"] = json!("Amazon SES Email Event Notification");
    let b = sign(&mut n);
    assert!(v.verify(&b, NOW).await.is_ok());
}

/// The key test: a body AWS really signed, from a topic that isn't ours, is refused — and before
/// any cert is fetched.
#[tokio::test]
async fn foreign_topic_with_valid_signature_is_refused() {
    let (v, f) = verifier();
    for t in [
        "arn:aws:sns:ca-central-1:999999999999:jkbase-mail-events",
        "arn:aws:sns:ca-central-1:123456789012:jkbase-mail-events-x",
        "arn:aws:sns:ca-central-1:123456789012:JKBASE-MAIL-EVENTS",
        "arn:aws:sns:ca-central-1:123456789012:jkbase-mail-events ",
    ] {
        let mut n = notification(t);
        let b = sign(&mut n);
        assert!(
            matches!(v.verify(&b, NOW).await, Err(SnsError::WrongTopic)),
            "{t}"
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn signature_version_1_refused() {
    let (v, _) = verifier();
    let mut n = notification(TOPIC);
    n["SignatureVersion"] = json!("1");
    let b = sign(&mut n);
    assert!(matches!(
        v.verify(&b, NOW).await,
        Err(SnsError::BadSignatureVersion)
    ));
}

#[tokio::test]
async fn tampering_breaks_the_signature() {
    let (v, _) = verifier();
    for (field, val) in [
        (
            "Message",
            json!(r#"{"eventType":"Complaint","mail":{"messageId":"victim"}}"#),
        ),
        ("MessageId", json!("22b80b92-fdea-4c2c-8f9d-bdfb0c7bf325")),
        ("Timestamp", json!("2026-12-15T10:00:01.000Z")),
        ("Subject", json!("added")),
        ("Signature", json!("AAAA")),
        ("Signature", json!("not base64!")),
    ] {
        let mut n = notification(TOPIC);
        sign(&mut n);
        n[field] = val;
        assert!(
            matches!(v.verify(&body(&n), NOW).await, Err(SnsError::BadSignature)),
            "{field}"
        );
    }
    // A signature by a different key.
    let mut n = notification(TOPIC);
    sign(&mut n);
    let other = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let env: Envelope = serde_json::from_value(n.clone()).unwrap();
    let sig = SigningKey::<Sha256>::new(other).sign(string_to_sign(&env).as_bytes());
    n["Signature"] = json!(base64::engine::general_purpose::STANDARD.encode(sig.to_vec()));
    assert!(matches!(
        v.verify(&body(&n), NOW).await,
        Err(SnsError::BadSignature)
    ));
}

#[tokio::test]
async fn hostile_cert_urls_are_never_fetched() {
    let (v, f) = verifier();
    for u in [
        "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-x.pem",
        "http://sns.ca-central-1.amazonaws.com/SimpleNotificationService-x.pem",
        "https://attacker@sns.ca-central-1.amazonaws.com/x.pem",
        "https://sns.ca-central-1.amazonaws.com.evil.com/x.pem",
        "https://sns.ca-central-1.amazonaws.com/evil/x.pem",
        "https://sns.ca-central-1.amazonaws.com/x.pem?x=y",
        "https://sns.ca-central-1.amazonaws.com:8443/x.pem",
        "https://sns.ca-central-1.amazonaws.com/%2Fevil.pem",
    ] {
        let mut n = notification(TOPIC);
        n["SigningCertURL"] = json!(u);
        let b = sign(&mut n);
        assert!(
            matches!(v.verify(&b, NOW).await, Err(SnsError::BadCertUrl)),
            "{u}"
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stale_and_future_timestamps() {
    let (v, _) = verifier();
    for (ts, ok) in [
        // The dead-letter queue's 14 days plus the events queue's 14, to the second.
        ("2026-11-17T10:00:00.000Z", true),
        // Past the old 4-day events queue's window (18 days), still inside: redriven late.
        ("2026-11-20T10:00:00.000Z", true),
        ("2026-12-15T11:00:00.000Z", true),
        ("2026-11-17T09:59:59.000Z", false),
        ("2026-12-15T11:00:01.000Z", false),
        ("2025-12-15T10:00:00.000Z", false),
    ] {
        let mut n = notification(TOPIC);
        n["Timestamp"] = json!(ts);
        let b = sign(&mut n);
        let r = v.verify(&b, NOW).await;
        if ok {
            assert!(r.is_ok(), "{ts}: {r:?}");
        } else {
            assert!(matches!(r, Err(SnsError::Stale)), "{ts}: {r:?}");
        }
    }
    let mut n = notification(TOPIC);
    n["Timestamp"] = json!("Tue, 15 Dec 2026 10:00:00 GMT");
    let b = sign(&mut n);
    assert!(matches!(
        v.verify(&b, NOW).await,
        Err(SnsError::Malformed(_))
    ));
}

/// SQS confirms its own subscription: a confirmation in the queue is refused before any fetch.
#[tokio::test]
async fn only_notifications_are_accepted() {
    let (v, f) = verifier();
    for ty in ["SubscriptionConfirmation", "UnsubscribeConfirmation"] {
        let mut c = notification(TOPIC);
        c["Type"] = json!(ty);
        c["SubscribeURL"] =
            json!("https://sns.ca-central-1.amazonaws.com/?Action=ConfirmSubscription");
        c["Token"] = json!("2336412f37");
        c["Signature"] = json!("AAAA");
        assert!(
            matches!(v.verify(&body(&c), NOW).await, Err(SnsError::Malformed(_))),
            "{ty}"
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cert_is_cached_by_url() {
    let (v, f) = verifier();
    let mut a = notification(TOPIC);
    let mut b = notification(TOPIC);
    b["MessageId"] = json!("another-id");
    v.verify(&sign(&mut a), NOW).await.unwrap();
    v.verify(&sign(&mut b), NOW).await.unwrap();
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    // A different (still pinned) URL is a separate entry.
    let mut c = notification(TOPIC);
    c["SigningCertURL"] =
        json!("https://sns.ca-central-1.amazonaws.com/SimpleNotificationService-other.pem");
    v.verify(&sign(&mut c), NOW).await.unwrap();
    assert_eq!(f.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cert_validity_window_checked_even_when_cached() {
    let (v, _) = verifier();
    let mut n = notification(TOPIC);
    let b = sign(&mut n);
    v.verify(&b, NOW).await.unwrap();
    // 2027-07-01: after notAfter (timestamp moved too, so only the cert can be the reason).
    let later = 1_814_400_000;
    let mut n = notification(TOPIC);
    n["Timestamp"] = json!("2027-07-01T00:00:00.000Z");
    let b = sign(&mut n);
    assert!(matches!(
        v.verify(&b, later).await,
        Err(SnsError::BadCert(_))
    ));
}

#[tokio::test]
async fn non_rsa_or_junk_cert_refused() {
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let ec = rcgen::CertificateParams::new(vec!["x".into()])
        .unwrap()
        .self_signed(&kp)
        .unwrap()
        .pem();
    for pem in [
        ec.into_bytes(),
        b"hello".to_vec(),
        fixture()
            .cert_pem
            .replace("CERTIFICATE", "PRIVATE KEY")
            .into_bytes(),
    ] {
        let f = Arc::new(FakeFetcher {
            body: Some(pem),
            ..Default::default()
        });
        let v = SnsVerifier::new(
            SnsConfig {
                region: REGION.into(),
                topic_arn: TOPIC.into(),
            },
            f,
        )
        .unwrap();
        let mut n = notification(TOPIC);
        assert!(matches!(
            v.verify(&sign(&mut n), NOW).await,
            Err(SnsError::BadCert(_))
        ));
    }
}

#[tokio::test]
async fn malformed_bodies() {
    let (v, f) = verifier();
    let mut big = notification(TOPIC);
    big["Message"] = json!("x".repeat(MAX_BODY_BYTES));
    let mut wrong_type = notification(TOPIC);
    wrong_type["Type"] = json!("Notification2");
    let mut dup = String::from_utf8(sign(&mut notification(TOPIC))).unwrap();
    dup.insert_str(1, &format!(r#""TopicArn":"{TOPIC}","#));
    for b in [
        body(&big),
        body(&wrong_type),
        b"not json".to_vec(),
        b"[]".to_vec(),
        br#"{"Type":"Notification"}"#.to_vec(),
        dup.into_bytes(),
    ] {
        assert!(matches!(
            v.verify(&b, NOW).await,
            Err(SnsError::Malformed(_))
        ));
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn config_shapes() {
    let f: Arc<dyn CertFetcher> = Arc::new(FakeFetcher::default());
    let mk = |r: &str, t: &str| {
        SnsVerifier::new(
            SnsConfig {
                region: r.into(),
                topic_arn: t.into(),
            },
            f.clone(),
        )
    };
    assert!(mk(REGION, TOPIC).is_ok());
    assert!(mk("us-east-1", TOPIC).is_err());
    assert!(mk("ca-central-1.evil.com", TOPIC).is_err());
    assert!(mk(REGION, "arn:aws:sns:ca-central-1:123456789012:").is_err());
}
