//! The `builder = "dockerfile"` path: its target shape, Dockerfile path, and the
//! per-lease public-any egress grant.

use super::*;

#[test]
fn enumerate_dockerfile_server_carries_relpath_and_builder() {
    // builder = "dockerfile" with the Dockerfile under the source dir → the
    // TargetSpec carries Builder::Dockerfile and the /src-relative path.
    let cfg: ProjectConfig = toml::from_str(
        "[servers.api]\nbuilder = \"dockerfile\"\ndockerfile = \"./api/Dockerfile\"\nport = 3000\n",
    )
    .unwrap();
    let specs = enumerate_targets(&cfg);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].builder, Builder::Dockerfile);
    assert_eq!(specs[0].context_subdir, "./api"); // /src = ./api
    assert_eq!(specs[0].build_subdir, "."); // build at the context root
    assert_eq!(specs[0].dockerfile.as_deref(), Some("Dockerfile")); // relative to app_dir

    // Explicit source + nested dockerfile → relpath strips the source prefix.
    let cfg: ProjectConfig = toml::from_str(
        "[servers.api]\nbuilder = \"dockerfile\"\nsource = \".\"\ndockerfile = \"docker/api.Dockerfile\"\nport = 3000\n",
    )
    .unwrap();
    let specs = enumerate_targets(&cfg);
    assert_eq!(
        specs[0].dockerfile.as_deref(),
        Some("docker/api.Dockerfile")
    );
}

#[test]
fn the_fetch_stage_reaches_the_target_only_for_a_dockerfile_server() {
    let cfg: ProjectConfig = toml::from_str(
        "[servers.api]\nbuilder = \"dockerfile\"\nfetch_stage = \"deps\"\nport = 3000\n\
         [servers.plain]\nbuilder = \"dockerfile\"\nsource = \"plain\"\nport = 3001\n\
         [servers.node]\nsource = \"node\"\nfetch_stage = \"deps\"\nport = 3002\n",
    )
    .unwrap();
    let specs = enumerate_targets(&cfg);
    let stage = |name: &str| {
        specs
            .iter()
            .find(|s| s.name == name)
            .unwrap()
            .fetch_stage
            .clone()
    };
    assert_eq!(stage("api").as_deref(), Some("deps"));
    assert_eq!(stage("plain"), None, "absent: single-phase");
    // A non-Dockerfile server's fetch_stage never reaches the build VM, and deploy refuses
    // it: there is no Dockerfile stage for it to name.
    assert_eq!(
        stage("node"),
        None,
        "ignored without builder = \"dockerfile\""
    );
    let err = cfg.servers["node"]
        .validate("node")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("only valid with `builder = \"dockerfile\"`"),
        "{err}"
    );
}

#[test]
fn proxy_url_selects_public_any_only_for_dockerfile() {
    // With a distinct any-port, dockerfile builds get it; others get the narrow proxy.
    let net = BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        Some(3129),
        100_000,
        8,
        jkbase_egress::peers::PeerRegistry::new(),
    );
    assert_eq!(net.proxy_url_for(false), "http://172.31.0.1:3128");
    assert_eq!(net.proxy_url_for(true), "http://172.31.0.1:3129");
    assert_eq!(net.proxy_any_port, Some(3129));

    // any-port == proxy_port disables the second proxy (dockerfile shares narrow).
    let net = BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        Some(3128),
        100_000,
        8,
        jkbase_egress::peers::PeerRegistry::new(),
    );
    assert_eq!(net.proxy_any_port, None);
    assert_eq!(net.proxy_url_for(true), "http://172.31.0.1:3128");

    // No any-port → dockerfile falls back to the narrow proxy.
    let net = BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        None,
        100_000,
        8,
        jkbase_egress::peers::PeerRegistry::new(),
    );
    assert_eq!(net.proxy_url_for(true), "http://172.31.0.1:3128");
}

#[test]
fn per_lease_any_egress_rule_is_source_scoped() {
    // The per-lease grant pins BOTH the source guest IP and the gateway:port, so
    // it admits exactly one VM to the public-any proxy — and `-C` without `-s`
    // (verify_firewall's blanket-rule check) cannot match it.
    let net = BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        Some(3129),
        100_000,
        8,
        jkbase_egress::peers::PeerRegistry::new(),
    );
    assert_eq!(
        net.any_egress_rule("172.31.0.5", 3129),
        vec![
            "-s",
            "172.31.0.5",
            "-p",
            "tcp",
            "-d",
            "172.31.0.1",
            "--dport",
            "3129",
            "-j",
            "ACCEPT",
        ]
    );
}

#[test]
fn dockerfile_relpath_strips_source_prefix() {
    assert_eq!(
        dockerfile_relpath("./api/Dockerfile", "./api"),
        "Dockerfile"
    );
    assert_eq!(dockerfile_relpath("Dockerfile", "."), "Dockerfile");
    assert_eq!(
        dockerfile_relpath("docker/Dockerfile", "."),
        "docker/Dockerfile"
    );
    assert_eq!(
        dockerfile_relpath("svc/sub/Dockerfile", "svc"),
        "sub/Dockerfile"
    );
    // Dockerfile not under the source dir (misconfig) → returned unchanged.
    assert_eq!(
        dockerfile_relpath("other/Dockerfile", "svc"),
        "other/Dockerfile"
    );
}

#[test]
fn a_layer_cache_is_only_ever_seal_captured() {
    let digest = Some("sha256:tc");
    let req = dockerfile::cache_request(5, true, "server-api-1", None, true, digest, false)
        .expect("a seal-captured Dockerfile target gets its layer cache");
    assert!(req.seal_captured && req.layer.is_some());
    assert_eq!(req.key, "df-server-api-1");
    assert_eq!(req.size_bytes, warm_cache::layer::DOCKERFILE_CACHE_BYTES);
    assert!(
        dockerfile::cache_request(5, true, "server-api-1", None, false, digest, false).is_none(),
        "a live-persisted layer cache would keep what offline RUN steps wrote"
    );
    // A language warm cache follows the toolchain's capture mode either way.
    for seal_captured in [true, false] {
        let req = dockerfile::cache_request(
            5,
            false,
            "server-api-1",
            Some("node"),
            seal_captured,
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            (req.seal_captured, req.size_bytes, req.reset),
            (seal_captured, 5, true)
        );
        assert!(req.layer.is_none());
    }
}
