//! Against the real provider (OVH, us-east-va), ignored by default:
//!
//! ```sh
//! cargo test -p jkbase-server slow_remote::tests::live -- --ignored
//! ```
//!
//! Reads `~/.jkbase-dev/slow-tier-s3.env` (`SLOW_S3_ACCESS_KEY`, `SLOW_S3_SECRET_KEY`,
//! `SLOW_USE_ENDPOINT`, `SLOW_USE_REGION`, `SLOW_USE_BUCKET`). One made-up object goes up,
//! is read back, checked, and deleted with every version. Never prints a secret.

use super::*;
use crate::slow_remote::drainer::drain_project;
use crate::slow_remote::mover::release_confirmed;

fn env() -> std::collections::HashMap<String, String> {
    let home = std::env::var("HOME").expect("HOME");
    let path = std::path::Path::new(&home).join(".jkbase-dev/slow-tier-s3.env");
    let text = std::fs::read_to_string(&path).expect("slow-tier-s3.env");
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.trim().split_once('='))
        .map(|(k, v)| {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            (
                k.trim().trim_start_matches("export ").to_string(),
                v.to_string(),
            )
        })
        .collect()
}

#[tokio::test]
#[ignore = "talks to the real provider; needs ~/.jkbase-dev/slow-tier-s3.env"]
async fn live_round_trip_through_the_provider() {
    let e = env();
    let get = |k: &str| e.get(k).cloned().unwrap_or_else(|| panic!("{k} missing"));
    let client = jkbase_s3::S3Client::new(jkbase_s3::S3Config {
        endpoint: get("SLOW_USE_ENDPOINT"),
        region: get("SLOW_USE_REGION"),
        bucket: get("SLOW_USE_BUCKET"),
        access_key: get("SLOW_S3_ACCESS_KEY"),
        secret_key: get("SLOW_S3_SECRET_KEY"),
        allow_http: false,
        forbid_host: Some("storage.jkbase.app".into()),
    })
    .expect("client");
    let lister = jkbase_s3::S3Client::new(jkbase_s3::S3Config {
        endpoint: get("SLOW_USE_ENDPOINT"),
        region: get("SLOW_USE_REGION"),
        bucket: get("SLOW_USE_BUCKET"),
        access_key: get("SLOW_S3_ACCESS_KEY"),
        secret_key: get("SLOW_S3_SECRET_KEY"),
        allow_http: false,
        forbid_host: None,
    })
    .expect("client");
    let target = Target {
        name: "use".into(),
        client,
    };
    let r = rig_with("live", vec![target], Vec::new()).await;
    r.confirm_key();
    let data = bytes(200_000);
    r.put_slow("k", &data).await;
    let rep = r.move_all().await;
    assert_eq!(rep.moved, 1, "{rep:?}");
    assert_eq!(r.read("k").await.unwrap(), data);
    assert_eq!(
        r.read_range("k", 65_530, 20).await.unwrap(),
        &data[65_530..65_550]
    );
    let (_, key, version) = r.live_copies().await.remove(0);
    let head = lister
        .head(&key, Some(&version))
        .await
        .unwrap()
        .expect("copy");
    assert_eq!(head.storage_class, "STANDARD_IA");

    let seq = r.store.index_seq().await.unwrap();
    let rel = release_confirmed(&r.store, &r.targets, &r.stats, Some(seq))
        .await
        .unwrap();
    assert_eq!(rel.freed, 1, "{rel:?}");
    assert_eq!(
        r.read("k").await.unwrap(),
        data,
        "served from the provider alone"
    );

    r.put_slow("k", b"replaced").await;
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!(d.deleted, 1, "{d:?}");
    let left = lister.list_versions(&key, 100).await.unwrap();
    assert!(left.iter().all(|v| v.key != key), "every version deleted");
    println!(
        "live slow tier: moved, read, released and deleted one object at {} (sealed {} bytes)",
        get("SLOW_USE_REGION"),
        head.size
    );
}
