//! Who may read a project's stored files (`[storage.public]` and its siblings, via the
//! `_access.json` sidecar): a deploy widens it only at its commit point, a refused deploy leaves
//! it, a rollback only narrows it, and a write that fails on the way leaves it narrow.

use super::*;
use jkbase_common::config::AccessClass;

/// An `_access.json` with these prefixes of `assets` public.
fn public(prefixes: &[&str]) -> String {
    let entries: Vec<_> = prefixes
        .iter()
        .map(|p| serde_json::json!({ "bucket": "assets", "prefix": p, "class": "public" }))
        .collect();
    serde_json::json!({ "entries": entries }).to_string()
}

/// Which of `a/`, `b/` and `c/` are public now.
fn open(h: &Harness) -> String {
    public_in(&h.store.project_access_map("app").unwrap())
}

/// Which were after the version moved but before the last activation's commit point.
fn open_uncommitted(h: &Harness) -> String {
    public_in(&h.access_uncommitted.lock().unwrap())
}

fn public_in(map: &AccessMap) -> String {
    ["a", "b", "c"]
        .into_iter()
        .filter(|p| map.class("assets", &format!("{p}/key")) == AccessClass::Public)
        .collect()
}

async fn ok(r: reqwest::Response) {
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
}

#[tokio::test]
async fn deploys_widen_at_the_commit_point_and_rollbacks_never_do() {
    let h = spawn("access-map").await;
    let v1 = public(&["a/", "b/"]);
    ok(h.deploy(&[("index.html", "v1"), ("_access.json", &v1)])
        .await)
    .await;
    assert_eq!(open_uncommitted(&h), "");
    assert_eq!(open(&h), "ab");

    // Refused before the swap, or by the callback after it: as it was, wider and narrower alike.
    for (marker, map) in [
        (REFUSE, public(&["c/"])),
        (CB_REFUSE, public(&["c/"])),
        (CB_REFUSE, public(&["a/", "b/", "c/"])),
    ] {
        let r = h
            .deploy(&[("index.html", "no"), ("_access.json", &map), (marker, "")])
            .await;
        assert_eq!(r.status().as_u16(), 409, "{marker}");
        assert_eq!(open(&h), "ab", "{marker} {map}");
    }

    // Past the commit point it stands, though the VM failed to boot.
    let v = public(&["b/", "c/"]);
    let r = h
        .deploy(&[("index.html", "v2"), ("_access.json", &v), (CB_FAIL, "")])
        .await;
    assert_eq!(r.status().as_u16(), 500);
    assert_eq!(open_uncommitted(&h), "b", "narrowed at once, not widened");
    assert_eq!(open(&h), "bc");
    let second = h.current_version().unwrap();

    // Back and forth: what one version took away, no rollback gives back.
    ok(h.rollback(1).await).await;
    assert_eq!(open(&h), "b");
    assert_eq!(h.rollback(second).await.status().as_u16(), 500); // boots no better
    assert_eq!(h.current_version(), Some(second));
    assert_eq!(open(&h), "b");
    ok(h.rollback(1).await).await;
    assert_eq!(open(&h), "b");

    // A deploy without the sidecar makes everything private, and a rollback leaves it so.
    ok(h.deploy(&[("index.html", "v3")]).await).await;
    assert_eq!(open(&h), "");
    ok(h.rollback(1).await).await;
    assert_eq!(open(&h), "");
    ok(h.deploy(&[("index.html", "v4"), ("_access.json", &v1)])
        .await)
    .await;
    assert_eq!(open(&h), "ab");
}

/// After a commit that can't be written, only what both versions open is open. A schema push from
/// there moves the version on, and must not bring back what the unwritten commit had taken away.
#[tokio::test]
async fn a_failed_commit_leaves_the_narrower_map_even_after_a_schema_push() {
    let h = spawn("access-map-commit-fail").await;
    let db = ("_database.json", r#"{"engine":"rhypedb"}"#);
    let (v1, v2) = (public(&["a/", "b/"]), public(&["b/", "c/"]));
    ok(h.deploy(&[("index.html", "v1"), db, ("_access.json", &v1)])
        .await)
    .await;

    h.store.fail_activation_commits(true);
    ok(h.deploy(&[("index.html", "v2"), db, ("_access.json", &v2)])
        .await)
    .await;
    h.store.fail_activation_commits(false);
    assert_eq!(h.current_version(), Some(2));
    assert_eq!(open(&h), "b");

    let r = reqwest::Client::new()
        .post(format!("http://{}/projects/app/db/schema", h.addr))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({ "sdl": "type Note { body: String }" }))
        .send()
        .await
        .unwrap();
    ok(r).await;
    assert_eq!(h.current_version(), Some(3), "the schema push went live");
    assert_eq!(open(&h), "b");

    // The next deploy says it again.
    ok(h.deploy(&[("index.html", "v4"), db, ("_access.json", &v2)])
        .await)
    .await;
    assert_eq!(open(&h), "bc");
}

/// `live` is on the new tree and `current_version` could not follow, as after a crash between the
/// two: the old, wider map must not stand over it, nor come back with a restart or a refusal.
#[tokio::test]
async fn a_failed_version_write_after_the_swap_leaves_the_narrower_map() {
    let h = spawn("access-map-version-fail").await;
    let (v1, v2) = (public(&["a/", "b/"]), public(&["b/", "c/"]));
    ok(h.deploy(&[("index.html", "v1"), ("_access.json", &v1)])
        .await)
    .await;

    h.store.fail_version_writes(true);
    let r = h
        .deploy(&[("index.html", "v2"), ("_access.json", &v2)])
        .await;
    h.store.fail_version_writes(false);
    assert_eq!(r.status().as_u16(), 500);
    assert_eq!(h.current_version(), Some(1));
    assert!(same(&h.live_target(), &h.version_dir(2)), "live moved");
    assert_eq!(open(&h), "b");

    h.store.prune_stale_served_deployments().unwrap();
    assert_eq!(open(&h), "b", "after a restart");
    let r = h
        .deploy(&[("index.html", "no"), ("_access.json", &v1), (CB_REFUSE, "")])
        .await;
    assert_eq!(r.status().as_u16(), 409);
    assert_eq!(open(&h), "b", "after a refusal");
    ok(h.deploy(&[("index.html", "v4"), ("_access.json", &v2)])
        .await)
    .await;
    assert_eq!(open(&h), "bc");
}

/// A refused deploy made slow what the old map has public, and the slow set can't be put back: the
/// old map must not come back over it.
#[tokio::test]
async fn an_undo_never_leaves_a_prefix_slow_and_public() {
    let h = spawn("access-map-undo-slow").await;
    let v1 = public(&["a/", "b/"]);
    ok(h.deploy(&[("index.html", "v1"), ("_access.json", &v1)])
        .await)
    .await;
    let r = h
        .deploy(&[
            ("index.html", "v2"),
            ("_access.json", &public(&["b/"])),
            ("_slow.json", r#"{"buckets":{"assets":["a/"]}}"#),
            (CB_REFUSE_SLOW_FAULT, ""),
        ])
        .await;
    h.store.fail_slow_set_writes(false);
    assert_eq!(r.status().as_u16(), 409);
    assert_eq!(h.current_version(), Some(1));
    let slow = h.store.project_slow_set("app").unwrap();
    assert!(slow.is_slow("assets", "a/key"));
    assert_eq!(open(&h), "b");
}

/// A raw artifact writes its own sidecar: whatever is wrong with it refuses the deploy.
#[tokio::test]
async fn a_bad_access_sidecar_is_refused_and_the_map_stays() {
    let h = spawn("access-map-shape").await;
    let v1 = public(&["a/"]);
    ok(h.deploy(&[("index.html", "v1"), ("_access.json", &v1)])
        .await)
    .await;

    let with = |body: &str| artifact(&[("index.html", "v2"), ("_access.json", body)]);
    let oversized = format!("{v1}{}", " ".repeat(2 << 20));
    let slow = r#"{"buckets":{"assets":["c/raw/"]}}"#;
    for (what, body, says) in [
        ("not json", with("no"), "invalid _access.json"),
        ("no '/'", with(&public(&["c"])), "must end in '/'"),
        ("twice", with(&public(&["c/", "c/"])), "one class"),
        ("oversized", with(&oversized), "over its size bound"),
        (
            "symlink",
            artifact_with_links(&[("index.html", "v2")], &[("_access.json", "/etc/passwd")]),
            "symlink",
        ),
        (
            "directory",
            artifact(&[("index.html", "v2"), ("_access.json/x", &v1)]),
            "not a regular file",
        ),
        (
            "slow",
            artifact(&[
                ("index.html", "v2"),
                ("_access.json", &public(&["c/"])),
                ("_slow.json", slow),
            ]),
            "overlaps slow",
        ),
    ] {
        let r = h.deploy_raw(body).await;
        assert_eq!(r.status().as_u16(), 409, "{what}");
        let text = r.text().await.unwrap();
        assert!(text.contains(says), "{what}: {text}");
        assert_eq!(open(&h), "a", "{what}");
    }
    assert_eq!(h.history(), vec![1]);
}

/// A stored row that doesn't decode serves nothing, and a deploy can still replace it.
#[tokio::test]
async fn an_undecodable_stored_map_is_an_error_until_the_next_deploy() {
    let h = spawn("access-map-bad-row").await;
    h.store.plant_access_map_row("app", b"no map").unwrap();
    assert!(h.store.project_access_map("app").is_err());
    let v1 = public(&["a/"]);
    ok(h.deploy(&[("index.html", "v1"), ("_access.json", &v1)])
        .await)
    .await;
    assert_eq!(open(&h), "a");
}
