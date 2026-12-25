//! Refused deploys and rollbacks: precheck, sidecar symlinks, callback refusals, pruning.

use super::*;

#[tokio::test]
async fn refused_deploy_leaves_the_previous_version_live() {
    let h = spawn("deploy").await;

    let ok = h.deploy(&[("index.html", "v1")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(same(&h.live_target(), &h.version_dir(1)));
    assert_eq!(*h.deployed.lock().unwrap(), vec![1]);

    let refused = h.deploy(&[("index.html", "v2"), (REFUSE, "")]).await;
    assert_eq!(
        refused.status().as_u16(),
        409,
        "a refusal is a conflict, not a 500"
    );
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("tier flip refused"),
        "the reason reaches the tenant: {body}"
    );

    // The precheck judged the NEW tree, not `live`.
    let seen = h.prechecked.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1],
        h.version_dir(2),
        "precheck must see deployments/v2, not live"
    );

    // Nothing moved: `live`, the version, history — and no VM teardown/boot was attempted.
    assert!(
        same(&h.live_target(), &h.version_dir(1)),
        "live must stay on v1"
    );
    assert_eq!(h.current_version(), Some(1));
    assert_eq!(h.history(), vec![1]);
    assert_eq!(
        *h.deployed.lock().unwrap(),
        vec![1],
        "deploy callback must not run"
    );
    assert!(
        !h.version_dir(2).exists(),
        "the refused tree leaves no orphan bytes"
    );

    // The next accepted deploy never reuses the refused version number.
    let ok = h.deploy(&[("index.html", "v2 fixed")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(same(&h.live_target(), &h.version_dir(3)));
    assert_eq!(h.current_version(), Some(3));
    assert_eq!(h.history(), vec![1, 3]);
}

#[tokio::test]
async fn refused_rollback_leaves_the_current_version_live() {
    let h = spawn("rollback").await;

    for body in ["v1", "v2"] {
        let r = h.deploy(&[("index.html", body)]).await;
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    assert_eq!(h.current_version(), Some(2));

    // v1 is now refusable (e.g. it sits at the other managed-DB tier).
    std::fs::write(h.version_dir(1).join(REFUSE), "").unwrap();

    let refused = h.rollback(1).await;
    assert_eq!(refused.status().as_u16(), 409);
    assert_eq!(
        h.prechecked.lock().unwrap().last().unwrap(),
        &h.version_dir(1),
        "rollback prechecks its target tree"
    );
    assert!(
        same(&h.live_target(), &h.version_dir(2)),
        "live must stay on v2"
    );
    assert_eq!(h.current_version(), Some(2));
    assert_eq!(
        *h.deployed.lock().unwrap(),
        vec![1, 2],
        "deploy callback must not run"
    );
    assert!(
        h.version_dir(1).exists(),
        "a refused rollback keeps its retained target"
    );

    // An unrefused rollback still works.
    std::fs::remove_file(h.version_dir(1).join(REFUSE)).unwrap();
    let ok = h.rollback(1).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert!(same(&h.live_target(), &h.version_dir(1)));
    assert_eq!(h.current_version(), Some(1));
}

/// A raw deploy tarball may carry symlinks with ANY target. In a platform sidecar
/// (`_`-prefixed) one would aim the host's root-privileged reads/rewrites (secrets injection,
/// credential binding, drive attach, DB-image staging) at another tenant's or the host's files,
/// so activation refuses it before anything reads the tree. Links inside a `_servers/<name>/`
/// rootfs or in static-site content ship to the guest link-for-link and stay allowed.
#[tokio::test]
async fn deploy_refuses_symlinks_in_platform_sidecars() {
    let h = spawn("symlinks").await;
    let ok = h.deploy(&[("index.html", "v1")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    let victim = "/var/lib/jkbase/hosting/victim/live";
    for (name, target) in [
        (
            "_servers/api.json",
            "/var/lib/jkbase/hosting/victim/live/_servers/api.json",
        ),
        ("_functions/f.json", "/etc/passwd"),
        ("_database", "/var/lib/jkbase/hosting/victim/live/_database"),
        ("_database.json", "/tmp/tenant-writable.json"),
        (
            "_layers/sha256-x.erofs",
            "/var/lib/jkbase/data-disks/victim.img",
        ),
        (
            "_servers/api.tar.gz",
            "/var/lib/jkbase/db-backups/victim/b.tar.gz",
        ),
        ("_sites.json", victim),
    ] {
        let body = artifact_with_links(&[("index.html", "v2")], &[(name, target)]);
        let r = h.deploy_raw(body).await;
        assert_eq!(
            r.status().as_u16(),
            409,
            "symlink at {name} must be refused"
        );
        let text = r.text().await.unwrap();
        assert!(text.contains("symlink"), "{name}: {text}");
        assert!(
            same(&h.live_target(), &h.version_dir(1)),
            "{name}: live must stay on v1"
        );
        assert_eq!(h.current_version(), Some(1));
        assert_eq!(h.version_dirs(), vec!["v1"], "{name}: refused tree removed");
    }
    assert_eq!(
        h.prechecked.lock().unwrap().len(),
        1,
        "refused before the precheck"
    );

    // Guest-only links: a server rootfs and static-site content.
    let body = artifact_with_links(
        &[("index.html", "v2"), ("_servers/web/etc/hostname", "web")],
        &[
            ("_servers/web/bin/sh", "/bin/busybox"),
            ("assets/latest.js", "app.js"),
        ],
    );
    let r = h.deploy_raw(body).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let v = h.current_version().unwrap();
    assert!(same(&h.live_target(), &h.version_dir(v)));
    assert_eq!(h.history(), vec![1, v]);
}

/// Retained versions may predate the activation check, so a rollback re-validates its target.
#[tokio::test]
async fn rollback_refuses_a_target_with_sidecar_symlinks() {
    let h = spawn("rollback-symlink").await;
    for body in ["v1", "v2"] {
        let r = h.deploy(&[("index.html", body)]).await;
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    std::os::unix::fs::symlink("/etc/passwd", h.version_dir(1).join("_database.json")).unwrap();

    let r = h.rollback(1).await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(same(&h.live_target(), &h.version_dir(2)));
    assert_eq!(h.current_version(), Some(2));
    assert_eq!(*h.deployed.lock().unwrap(), vec![1, 2]);
}

/// After a rollback, the next deploy must not reuse a retained version number: `current + 1`
/// would land on a version still in history, overwriting it (or, when refused, deleting its dir
/// while its history row stayed — a later rollback to it then 404s).
#[tokio::test]
async fn deploy_after_rollback_never_reuses_a_retained_version() {
    let h = spawn("version-reuse").await;
    for body in ["v1", "v2", "v3"] {
        let r = h.deploy(&[("index.html", body)]).await;
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    let r = h.rollback(1).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let v2_index = h.version_dir(2).join("index.html");
    assert_eq!(std::fs::read_to_string(&v2_index).unwrap(), "v2");

    // A refused deploy leaves every retained version intact.
    let refused = h.deploy(&[("index.html", "bad"), (REFUSE, "")]).await;
    assert_eq!(refused.status().as_u16(), 409);
    assert_eq!(h.history(), vec![1, 2, 3]);
    assert_eq!(std::fs::read_to_string(&v2_index).unwrap(), "v2");
    assert!(same(&h.live_target(), &h.version_dir(1)));

    // An accepted deploy takes v5 (the refused one consumed v4), and v2 is still rollback-able.
    let ok = h.deploy(&[("index.html", "v5")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert_eq!(h.current_version(), Some(5));
    assert_eq!(h.history(), vec![1, 2, 3, 5]);
    assert_eq!(std::fs::read_to_string(&v2_index).unwrap(), "v2");
    let r = h.rollback(2).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
}

fn schedules(h: &Harness) -> Vec<String> {
    let mut v: Vec<String> = h
        .store
        .list_schedules_for_project("app")
        .unwrap()
        .into_iter()
        .map(|s| s.function)
        .collect();
    v.sort();
    v
}

/// The deploy callback runs AFTER the `live` swap; when it refuses before touching the runtime
/// (the owner-host gate flipped since the precheck, a wake outlasted its wait) the old VM still
/// serves the old tree, so the activation is undone: `live`, version, history, the new dir and
/// the schedule registry all go back. A failure past teardown (boot) is NOT undone.
#[tokio::test]
async fn callback_refusal_undoes_the_activation_but_a_boot_failure_does_not() {
    let h = spawn("cb-refuse").await;
    let sched = |f: &str| format!(r#"[{{"function":"{f}","cron":"*/5 * * * *"}}]"#);

    let ok = h
        .deploy(&[("index.html", "v1"), ("_schedules.json", &sched("a"))])
        .await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    assert_eq!(schedules(&h), vec!["a"]);

    let refused = h
        .deploy(&[
            ("index.html", "v2"),
            ("_schedules.json", &sched("b")),
            (CB_REFUSE, ""),
        ])
        .await;
    assert_eq!(refused.status().as_u16(), 409);
    assert!(same(&h.live_target(), &h.version_dir(1)), "live back on v1");
    assert_eq!(h.current_version(), Some(1));
    assert_eq!(h.history(), vec![1]);
    assert!(!h.version_dir(2).exists());
    assert_eq!(schedules(&h), vec!["a"], "schedule registry restored");

    // A boot failure past teardown keeps the new version (v3: the undone v2 is never reused)
    // live, and retryable.
    let failed = h.deploy(&[("index.html", "v3"), (CB_FAIL, "")]).await;
    assert_eq!(failed.status().as_u16(), 500);
    assert!(same(&h.live_target(), &h.version_dir(3)));
    assert_eq!(h.current_version(), Some(3));
    assert_eq!(h.history(), vec![1, 3]);

    // Rollback: a callback refusal puts `live` back on the version it was rolling back from.
    std::fs::write(h.version_dir(1).join(CB_REFUSE), "").unwrap();
    let r = h.rollback(1).await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(same(&h.live_target(), &h.version_dir(3)));
    assert_eq!(h.current_version(), Some(3));
}

/// No free slot on the host: undone as any refusal is, and the client is told to come back.
#[tokio::test]
async fn a_full_host_is_a_503_that_changes_nothing() {
    let h = spawn("cb-full").await;
    let told = async |r: reqwest::Response| {
        assert_eq!(r.status().as_u16(), 503);
        assert_eq!(r.headers()["retry-after"], "60");
        assert!(r.text().await.unwrap().contains("try again"));
    };
    told(h.deploy(&[("index.html", "v1"), (CB_FULL, "")]).await).await;
    assert!(std::fs::symlink_metadata(h.deploy_dir.join("app").join("live")).is_err());
    assert_eq!(h.current_version(), None);

    let ok = h.deploy(&[("index.html", "v1")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());
    let v = h.current_version().unwrap();
    told(h.deploy(&[("index.html", "v2"), (CB_FULL, "")]).await).await;
    assert!(same(&h.live_target(), &h.version_dir(v)));
    assert_eq!(h.current_version(), Some(v));
    assert_eq!(h.history(), vec![v]);

    let ok = h.deploy(&[("index.html", "v3")]).await;
    assert_eq!(ok.status().as_u16(), 200);
    let now = h.current_version();
    std::fs::write(h.version_dir(v).join(CB_FULL), "").unwrap();
    told(h.rollback(v).await).await;
    assert_eq!(h.current_version(), now);
}

/// A refused FIRST deploy has no previous version: `live` is removed, not left on the refused
/// tree, and the project stays undeployed.
#[tokio::test]
async fn callback_refusal_of_a_first_deploy_leaves_nothing_live() {
    let h = spawn("cb-refuse-first").await;
    let r = h.deploy(&[("index.html", "v1"), (CB_REFUSE, "")]).await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(std::fs::symlink_metadata(h.deploy_dir.join("app").join("live")).is_err());
    assert_eq!(h.current_version(), None);
    assert!(h.history().is_empty());
    assert!(!h.version_dir(1).exists());
}

/// A gzipped tarball (bytes) of `files` + symlink `links` — the inner rootfs archive.
fn inner_tarball(files: &[(&str, &str)], links: &[(&str, &str)]) -> Vec<u8> {
    artifact_with_links(files, links)
}

/// Like [`artifact_with_links`], plus raw binary file entries.
fn artifact_with_blobs(files: &[(&str, &str)], blobs: &[(&str, &[u8])]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (name, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, body.as_bytes()).unwrap();
    }
    for (name, body) in blobs {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, *body).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// Rootfs extraction adds tenant-shaped entries AFTER the first validation: a server name of
/// `..`/`.`/empty would aim it at the deployment root or `_servers/` itself and plant symlinked
/// sidecars there. Such names are refused, the tree is re-validated after extraction, and a
/// plain name still extracts (its guest-only links intact).
#[tokio::test]
async fn rootfs_extraction_cannot_plant_sidecar_symlinks() {
    let h = spawn("rootfs-escape").await;
    let ok = h.deploy(&[("index.html", "v1")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    let evil = inner_tarball(
        &[],
        &[("_database", "/var/lib/jkbase/hosting/victim/live/_database")],
    );
    for name in [
        "_servers/...tar.gz",
        "_servers/..tar.gz",
        "_servers/.tar.gz",
    ] {
        let body = artifact_with_blobs(&[("index.html", "v2")], &[(name, &evil)]);
        let r = h.deploy_raw(body).await;
        assert_eq!(r.status().as_u16(), 409, "{name} must be refused");
        assert!(
            same(&h.live_target(), &h.version_dir(1)),
            "{name}: live stays on v1"
        );
        assert_eq!(h.version_dirs(), vec!["v1"], "{name}: refused tree removed");
    }

    let rootfs = inner_tarball(&[("etc/hostname", "web")], &[("bin/sh", "/bin/busybox")]);
    let body = artifact_with_blobs(&[("index.html", "v2")], &[("_servers/web.tar.gz", &rootfs)]);
    let r = h.deploy_raw(body).await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let v = h.version_dir(h.current_version().unwrap());
    let sh = v.join("_servers/web/bin/sh");
    assert!(
        std::fs::symlink_metadata(&sh)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!v.join("_servers/web.tar.gz").exists());
}

/// Schema push clones the live tree (recreating its links) and writes the new SDL under
/// `_database/`; a live tree with a symlinked `_database` (one predating activation's check)
/// must be refused BEFORE that write, or it lands in another tenant's tree as root.
#[tokio::test]
async fn schema_push_refuses_a_live_tree_with_a_symlinked_database_dir() {
    let h = spawn("schema-symlink").await;
    let ok = h
        .deploy(&[
            ("index.html", "v1"),
            ("_database.json", r#"{"engine":"rhypedb"}"#),
        ])
        .await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    // A victim's schema outside this tree, and a `_database` link to it planted in v1.
    let victim = h.deploy_dir.join("victim").join("_database");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("schema.rhype"), "victim").unwrap();
    std::os::unix::fs::symlink(&victim, h.version_dir(1).join("_database")).unwrap();

    let r = reqwest::Client::new()
        .post(format!("http://{}/projects/app/db/schema", h.addr))
        .bearer_auth(&h.token)
        .json(&serde_json::json!({ "sdl": "type Evil {}" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 409, "{}", r.text().await.unwrap());
    assert_eq!(
        std::fs::read_to_string(victim.join("schema.rhype")).unwrap(),
        "victim"
    );
    assert_eq!(h.current_version(), Some(1));
}

/// A deploy that fails PAST teardown (bad manifest → boot failure) is committed, so it is pruned
/// like a success: otherwise a tenant could pile up unpruned versions with deploys that fail on
/// purpose (shared-disk DoS; the storage cap bills only the live version).
#[tokio::test]
async fn failed_deploys_are_still_pruned() {
    let h = spawn("prune-failed").await;
    for i in 0..14 {
        let body = format!("v{i}");
        let r = h
            .deploy(&[("index.html", body.as_str()), (CB_FAIL, "")])
            .await;
        assert_eq!(r.status().as_u16(), 500);
    }
    assert_eq!(h.history().len(), 10, "history bounded");
    assert_eq!(h.version_dirs().len(), 10, "dirs bounded");
}
