use super::*;
use jkbase_common::config::PlatformEgress;

/// A deploy tree may carry tenant-planted symlinks (a raw tarball keeps them); staging must
/// never write through one (cross-tenant/host overwrite as root, e.g. secrets/env into
/// another tenant's manifest) nor read through one into the image (exfil). Activation
/// refuses such trees; this is the backstop for trees that predate it.
#[test]
fn staging_never_follows_planted_symlinks() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("ls-symlink-{nanos}"));
    let outside = root.join("victim");
    std::fs::create_dir_all(outside.join("_database")).unwrap();
    let victim_manifest = outside.join("api.json");
    std::fs::write(&victim_manifest, br#"{"env":{}}"#).unwrap();
    std::fs::write(outside.join("_database/schema.rhype"), b"victim").unwrap();
    let secrets = BTreeMap::from([("LD_PRELOAD".to_string(), "/evil.so".to_string())]);

    // `_servers/api.json` → a victim's manifest: injection refuses, victim untouched.
    let stage = root.join("stage");
    std::fs::create_dir_all(stage.join("_servers")).unwrap();
    std::os::unix::fs::symlink(&victim_manifest, stage.join("_servers/api.json")).unwrap();
    assert!(inject_secrets(&stage.join("_servers"), &secrets).is_err());
    assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

    // `_servers` itself → a victim's dir: refused, nothing written there.
    let stage2 = root.join("stage2");
    std::fs::create_dir_all(&stage2).unwrap();
    std::os::unix::fs::symlink(&outside, stage2.join("_servers")).unwrap();
    assert!(inject_secrets(&stage2.join("_servers"), &secrets).is_err());
    assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

    // Function sidecar → a victim file: the credential is never written through it.
    let stage3 = root.join("stage3");
    std::fs::create_dir_all(stage3.join("_functions")).unwrap();
    std::fs::write(stage3.join("_functions/f.wasm"), b"\0asm").unwrap();
    std::os::unix::fs::symlink(&victim_manifest, stage3.join("_functions/f.json")).unwrap();
    assert!(inject_function_secrets(&stage3.join("_functions"), &secrets, None).is_err());
    assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

    // A host-authored file whose name a tenant planted as a symlink is REPLACED, not
    // written through.
    let planted = stage.join(PlatformEgress::FILE);
    std::os::unix::fs::symlink(&victim_manifest, &planted).unwrap();
    write_fresh(&planted, b"host").unwrap();
    assert_eq!(std::fs::read(&planted).unwrap(), b"host");
    assert!(
        !std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

    // DB-VM staging: a symlinked `_database` / `_database.json` never pulls foreign
    // content into the image.
    let deploy = root.join("deploy");
    std::fs::create_dir_all(&deploy).unwrap();
    std::os::unix::fs::symlink(outside.join("_database"), deploy.join("_database")).unwrap();
    let db_stage = root.join("db-stage");
    std::fs::create_dir_all(&db_stage).unwrap();
    assert!(stage_deployment_tree(&deploy, &db_stage, ImageContent::DbOnly).is_err());
    assert!(!db_stage.join("_database/schema.rhype").exists());
    std::fs::remove_file(deploy.join("_database")).unwrap();
    std::os::unix::fs::symlink(&victim_manifest, deploy.join("_database.json")).unwrap();
    assert!(stage_deployment_tree(&deploy, &db_stage, ImageContent::DbOnly).is_err());
    assert!(!db_stage.join("_database.json").exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn inject_secrets_merges_env_and_filters_reserved() {
    let dir = std::env::temp_dir().join(format!("ls-secrets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let servers = dir.join("_servers");
    std::fs::create_dir_all(&servers).unwrap();
    // A server manifest as the buildpack writes it (env = NODE_ENV only).
    std::fs::write(
        servers.join("app.json"),
        r#"{"port":3000,"cmd":["/opt/bun/bin/bun","run","start"],"env":{"NODE_ENV":"production"}}"#,
    )
    .unwrap();

    let mut secrets = BTreeMap::new();
    secrets.insert("DOMAIN".to_string(), "forumall.jkbase.app".to_string());
    secrets.insert("NODE_ENV".to_string(), "staging".to_string()); // overrides build env
    secrets.insert("PORT".to_string(), "9999".to_string()); // reserved → filtered
    secrets.insert("PATH".to_string(), "/evil".to_string()); // reserved → filtered
    secrets.insert("BAD=KEY".to_string(), "x".to_string()); // '=' in key → skipped
    secrets.insert(String::new(), "x".to_string()); // empty key → skipped
    secrets.insert("NUL_VAL".to_string(), "a\0b".to_string()); // NUL value → skipped
    secrets.insert("NUL\0KEY".to_string(), "x".to_string()); // NUL key → skipped

    inject_secrets(&servers, &secrets).unwrap();

    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(servers.join("app.json")).unwrap()).unwrap();
    let env = v["env"].as_object().unwrap();
    assert_eq!(env["DOMAIN"], "forumall.jkbase.app");
    assert_eq!(
        env["NODE_ENV"], "staging",
        "secret overrides build-time env"
    );
    assert!(!env.contains_key("PORT"), "reserved PORT must be filtered");
    assert!(!env.contains_key("PATH"), "reserved PATH must be filtered");
    // Spawn-breaking keys/values are dropped (never reach the agent's Command::env).
    assert!(!env.contains_key("BAD=KEY"), "key with '=' must be skipped");
    assert!(
        !env.contains_key("NUL_VAL"),
        "value with NUL must be skipped"
    );
    assert!(
        env.keys().all(|k| !k.is_empty() && !k.contains('\0')),
        "empty/NUL keys must be skipped"
    );
    // cmd/port preserved.
    assert_eq!(v["port"], 3000);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inject_secrets_creates_env_and_noops_without_dir() {
    // Missing _servers dir is a no-op, not an error.
    let missing = std::env::temp_dir().join(format!("ls-nosrv-{}", std::process::id()));
    let mut secrets = BTreeMap::new();
    secrets.insert("X".to_string(), "y".to_string());
    inject_secrets(&missing.join("_servers"), &secrets).unwrap();

    // A manifest with no `env` gets one created.
    let dir = std::env::temp_dir().join(format!("ls-noenv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let servers = dir.join("_servers");
    std::fs::create_dir_all(&servers).unwrap();
    std::fs::write(servers.join("app.json"), r#"{"port":3000,"cmd":["x"]}"#).unwrap();
    inject_secrets(&servers, &secrets).unwrap();
    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(servers.join("app.json")).unwrap()).unwrap();
    assert_eq!(v["env"]["X"], "y");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inject_function_secrets_creates_and_merges_sidecars() {
    let dir = std::env::temp_dir().join(format!("ls-fnsec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let functions = dir.join("_functions");
    std::fs::create_dir_all(&functions).unwrap();
    // One function with a pre-existing sidecar (runtime declared), one with none.
    std::fs::write(functions.join("api.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
    std::fs::write(functions.join("api.json"), r#"{"runtime":"wasi-http"}"#).unwrap();
    std::fs::write(functions.join("beat.wasm"), b"\0asm\x01\0\0\0").unwrap();

    let mut secrets = BTreeMap::new();
    secrets.insert("API_KEY".to_string(), "sk-live-123".to_string());
    // Functions have no reserved env, so PATH is a perfectly valid secret here.
    secrets.insert("PATH".to_string(), "/custom".to_string());
    secrets.insert("BAD=KEY".to_string(), "x".to_string()); // '=' in key → skipped
    secrets.insert("NUL_VAL".to_string(), "a\0b".to_string()); // NUL value → skipped

    let binding = StorageBinding {
        access_key_id: "JKBND-proj".into(),
        secret_key: "s3cr3t".into(),
    };
    inject_function_secrets(&functions, &secrets, Some(&binding)).unwrap();

    let api: serde_json::Value =
        serde_json::from_slice(&std::fs::read(functions.join("api.json")).unwrap()).unwrap();
    assert_eq!(api["runtime"], "wasi-http", "existing runtime preserved");
    assert_eq!(api["env"]["API_KEY"], "sk-live-123");
    assert_eq!(
        api["env"]["PATH"], "/custom",
        "no reserved filter for functions"
    );
    assert!(!api["env"].as_object().unwrap().contains_key("BAD=KEY"));
    assert!(!api["env"].as_object().unwrap().contains_key("NUL_VAL"));
    // The binding rides a reserved top-level field, NOT env (P0-OBJ-RESERVED-CHANNEL).
    assert_eq!(api["storage_credential"]["access_key_id"], "JKBND-proj");
    assert_eq!(api["storage_credential"]["secret_key"], "s3cr3t");
    assert!(
        !api["env"]
            .as_object()
            .unwrap()
            .contains_key("storage_credential")
    );

    // The function with no prior sidecar gets one created (env only; runtime → sniff).
    let beat: serde_json::Value =
        serde_json::from_slice(&std::fs::read(functions.join("beat.json")).unwrap()).unwrap();
    assert_eq!(beat["env"]["API_KEY"], "sk-live-123");
    assert!(beat.get("runtime").is_none());
    assert_eq!(beat["storage_credential"]["access_key_id"], "JKBND-proj");

    // A later deploy with NO binding clears the stale credential.
    inject_function_secrets(&functions, &secrets, None).unwrap();
    let api2: serde_json::Value =
        serde_json::from_slice(&std::fs::read(functions.join("api.json")).unwrap()).unwrap();
    assert!(
        api2.get("storage_credential").is_none(),
        "stale credential cleared when binding absent"
    );

    // Missing dir is a no-op.
    inject_function_secrets(&dir.join("_nope"), &secrets, None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
