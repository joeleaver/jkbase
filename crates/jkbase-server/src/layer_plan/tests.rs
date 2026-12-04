use super::*;

#[test]
fn safe_filename() {
    let hex = "a".repeat(64);
    assert!(is_safe_layer_filename(&format!("sha256-{hex}.erofs")));
    assert!(!is_safe_layer_filename("sha256-xyz.erofs"));
    assert!(!is_safe_layer_filename("../escape.erofs"));
    assert!(!is_safe_layer_filename(&format!("sha256-{hex}.tar")));
    assert!(!is_safe_layer_filename("sha256-/etc/passwd.erofs"));
}

#[test]
fn device_nodes() {
    assert_eq!(device_node(0), "/dev/vda");
    assert_eq!(device_node(1), "/dev/vdb");
    assert_eq!(device_node(2), "/dev/vdc");
    assert_eq!(device_node(4), "/dev/vde");
}

#[test]
fn filename_digest_roundtrip() {
    let hex = "b".repeat(64);
    let f = format!("sha256-{hex}.erofs");
    assert_eq!(filename_to_digest(&f), format!("sha256:{hex}"));
}

#[test]
fn device_map_matches_attach_order() {
    // Fabricate a store (base + bun runtime) and a one-server deployment, then
    // assert the baked device map (`runtime_layers`) lines up with the attach
    // order (`layer_paths`) that vm.rs PUTs as vdc.. — the load-bearing contract.
    let root = std::env::temp_dir().join(format!("lp-dev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(store.join("x")).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&rt_f), b"rt").unwrap();
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}"}}}}}}"#,
            a = "a".repeat(64),
            b = "b".repeat(64),
        ),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_servers/api.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
    )
    .unwrap();

    let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

    // Attach order vm.rs uses for vdc.. : [base, runtime, app].
    assert_eq!(plan.layer_paths.len(), 3);
    assert!(plan.layer_paths[0].ends_with(&base_f), "vdc = base");
    assert!(plan.layer_paths[1].ends_with(&rt_f), "vdd = runtime");
    assert!(plan.layer_paths[2].ends_with(&app_f), "vde = app");

    // The server's overlay (app:runtime:base) must name the devices the attach
    // order produces: app=vde(idx2), runtime=vdd(idx1), base=vdc(idx0).
    let s = &plan.runtime_layers.servers["api"];
    assert_eq!(s.layers, vec!["/dev/vde", "/dev/vdd", "/dev/vdc"]);

    // Cross-check: each server-layer device letter indexes back to the right
    // blob in layer_paths (device vd(c+i) ↔ layer_paths[i]).
    for dev in &s.layers {
        let letter = dev.chars().last().unwrap();
        let idx = (letter as u8 - b'c') as usize;
        assert!(idx < plan.layer_paths.len(), "{dev} maps into layer_paths");
    }

    // Data disk attaches after the 3 layers: vd(c+3) = vdf.
    assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdf"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn single_layer_for_image_self_server() {
    // An image/self server is a single self-contained App layer: no base, no
    // runtime, no platform.json dependency. The device map is [app] only, and
    // the data disk attaches right after the lone app layer.
    let root = std::env::temp_dir().join(format!("lp-self-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store"); // intentionally has NO platform.json
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();

    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(
        deploy.join("_servers/web.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#),
    )
    .unwrap();

    // No platform.json is read because there are no layered servers.
    let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

    // Exactly one blob attaches (the app), at vdc.
    assert_eq!(plan.layer_paths.len(), 1);
    assert!(plan.layer_paths[0].ends_with(&app_f), "vdc = app");

    // The overlay is a single lowerdir — the whole image rootfs.
    let s = &plan.runtime_layers.servers["web"];
    assert_eq!(s.layers, vec!["/dev/vdc"]);

    // Data disk attaches right after: vd(c+1) = vdd.
    assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdd"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mixed_layered_and_image_self_servers() {
    // A bun (layered) server and an image/self server in one deployment: base +
    // runtime are present (the bun server needs them); the image/self server is
    // app-only; both app layers attach after the shared base/runtime.
    let root = std::env::temp_dir().join(format!("lp-mixed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
    let api_app = format!("sha256-{}.erofs", "c".repeat(64));
    let web_app = format!("sha256-{}.erofs", "d".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&rt_f), b"rt").unwrap();
    std::fs::write(deploy.join("_layers").join(&api_app), b"api").unwrap();
    std::fs::write(deploy.join("_layers").join(&web_app), b"web").unwrap();
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}"}}}}}}"#,
            a = "a".repeat(64),
            b = "b".repeat(64),
        ),
    )
    .unwrap();
    // Sorted by name: api (bun) then web (image/self).
    std::fs::write(
        deploy.join("_servers/api.json"),
        format!(r#"{{"app_layer":"{api_app}","runtime":"bun","port":3000}}"#),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_servers/web.json"),
        format!(r#"{{"app_layer":"{web_app}","runtime":"image/self","port":8080}}"#),
    )
    .unwrap();

    let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

    // Attach order: base(vdc), bun-rt(vdd), api-app(vde), web-app(vdf).
    assert_eq!(plan.layer_paths.len(), 4);
    assert!(plan.layer_paths[0].ends_with(&base_f));
    assert!(plan.layer_paths[1].ends_with(&rt_f));
    assert!(plan.layer_paths[2].ends_with(&api_app));
    assert!(plan.layer_paths[3].ends_with(&web_app));

    // api stacks app:runtime:base; web is app-only.
    assert_eq!(
        plan.runtime_layers.servers["api"].layers,
        vec!["/dev/vde", "/dev/vdd", "/dev/vdc"]
    );
    assert_eq!(plan.runtime_layers.servers["web"].layers, vec!["/dev/vdf"]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn verity_params_propagate_to_device_map() {
    // platform.json carrying dm-verity params on base + runtime must surface in the
    // baked `_layers.json` verity map, keyed by the SAME device the overlay stack
    // references. The per-tenant app layer carries no verity entry (mounted directly).
    let root = std::env::temp_dir().join(format!("lp-verity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&rt_f), b"rt").unwrap();
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();

    let base_root = "1".repeat(64);
    let rt_root = "2".repeat(64);
    let salt = "ab".repeat(32);
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}","verity":{{"root_hash":"{br}","salt":"{s}","data_size":8192}}}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}","verity":{{"root_hash":"{rr}","salt":"{s}","data_size":4096}}}}}}}}"#,
            a = "a".repeat(64),
            b = "b".repeat(64),
            br = base_root,
            rr = rt_root,
            s = salt,
        ),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_servers/api.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
    )
    .unwrap();

    let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

    // Attach order [base(vdc), runtime(vdd), app(vde)] ⇒ verity keyed by vdc/vdd only.
    let verity = &plan.runtime_layers.verity;
    assert_eq!(
        verity.len(),
        2,
        "base + runtime have verity; the app layer does not"
    );
    assert_eq!(verity["/dev/vdc"].root_hash, base_root);
    assert_eq!(verity["/dev/vdc"].data_size, 8192);
    assert_eq!(verity["/dev/vdd"].root_hash, rt_root);
    assert_eq!(verity["/dev/vdd"].data_size, 4096);
    assert!(
        !verity.contains_key("/dev/vde"),
        "app layer mounts directly (no verity)"
    );

    // Every verity key must be a device the server overlay actually stacks.
    let stacked: std::collections::BTreeSet<&str> = plan.runtime_layers.servers["api"]
        .layers
        .iter()
        .map(|s| s.as_str())
        .collect();
    for dev in verity.keys() {
        assert!(
            stacked.contains(dev.as_str()),
            "{dev} must be in the overlay stack"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn image_self_has_no_verity_map() {
    // A self-contained image/self deployment reads no platform.json and so the baked
    // device map carries no verity entries — the single app layer mounts directly.
    let root = std::env::temp_dir().join(format!("lp-self-noverity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(
        deploy.join("_servers/web.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#),
    )
    .unwrap();
    let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();
    assert!(plan.runtime_layers.verity.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// A tenant app layer is attached to the VM BY PATH, and its sha256 is checked only against
/// the tenant-declared digest — so a `_layers/<blob>` symlink would hand the guest any host
/// file whose name/digest it can guess (e.g. another tenant's content-addressed layer).
/// Likewise a symlinked server manifest must not be read.
#[test]
fn symlinked_app_layer_or_manifest_is_refused() {
    let root = std::env::temp_dir().join(format!("lp-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    let victim = root.join("victim");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();
    let app_f = format!("sha256-{}.erofs", "d".repeat(64));
    std::fs::write(victim.join(&app_f), b"victim layer").unwrap();
    std::os::unix::fs::symlink(victim.join(&app_f), deploy.join("_layers").join(&app_f))
        .unwrap();
    let manifest = format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#);
    std::fs::write(deploy.join("_servers/web.json"), &manifest).unwrap();
    let err = compute_layer_plan(&deploy, &store, false, false).unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");

    // Manifest itself symlinked (layer real): refused too.
    std::fs::remove_file(deploy.join("_layers").join(&app_f)).unwrap();
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(victim.join("web.json"), &manifest).unwrap();
    std::fs::remove_file(deploy.join("_servers/web.json")).unwrap();
    std::os::unix::fs::symlink(victim.join("web.json"), deploy.join("_servers/web.json"))
        .unwrap();
    assert!(compute_layer_plan(&deploy, &store, false, false).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn empty_plan_for_no_servers() {
    let dir = std::env::temp_dir().join(format!("lp-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("_servers")).unwrap();
    let plan = compute_layer_plan(&dir, &dir, false, false).unwrap();
    assert!(plan.layer_paths.is_empty());
    assert!(plan.runtime_layers.servers.is_empty());
    assert!(plan.runtime_layers.data_device.is_none());

    let plan = compute_layer_plan(&dir, &dir, true, false).unwrap();
    assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdc"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn database_only_attaches_rhypedb_over_base() {
    // A DB-only project (no tenant servers) with a baked _database.json attaches
    // base + the shared rhypedb runtime; the DB overlay is rhypedb:base (no app
    // layer), it is NOT in the tenant `servers` map, and the data disk lands after.
    let root = std::env::temp_dir().join(format!("lp-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
            a = "a".repeat(64),
            e = "e".repeat(64),
        ),
    )
    .unwrap();
    // The host-baked DB marker — presence is the trigger (contents not read here).
    std::fs::write(
        deploy.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"schema.rhype"}"#,
    )
    .unwrap();

    let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

    // Attach order: base(vdc), rhypedb-runtime(vdd).
    assert_eq!(plan.layer_paths.len(), 2);
    assert!(plan.layer_paths[0].ends_with(&base_f), "vdc = base");
    assert!(
        plan.layer_paths[1].ends_with(&rh_f),
        "vdd = rhypedb runtime"
    );

    // DB overlay = rhypedb:base; the DB is NOT a tenant server.
    let db = plan
        .runtime_layers
        .database
        .as_ref()
        .expect("database overlay present");
    assert_eq!(db.layers, vec!["/dev/vdd", "/dev/vdc"]);
    assert!(
        plan.runtime_layers.servers.is_empty(),
        "DB is not a tenant server"
    );

    // Data disk attaches after the 2 layers: vd(c+2) = vde.
    assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vde"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn database_alongside_a_bun_server() {
    // DB + a bun server share the base; both the bun and rhypedb runtimes attach.
    let root = std::env::temp_dir().join(format!("lp-db-srv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
    let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&bun_f), b"bun").unwrap();
    std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{bun_f}"}},"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
            a = "a".repeat(64),
            b = "b".repeat(64),
            e = "e".repeat(64),
        ),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_servers/api.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"s.rhype"}"#,
    )
    .unwrap();

    let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

    // Runtimes sorted bun,rhypedb. Order: base(vdc), bun(vdd), rhypedb(vde), app(vdf).
    assert_eq!(plan.layer_paths.len(), 4);
    assert!(plan.layer_paths[0].ends_with(&base_f));
    assert!(plan.layer_paths[1].ends_with(&bun_f));
    assert!(plan.layer_paths[2].ends_with(&rh_f));
    assert!(plan.layer_paths[3].ends_with(&app_f));

    // bun server overlay app:bun:base; DB overlay rhypedb:base.
    assert_eq!(
        plan.runtime_layers.servers["api"].layers,
        vec!["/dev/vdf", "/dev/vdd", "/dev/vdc"]
    );
    assert_eq!(
        plan.runtime_layers.database.as_ref().unwrap().layers,
        vec!["/dev/vde", "/dev/vdc"]
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Build a bun-server + managed-DB deployment fixture, returning (root, store, deploy).
#[cfg(test)]
fn bun_plus_db_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("lp-content-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(deploy.join("_servers")).unwrap();
    std::fs::create_dir_all(deploy.join("_layers")).unwrap();
    std::fs::create_dir_all(deploy.join("_database")).unwrap();

    let base_f = format!("sha256-{}.erofs", "a".repeat(64));
    let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
    let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    std::fs::write(store.join(&base_f), b"base").unwrap();
    std::fs::write(store.join(&bun_f), b"bun").unwrap();
    std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
    std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
    std::fs::write(
        store.join("platform.json"),
        format!(
            r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{bun_f}"}},"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
            a = "a".repeat(64),
            b = "b".repeat(64),
            e = "e".repeat(64),
        ),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_servers/api.json"),
        format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
    )
    .unwrap();
    std::fs::write(
        deploy.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"_database/schema.rhype","tier":"dedicated"}"#,
    )
    .unwrap();
    std::fs::write(deploy.join("_database/schema.rhype"), b"type T { n: String }").unwrap();
    (root, store, deploy)
}

#[test]
fn app_no_db_content_drops_the_managed_db_overlay() {
    // A dedicated project's APP VM: bun server present, but NO rhypedb overlay / runtime — so
    // the app agent can never co-locate a second rhypedb over the DB VM's data disk.
    let (root, store, deploy) = bun_plus_db_fixture("appnodb");
    let plan =
        compute_layer_plan_with(&deploy, &store, false, false, ImageContent::AppNoDb).unwrap();

    assert!(
        plan.runtime_layers.database.is_none(),
        "AppNoDb must NOT attach the managed-DB overlay"
    );
    assert!(
        plan.runtime_layers.servers.contains_key("api"),
        "the app server is still present"
    );
    // base(vdc) + bun(vdd) + app(vde) only — the rhypedb runtime blob is absent.
    assert_eq!(plan.layer_paths.len(), 3, "no rhypedb runtime layer");
    let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
    assert!(
        !plan.layer_paths.iter().any(|p| p.ends_with(&rh_f)),
        "rhypedb runtime must not be attached to the app VM"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn db_only_content_drops_the_app_servers() {
    // The dedicated DB VM: rhypedb overlay present, and NO tenant server (even though a bun
    // server exists in the tree) — the agent runs only rhypedb.
    let (root, store, deploy) = bun_plus_db_fixture("dbonly");
    let plan =
        compute_layer_plan_with(&deploy, &store, true, false, ImageContent::DbOnly).unwrap();

    assert!(
        plan.runtime_layers.servers.is_empty(),
        "DbOnly must NOT attach any tenant server"
    );
    let db = plan
        .runtime_layers
        .database
        .as_ref()
        .expect("DbOnly attaches the managed-DB overlay");
    // Only base + rhypedb attach (no bun runtime, no app layer): base(vdc), rhypedb(vdd).
    assert_eq!(plan.layer_paths.len(), 2, "only base + rhypedb");
    assert_eq!(db.layers, vec!["/dev/vdd", "/dev/vdc"]);
    let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
    let app_f = format!("sha256-{}.erofs", "c".repeat(64));
    assert!(
        !plan.layer_paths.iter().any(|p| p.ends_with(&bun_f) || p.ends_with(&app_f)),
        "no app runtime/app layer in the DB image"
    );
    let _ = std::fs::remove_dir_all(&root);
}
