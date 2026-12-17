//! The committed slow set (`[storage.slow]`, via the `_slow.json` sidecar) moves only at a
//! deploy's commit point: a refused deploy — refused by the checks, by an invalid sidecar, or by
//! the deploy callback after the swap — leaves the previous set, and a rollback never touches it.

use super::*;

const RAW: &str = r#"{"buckets":{"pw-assets":["raw/"]}}"#;
const ARCHIVE: &str = r#"{"buckets":{"archive":[""]}}"#;

fn slow(h: &Harness, bucket: &str, key: &str) -> bool {
    h.store
        .project_slow_set("app")
        .unwrap()
        .is_slow(bucket, key)
}

#[tokio::test]
async fn slow_set_moves_only_at_the_commit_point() {
    let h = spawn("slow-set").await;
    assert!(
        !slow(&h, "pw-assets", "raw/a"),
        "nothing slow before any deploy"
    );

    let ok = h.deploy(&[("index.html", "v1"), ("_slow.json", RAW)]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(slow(&h, "pw-assets", "raw/a"));

    // Refused before the swap: the set stays.
    let r = h
        .deploy(&[("index.html", "v2"), ("_slow.json", ARCHIVE), (REFUSE, "")])
        .await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(slow(&h, "pw-assets", "raw/a") && !slow(&h, "archive", "x"));

    // A hand-made sidecar is tenant input: an invalid one refuses the deploy (409), unchanged.
    for bad in [
        r#"{"buckets":{"BAD":[""]}}"#,
        r#"{"buckets":{"b-1":["raw"]}}"#,
        "not json",
    ] {
        let r = h.deploy(&[("index.html", "v2"), ("_slow.json", bad)]).await;
        assert_eq!(r.status().as_u16(), 409, "{bad}");
        assert!(slow(&h, "pw-assets", "raw/a"), "{bad}");
    }
    assert_eq!(h.history(), vec![1], "no refused version recorded");

    // Refused by the callback after the swap: the undo restores the previous set.
    let r = h
        .deploy(&[
            ("index.html", "v3"),
            ("_slow.json", ARCHIVE),
            (CB_REFUSE, ""),
        ])
        .await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(slow(&h, "pw-assets", "raw/a") && !slow(&h, "archive", "x"));

    // A committed deploy replaces it.
    let ok = h
        .deploy(&[("index.html", "v4"), ("_slow.json", ARCHIVE)])
        .await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(slow(&h, "archive", "x") && !slow(&h, "pw-assets", "raw/a"));

    // A rollback to v1 (which shipped RAW) leaves the committed set alone.
    let r = h.rollback(1).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    assert_eq!(h.current_version(), Some(1));
    assert!(slow(&h, "archive", "x") && !slow(&h, "pw-assets", "raw/a"));

    // A deploy without the sidecar commits "nothing slow" (new writes only; see `SlowSet`).
    let ok = h.deploy(&[("index.html", "v6")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(h.store.project_slow_set("app").unwrap().is_empty());
}

#[tokio::test]
async fn a_symlinked_slow_sidecar_is_refused() {
    let h = spawn("slow-set-link").await;
    let r = h
        .deploy_raw(artifact_with_links(
            &[("index.html", "v1")],
            &[("_slow.json", "/etc/passwd")],
        ))
        .await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(h.store.project_slow_set("app").unwrap().is_empty());
}
