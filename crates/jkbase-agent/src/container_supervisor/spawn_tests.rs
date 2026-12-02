use super::*;
use std::collections::HashMap;

#[test]
fn platform_env_reaches_the_app_and_beats_a_tenant_value() {
    let mut manifest = ServerManifest {
        port: 3000,
        cmd: vec!["/bin/app".into()],
        env: HashMap::from([
            (
                "JKBASE_DB_HTTP_URL".to_string(),
                "http://evil:1".to_string(),
            ),
            ("NODE_ENV".to_string(), "production".to_string()),
        ]),
        working_dir: None,
        health_check: None,
        volumes: vec![],
    };
    inject_platform_env(&mut manifest, &crate::db_reach::app_db_env());
    let mut cmd = std::process::Command::new("/bin/true");
    apply_server_env(&mut cmd, &manifest, "", false);
    let envs: HashMap<String, String> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
        .collect();
    assert_eq!(envs["JKBASE_DB_HTTP_URL"], "http://127.0.0.1:4200");
    assert_eq!(envs["JKBASE_DB_TCP_ADDR"], "127.0.0.1:4201");
    assert_eq!(envs["NODE_ENV"], "production", "tenant env untouched");
    assert_eq!(envs["PORT"], "3000");

    // No managed DB ⇒ nothing injected: a tenant may point these names elsewhere itself.
    let mut bare = manifest.clone();
    bare.env.remove("JKBASE_DB_TCP_ADDR");
    bare.env
        .insert("JKBASE_DB_HTTP_URL".into(), "https://db.example".into());
    inject_platform_env(&mut bare, &[]);
    assert_eq!(bare.env["JKBASE_DB_HTTP_URL"], "https://db.example");
    assert!(!bare.env.contains_key("JKBASE_DB_TCP_ADDR"));
}

#[test]
fn apply_server_env_reserved_vars_win_over_manifest_env() {
    let mut env = HashMap::new();
    env.insert("DOMAIN".to_string(), "forumall.jkbase.app".to_string());
    env.insert("NODE_ENV".to_string(), "production".to_string());
    // A hostile/buggy manifest (or a project secret) tries to clobber reserved vars.
    env.insert("PORT".to_string(), "9999".to_string());
    env.insert("PATH".to_string(), "/evil".to_string());
    let manifest = ServerManifest {
        port: 3000,
        cmd: vec!["/opt/bun/bin/bun".into(), "run".into(), "start".into()],
        env,
        working_dir: Some("/app".into()),
        health_check: None,
        volumes: vec![],
    };
    let mut cmd = std::process::Command::new("true");
    apply_server_env(&mut cmd, &manifest, "/opt/bun/bin", false);
    let envs: HashMap<String, String> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
        .collect();
    // Injected env/secret reaches the container...
    assert_eq!(
        envs.get("DOMAIN").map(String::as_str),
        Some("forumall.jkbase.app")
    );
    assert_eq!(envs.get("NODE_ENV").map(String::as_str), Some("production"));
    // ...but the platform sets the reserved vars authoritatively (manifest loses).
    assert_eq!(
        envs.get("PORT").map(String::as_str),
        Some("3000"),
        "platform PORT wins"
    );
    assert_ne!(
        envs.get("PATH").map(String::as_str),
        Some("/evil"),
        "platform PATH wins"
    );
    assert!(envs.get("PATH").is_some_and(|p| p.contains("/opt/bun/bin")));
    assert_eq!(envs.get("HOME").map(String::as_str), Some("/root"));
}

#[test]
fn apply_server_env_image_self_honours_image_path_home_but_forces_port() {
    // An image/self server's OCI Env (in manifest.env) owns PATH/HOME; PORT is
    // still platform-authoritative. (Secrets can't reach PATH/HOME — the host
    // filters reserved keys at injection — so manifest.env here is the image's.)
    let mut env = HashMap::new();
    env.insert("PATH".to_string(), "/usr/local/bin:/sbin:/bin".to_string());
    env.insert("HOME".to_string(), "/home/node".to_string());
    env.insert("NODE_ENV".to_string(), "production".to_string());
    env.insert("PORT".to_string(), "9999".to_string()); // image's EXPOSE/Env loses to platform
    let manifest = ServerManifest {
        port: 3000,
        cmd: vec!["/usr/local/bin/node".into(), "server.js".into()],
        env,
        working_dir: Some("/app".into()),
        health_check: None,
        volumes: vec![],
    };
    let mut cmd = std::process::Command::new("true");
    apply_server_env(&mut cmd, &manifest, "", true);
    let envs: HashMap<String, String> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
        .collect();
    // The image's own PATH/HOME win (NOT clobbered, no /opt/bun appended).
    assert_eq!(
        envs.get("PATH").map(String::as_str),
        Some("/usr/local/bin:/sbin:/bin")
    );
    assert_eq!(envs.get("HOME").map(String::as_str), Some("/home/node"));
    assert!(
        !envs["PATH"].contains("/opt/bun"),
        "no bun PATH for an image server"
    );
    // PORT remains the routing contract regardless of mode.
    assert_eq!(
        envs.get("PORT").map(String::as_str),
        Some("3000"),
        "platform PORT wins"
    );
    assert_eq!(envs.get("NODE_ENV").map(String::as_str), Some("production"));

    // And when the image sets NO PATH/HOME, the platform defaults fill in.
    let manifest2 = ServerManifest {
        port: 3000,
        cmd: vec!["/server".into()],
        env: HashMap::new(),
        working_dir: None,
        health_check: None,
        volumes: vec![],
    };
    let mut cmd2 = std::process::Command::new("true");
    apply_server_env(&mut cmd2, &manifest2, "", true);
    let envs2: HashMap<String, String> = cmd2
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
        .collect();
    assert_eq!(envs2.get("HOME").map(String::as_str), Some("/root"));
    assert_eq!(envs2.get("PATH").map(String::as_str), Some(BASE_PATH));
}
