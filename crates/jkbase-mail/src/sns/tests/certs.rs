//! What can push a real cert out: bodies naming other `*.pem` files on the pinned host must never
//! cost a real event its verification, and a restart doesn't start cold.

use std::collections::HashMap;

use tokio::sync::Semaphore;

use super::*;

/// Serves `certs` by URL and 404s everything else, as the SNS host does. With `gate`, each
/// fetch waits for a permit first.
#[derive(Default)]
struct MapFetcher {
    certs: HashMap<String, Vec<u8>>,
    calls: Mutex<Vec<String>>,
    gate: Option<Arc<Semaphore>>,
}

impl MapFetcher {
    fn calls_to(&self, url: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|u| *u == url)
            .count()
    }
}

#[async_trait::async_trait]
impl CertFetcher for MapFetcher {
    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        self.calls.lock().unwrap().push(url.to_owned());
        if let Some(g) = &self.gate {
            g.acquire().await.unwrap().forget();
        }
        match self.certs.get(url) {
            Some(pem) => Ok(pem.clone()),
            None => anyhow::bail!("SNS cert fetch: HTTP 404"),
        }
    }
}

/// A real-looking cert under a key that never signed anything of ours: an older SNS cert.
fn other_cert() -> &'static Vec<u8> {
    static C: OnceLock<Vec<u8>> = OnceLock::new();
    C.get_or_init(|| {
        let k = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        let pem = k.to_pkcs8_pem(LineEnding::LF).unwrap();
        let kp =
            rcgen::KeyPair::from_pkcs8_pem_and_sign_algo(&pem, &rcgen::PKCS_RSA_SHA256).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["sns.amazonaws.com".into()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2027, 6, 1);
        params.self_signed(&kp).unwrap().pem().into_bytes()
    })
}

fn pem_url(name: &str) -> String {
    format!("https://sns.ca-central-1.amazonaws.com/SimpleNotificationService-{name}.pem")
}

fn map_verifier(certs: &[(&str, &[u8])]) -> (SnsVerifier, Arc<MapFetcher>) {
    let f = Arc::new(MapFetcher {
        certs: certs
            .iter()
            .map(|(u, p)| ((*u).to_owned(), p.to_vec()))
            .collect(),
        ..Default::default()
    });
    let cfg = SnsConfig {
        region: REGION.into(),
        topic_arn: TOPIC.into(),
    };
    (SnsVerifier::new(cfg, f.clone()).unwrap(), f)
}

fn real_cert() -> &'static [u8] {
    fixture().cert_pem.as_bytes()
}

/// A body for our topic naming `url`, signed with the fixture key.
fn naming(url: &str, id: &str) -> Vec<u8> {
    let mut n = notification(TOPIC);
    n["MessageId"] = json!(id);
    n["SigningCertURL"] = json!(url);
    sign(&mut n)
}

fn real(id: &str) -> Vec<u8> {
    naming(CERT_URL, id)
}

/// Naming many real (older) SNS certs fetches each once, fails its signature, and fills only the
/// unverified cache: the cert that verified our topic is never evicted or refetched.
#[tokio::test]
async fn forged_cert_urls_cannot_evict_the_trusted_cert() {
    let olds: Vec<String> = (0..2 * FETCHED_MAX)
        .map(|i| pem_url(&format!("old{i}")))
        .collect();
    let mut certs: Vec<(&str, &[u8])> = vec![(CERT_URL, real_cert())];
    certs.extend(olds.iter().map(|u| (u.as_str(), other_cert().as_slice())));
    let (v, f) = map_verifier(&certs);
    v.verify(&real("real-1"), NOW).await.unwrap();
    for (i, u) in olds.iter().enumerate() {
        let r = v.verify(&naming(u, &format!("j{i}")), NOW).await;
        assert!(matches!(r, Err(SnsError::BadSignature)), "{u}: {r:?}");
    }
    v.verify(&real("real-2"), NOW).await.unwrap();
    assert_eq!(f.calls_to(CERT_URL), 1);
}

/// Many deliveries naming the same new cert at once make one fetch.
#[tokio::test]
async fn cert_fetch_is_single_flight() {
    let gate = Arc::new(Semaphore::new(0));
    let f = Arc::new(MapFetcher {
        certs: HashMap::from([(CERT_URL.to_owned(), real_cert().to_vec())]),
        gate: Some(gate.clone()),
        ..Default::default()
    });
    let v = Arc::new(
        SnsVerifier::new(
            SnsConfig {
                region: REGION.into(),
                topic_arn: TOPIC.into(),
            },
            f.clone(),
        )
        .unwrap(),
    );
    let mut tasks = Vec::new();
    for i in 0..10 {
        let v = v.clone();
        tasks.push(tokio::spawn(async move {
            v.verify(&real(&format!("r{i}")), NOW).await
        }));
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    gate.add_permits(10);
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert_eq!(f.calls.lock().unwrap().len(), 1);
}

/// The trusted cert is on disk: a restarted edge verifies without fetching anything. Certs that
/// never verified aren't saved, and a damaged file means a cold start, not a failed boot.
#[tokio::test]
async fn trusted_cert_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sns-certs.json");
    let old = pem_url("old");
    let (v, _) = map_verifier(&[
        (CERT_URL, real_cert()),
        (old.as_str(), other_cert().as_slice()),
    ]);
    let v = v.with_cert_file(&path);
    v.verify(&real("r1"), NOW).await.unwrap();
    assert!(v.verify(&naming(&old, "j"), NOW).await.is_err());

    let (v2, f2) = map_verifier(&[]);
    let v2 = v2.with_cert_file(&path);
    v2.verify(&real("r2"), NOW).await.unwrap();
    assert!(f2.calls.lock().unwrap().is_empty());
    let saved: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0]["url"], CERT_URL);

    // Another region's file is ignored; junk is a cold start.
    let other_region = SnsVerifier::new(
        SnsConfig {
            region: "us-east-1".into(),
            topic_arn: "arn:aws:sns:us-east-1:123456789012:t".into(),
        },
        Arc::new(MapFetcher::default()),
    )
    .unwrap()
    .with_cert_file(&path);
    assert!(other_region.certs.trusted_urls().is_empty());
    std::fs::write(&path, b"{not json").unwrap();
    let (v3, f3) = map_verifier(&[(CERT_URL, real_cert())]);
    let v3 = v3.with_cert_file(&path);
    v3.verify(&real("r3"), NOW).await.unwrap();
    assert_eq!(f3.calls.lock().unwrap().len(), 1);
}
