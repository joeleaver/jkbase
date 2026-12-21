//! The committed slow set (`[storage.slow]`, via the `_slow.json` sidecar) moves only at a
//! deploy's commit point: a refused deploy — refused by the checks, by an invalid sidecar, by
//! the deploy callback after the swap, or by the store at the commit point — leaves the previous
//! set, and a rollback or a schema push never touches it.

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
        let body = r.text().await.unwrap();
        assert!(
            body.contains("invalid _slow.json"),
            "refused by the slow-set check: {body}"
        );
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

/// The sidecar's shape is tenant input too: a symlink, a directory or an oversized file under
/// the name refuses the deploy, and the committed set stays as it was.
#[tokio::test]
async fn a_malformed_slow_sidecar_is_refused_and_the_set_stays() {
    let h = spawn("slow-set-shape").await;
    let ok = h.deploy(&[("index.html", "v1"), ("_slow.json", RAW)]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    let link = artifact_with_links(&[("index.html", "v2")], &[("_slow.json", "/etc/passwd")]);
    let oversized = format!("{RAW}{}", " ".repeat(1 << 20));
    for (what, body, says) in [
        ("symlink", link, "symlink"),
        (
            "directory",
            artifact(&[("index.html", "v2"), ("_slow.json/x", ARCHIVE)]),
            "not a regular file",
        ),
        (
            "oversized",
            artifact(&[("index.html", "v2"), ("_slow.json", &oversized)]),
            "over its size bound",
        ),
    ] {
        let r = h.deploy_raw(body).await;
        assert_eq!(r.status().as_u16(), 409, "{what}");
        let text = r.text().await.unwrap();
        assert!(text.contains(says), "{what}: {text}");
        assert!(slow(&h, "pw-assets", "raw/a"), "{what}");
    }
    assert_eq!(h.history(), vec![1]);
}

/// A schema push re-activates a CLONE of the live tree, `_slow.json` and all. After a rollback
/// the live tree is an older deploy's, so committing its set would undo the newer deploy's.
#[tokio::test]
async fn a_schema_push_leaves_the_slow_set() {
    let h = spawn("slow-set-schema").await;
    let db = ("_database.json", r#"{"engine":"rhypedb"}"#);
    for (v, set) in [("v1", RAW), ("v2", ARCHIVE)] {
        let ok = h
            .deploy(&[("index.html", v), db, ("_slow.json", set)])
            .await;
        assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    }
    let r = h.rollback(1).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());

    let r = reqwest::Client::new()
        .post(format!("http://{}/projects/app/db/schema", h.addr))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({ "sdl": "type Note { body: String }" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    assert_eq!(h.current_version(), Some(3), "the schema push went live");
    assert!(
        slow(&h, "archive", "x") && !slow(&h, "pw-assets", "raw/a"),
        "still v2's set, not the cloned v1 sidecar's"
    );
}

/// If the store won't take the new set at the commit point, the deploy is undone like a
/// refusal: `live`, the version and the set all stay on the previous deploy.
#[tokio::test]
async fn a_failed_slow_set_commit_undoes_the_deploy() {
    let h = spawn("slow-set-commit-fail").await;
    let ok = h.deploy(&[("index.html", "v1"), ("_slow.json", RAW)]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    let v1 = h.live_target();
    let served = h.store.get_served_deployment("app").unwrap();
    assert_eq!(served.as_ref().map(|s| s.version), Some(1));

    h.store.fail_slow_set_writes(true);
    let r = h
        .deploy(&[("index.html", "v2"), ("_slow.json", ARCHIVE)])
        .await;
    h.store.fail_slow_set_writes(false);
    assert!(!r.status().is_success(), "{}", r.text().await.unwrap());
    assert!(same(&h.live_target(), &v1), "live is back on v1");
    assert_eq!(h.current_version(), Some(1));
    assert_eq!(
        h.history(),
        vec![1],
        "the undone version left no history row"
    );
    assert!(!h.version_dir(2).exists(), "nor its tree");
    assert_eq!(
        h.store.get_served_deployment("app").unwrap(),
        served,
        "the served deployment withdrawn before the swap is put back"
    );
    assert!(slow(&h, "pw-assets", "raw/a") && !slow(&h, "archive", "x"));
}

/// A stored row that no longer decodes must not wedge the project: a deploy can replace it, and
/// a refused deploy's undo puts it back byte for byte rather than losing it.
#[tokio::test]
async fn an_undecodable_stored_set_neither_blocks_deploys_nor_is_lost() {
    let h = spawn("slow-set-bad-row").await;
    h.store
        .plant_slow_set_row("app", b"not a slow set")
        .unwrap();
    let planted = h.store.project_slow_set_row("app").unwrap();
    assert!(h.store.project_slow_set("app").is_err());

    let r = h
        .deploy(&[
            ("index.html", "v1"),
            ("_slow.json", ARCHIVE),
            (CB_REFUSE, ""),
        ])
        .await;
    assert_eq!(r.status().as_u16(), 409, "{}", r.text().await.unwrap());
    assert_eq!(h.store.project_slow_set_row("app").unwrap(), planted);

    let ok = h
        .deploy(&[("index.html", "v2"), ("_slow.json", ARCHIVE)])
        .await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(slow(&h, "archive", "x"));
}
