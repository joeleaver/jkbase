//! Unit tests for [`super`] (the egress proxy's allowlist, SSRF pin and mirror gate).

use super::*;
// Test-only: the runtime path re-exports just host_allowed + pick_safe_addr; the
// ip_is_public + IpAddr below are used only by these unit tests.
use jkbase_common::egress::ip_is_public;
use std::net::IpAddr;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn test_mirror(tag: &str) -> Arc<MirrorTls> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = std::env::temp_dir().join(format!("jkb-egmir-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ca = crate::build_ca::BuildCa::load_or_generate(&dir).unwrap();
    let signer = Arc::new(crate::build_ca::CertSigner::new(ca));
    MirrorTls::new(&dir, signer, 1 << 30).unwrap()
}

#[test]
fn mirror_gate_is_registry_443_narrow_only() {
    // Narrow proxy with a mirror: MITM exactly the registry hosts on 443.
    let narrow = EgressConfig::with_default_allowlist().with_mirror(Some(test_mirror("n")));
    assert!(should_mirror(&narrow, "registry.npmjs.org", 443));
    assert!(should_mirror(&narrow, "static.crates.io", 443));
    // Not a registry -> blind tunnel (git, etc.).
    assert!(!should_mirror(&narrow, "github.com", 443));
    // The Rust dist server stays a blind tunnel (rustup verifies against the real cert).
    assert!(!should_mirror(&narrow, "static.rust-lang.org", 443));
    // Wrong port -> never MITM.
    assert!(!should_mirror(&narrow, "registry.npmjs.org", 80));
    // No mirror attached -> blind tunnel.
    let plain = EgressConfig::with_default_allowlist();
    assert!(!should_mirror(&plain, "registry.npmjs.org", 443));
    // I-4: an allow_any (dockerfile) proxy NEVER MITMs. with_mirror DROPS the mirror
    // on an allow_any config (type-gate, not just the runtime should_mirror check).
    let any = EgressConfig::allow_any_public().with_mirror(Some(test_mirror("a")));
    assert!(
        any.mirror.is_none(),
        "with_mirror must refuse on allow_any (I-4)"
    );
    assert!(!should_mirror(&any, "registry.npmjs.org", 443));
}

#[test]
fn rejects_ssrf_addresses() {
    // Every one of these must be denied.
    for s in [
        "127.0.0.1",
        "127.10.20.30",
        "10.0.0.5",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.169.254", // cloud metadata
        "169.254.0.1",
        "0.0.0.0",
        "100.64.0.1",   // CGNAT
        "100.127.0.1",  // CGNAT
        "192.0.0.1",    // IETF
        "192.0.2.1",    // doc TEST-NET-1
        "198.18.0.1",   // benchmarking
        "198.51.100.1", // doc TEST-NET-2
        "203.0.113.1",  // doc TEST-NET-3
        "192.88.99.1",  // 6to4 relay
        "240.0.0.1",    // reserved
        "255.255.255.255",
        "224.0.0.1", // multicast
        "::1",
        "::",
        "fe80::1",                // link-local
        "fc00::1",                // ULA
        "fd12:3456::1",           // ULA
        "ff02::1",                // multicast
        "2001:db8::1",            // documentation
        "2002:c0a8:0101::1",      // 6to4
        "::ffff:169.254.169.254", // v4-mapped metadata
        "::ffff:10.0.0.1",        // v4-mapped private
    ] {
        assert!(!ip_is_public(ip(s)), "{s} must be denied");
    }
}

#[test]
fn allows_real_public_addresses() {
    for s in [
        "1.1.1.1",
        "8.8.8.8",
        "140.82.112.3",         // github
        "151.101.0.1",          // fastly (crates/pypi CDN)
        "2606:4700:4700::1111", // cloudflare v6
        "2620:0:861:ed1a::1",   // public v6
    ] {
        assert!(ip_is_public(ip(s)), "{s} must be allowed");
    }
}

#[test]
fn host_allowlist_is_exact() {
    let al: Vec<String> = DEFAULT_ALLOWLIST.iter().map(|s| s.to_string()).collect();
    assert!(host_allowed("crates.io", &al));
    assert!(host_allowed("CRATES.IO", &al)); // case-insensitive
    assert!(host_allowed("crates.io.", &al)); // trailing dot
    assert!(host_allowed("static.crates.io", &al));
    assert!(host_allowed("registry.npmjs.org", &al));
    // The Rust dist server (app-pinned toolchains) — and only it, not the whole zone.
    assert!(host_allowed("static.rust-lang.org", &al));
    assert!(!host_allowed("rust-lang.org", &al));
    assert!(!host_allowed("forge.rust-lang.org", &al));
    // Spoofing / rebind hostnames must NOT pass.
    assert!(!host_allowed("crates.io.evil.com", &al));
    assert!(!host_allowed("evilcrates.io", &al));
    assert!(!host_allowed("notcrates.io", &al));
    assert!(!host_allowed("sub.crates.io", &al)); // exact only; not a known host
    assert!(!host_allowed("169.254.169.254", &al));
    assert!(!host_allowed("evil.com", &al));
}

#[test]
fn pick_safe_addr_skips_unsafe() {
    let addrs = vec![
        "10.0.0.1:443".parse().unwrap(),        // private — skip
        "169.254.169.254:443".parse().unwrap(), // metadata — skip
        "140.82.112.3:443".parse().unwrap(),    // public — take this
        "8.8.8.8:443".parse().unwrap(),
    ];
    let picked = pick_safe_addr(addrs).unwrap();
    assert_eq!(picked.ip(), ip("140.82.112.3"));

    // All-unsafe resolves to nothing (rebind attempt → denied).
    let unsafe_only: Vec<SocketAddr> = vec![
        "10.0.0.1:443".parse().unwrap(),
        "127.0.0.1:443".parse().unwrap(),
    ];
    assert!(pick_safe_addr(unsafe_only).is_none());
}

#[test]
fn authority_parsing() {
    assert_eq!(
        split_authority("crates.io:443", 80),
        Some(("crates.io".into(), 443))
    );
    assert_eq!(
        split_authority("crates.io", 443),
        Some(("crates.io".into(), 443))
    );
    assert_eq!(
        split_authority("[::1]:8443", 443),
        Some(("::1".into(), 8443))
    );
    assert_eq!(
        split_authority("[2606:4700::1111]", 443),
        Some(("2606:4700::1111".into(), 443))
    );
    assert_eq!(split_authority("", 443), None);

    assert_eq!(
        parse_absolute_http("http://pypi.org/simple/flask/"),
        Some(("pypi.org".into(), 80, "/simple/flask/".into()))
    );
    assert_eq!(
        parse_absolute_http("http://registry.npmjs.org:8080/x"),
        Some(("registry.npmjs.org".into(), 8080, "/x".into()))
    );
    assert!(parse_absolute_http("https://crates.io/").is_none()); // not plaintext-forward
    assert!(parse_absolute_http("ftp://x/").is_none());
}

#[tokio::test]
async fn resolve_pinned_denies_non_allowlisted_host_before_dns() {
    let cfg = EgressConfig::with_default_allowlist();
    // Not on the allowlist → denied without any DNS lookup.
    assert_eq!(
        resolve_pinned("evil.example.com", 443, &cfg).await,
        Err(Deny::HostNotAllowed)
    );
    assert_eq!(
        resolve_pinned("169.254.169.254", 443, &cfg).await,
        Err(Deny::HostNotAllowed)
    );
    // An allowed host on a non-fetch port (SSH/SMTP/...) is refused.
    assert_eq!(
        resolve_pinned("github.com", 22, &cfg).await,
        Err(Deny::HostNotAllowed)
    );
    assert_eq!(
        resolve_pinned("crates.io", 8080, &cfg).await,
        Err(Deny::HostNotAllowed)
    );
}

#[tokio::test]
async fn resolve_pinned_allow_any_bypasses_allowlist_but_not_ssrf() {
    let cfg = EgressConfig::allow_any_public();
    // Public-any mode: an off-allowlist host is NOT HostNotAllowed (it gets to
    // DNS — here it resolves to a private/link-local literal, so the SSRF pin
    // still rejects it). The point: the allowlist no longer denies, but the
    // SSRF address pin and port restriction still hold.
    assert_eq!(
        resolve_pinned("169.254.169.254", 443, &cfg).await,
        Err(Deny::NoSafeAddr),
        "metadata IP must be rejected by the SSRF pin even in public-any mode"
    );
    assert_eq!(
        resolve_pinned("10.0.0.1", 80, &cfg).await,
        Err(Deny::NoSafeAddr),
        "private IP must be rejected by the SSRF pin"
    );
    // Non-fetch ports are still refused regardless of mode.
    assert_eq!(
        resolve_pinned("example.com", 22, &cfg).await,
        Err(Deny::HostNotAllowed),
        "non-80/443 port refused even in public-any mode"
    );
    // A public IP literal on a fetch port is allowed (no allowlist gate).
    assert_eq!(
        resolve_pinned("93.184.216.34", 443, &cfg).await,
        Ok("93.184.216.34:443".parse().unwrap()),
        "a public address is reachable in public-any mode"
    );
}

/// Live end-to-end: drive a real client (curl) through the proxy. Ignored by
/// default (needs outbound internet). Run with `--ignored`.
#[tokio::test]
#[ignore = "needs outbound internet"]
async fn proxy_tunnels_allowlisted_and_denies_others() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve(
        listener,
        Arc::new(EgressConfig::with_default_allowlist()),
    ));
    let proxy = format!("http://127.0.0.1:{port}");

    async fn curl(proxy: &str, url: &str) -> std::process::Output {
        tokio::process::Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "20",
                "-x",
                proxy,
                "-o",
                "/dev/null",
                url,
            ])
            .output()
            .await
            .unwrap()
    }

    // Allowlisted host: the CONNECT tunnel establishes and TLS completes
    // (any HTTP status is a successful transfer for curl without -f).
    let ok = curl(&proxy, "https://crates.io/").await;
    assert!(
        ok.status.success(),
        "allowlisted fetch should tunnel: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // Off-allowlist host: the proxy 403s the CONNECT, so curl fails.
    let denied = curl(&proxy, "https://example.com/").await;
    assert!(
        !denied.status.success(),
        "off-allowlist host must be denied"
    );
    let err = String::from_utf8_lossy(&denied.stderr);
    assert!(
        err.contains("403"),
        "expected a 403 proxy denial, got: {err}"
    );

    // A would-be SSRF to the cloud-metadata IP over plaintext HTTP: the proxy
    // returns its OWN 403 (it never connects to 169.254.169.254). curl exits 0
    // because it got a response, so assert the status code is the proxy denial.
    let meta = tokio::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-x",
            &proxy,
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "http://169.254.169.254/latest/meta-data/",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&meta.stdout).trim(),
        "403",
        "metadata IP must get the proxy's 403, never be reached"
    );
}
