//! Default-deny **egress proxy** for build VMs (design §9; threat-model P0-1).
//!
//! A build VM runs attacker-controlled code and may only reach the network
//! through this host-side forward proxy, which is itself the SSRF/exfil chokepoint
//! and so must be conservative. Two **independent, both-required** checks gate
//! every connection:
//!
//! 1. **Hostname allowlist** — only the curated registry/git hosts
//!    ([`DEFAULT_ALLOWLIST`]); exact match, never a tenant-supplied host.
//! 2. **Safe destination IP** — the proxy resolves the hostname *itself* and
//!    pins egress to a resolved **public** IP, rejecting RFC1918/loopback/
//!    link-local/cloud-metadata/CGNAT/etc. ([`ip_is_public`]). Resolving here
//!    (not in the guest) and connecting to the pinned IP defeats DNS-rebind/
//!    TOCTOU, and re-checking on *every* request/CONNECT defeats off-allowlist
//!    redirects (each hop the client follows is a fresh, independently-gated
//!    request through the proxy).
//!
//! This file is the allowlist + SSRF layer. On top of it, an optional TLS-terminating
//! caching **mirror** ([`crate::mirror`]) is attached to the narrow proxy only: for a
//! CONNECT to a package-registry host (and only those — [`host_is_mirrorable`]) the
//! proxy MITMs the connection to serve cross-tenant-deduped, content-verified
//! artifacts. Every other CONNECT — git-over-https, the dockerfile allow-any proxy,
//! anything else — stays a blind tunnel. The SSRF allowlist+pin gate runs FIRST,
//! unchanged, and the pinned address is the one the mirror dials (no re-resolve).

pub mod build_ca;
pub mod mirror;
pub mod peers;

use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::build_ca::host_is_mirrorable;
use crate::mirror::MirrorTls;
use crate::peers::PeerRegistry;

/// Max concurrent egress connections. Bounds task/FD use so a hostile build VM
/// can't slowloris the shared server process to FD exhaustion.
const MAX_CONNS: usize = 256;
/// A client must send its request head within this window (anti-slowloris).
const HEAD_TIMEOUT: Duration = Duration::from_secs(20);
/// Hard ceiling on a single connection's total lifetime, so a killed guest whose
/// socket never FINs can't pin a task/FD indefinitely.
const CONN_TIMEOUT: Duration = Duration::from_secs(600);

/// Curated egress allowlist: the dependency registries + git hosts a build may
/// fetch from, plus their known content-download hosts. Exact-match only.
pub const DEFAULT_ALLOWLIST: &[&str] = &[
    // Rust
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    // The official Rust dist server: the rust + trunk buildpacks install an app's own
    // `rust-toolchain.toml` pin via rustup in the fetch phase (jkbuild rust_toolchain.rs).
    // Blind-tunnelled (not mirrored): rustup checks the real cert and sha256-verifies each
    // component against the channel manifest.
    "static.rust-lang.org",
    // Node
    "registry.npmjs.org",
    // Python
    "pypi.org",
    "files.pythonhosted.org",
    // Go: the module proxy + checksum DB the toolchain uses by default (GOPROXY +
    // GOSUMDB). The buildpack pins GOSUMDB=sum.golang.org and leaves GOPROXY at its
    // default for the fetch, forcing GOPROXY=off only for the offline compile.
    "proxy.golang.org",
    "sum.golang.org",
    // Git deps
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    // GitHub's current release-asset CDN (release downloads redirect here from
    // github.com/<o>/<r>/releases/download/...). Needed by the trunk buildpack, whose
    // `trunk build` downloads the version-matched `wasm-bindgen` release binary; the
    // older `objects.githubusercontent.com` host no longer serves these.
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
    "gitlab.com",
];

/// Why an egress connection was refused (for logging; the client sees a 403/502).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deny {
    /// Hostname not on the allowlist.
    HostNotAllowed,
    /// DNS resolution failed.
    ResolveFailed,
    /// The host resolved only to non-public (SSRF) addresses.
    NoSafeAddr,
}

// Public-IP / allowlist SSRF logic is the SINGLE source of truth in jkbase-common, so this
// build egress proxy and the function-runtime egress gate (jkbase-agent) apply byte-identical
// classification (P0-EGRESS-SHAREDLOGIC). Re-exported so existing call sites (incl.
// mirror.rs's `crate::pick_safe_addr`) are unchanged.
pub use jkbase_common::egress::{host_allowed, pick_safe_addr};

/// Configuration for the egress proxy: the host allowlist and its mode.
pub struct EgressConfig {
    pub allowlist: Vec<String>,
    /// When true, bypass the hostname ALLOWLIST — any PUBLIC host on port 80/443
    /// is reachable. Used ONLY for the dedicated `builder = "dockerfile"` proxy,
    /// whose VMs run arbitrary `FROM`/`RUN` that need broad egress. The SSRF pin
    /// is NOT bypassed: `ip_is_public`/`pick_safe_addr` still reject private/
    /// metadata/link-local on every hop, the port stays 80/443-only, and the
    /// per-VM firewall still pins each VM to exactly this one proxy. The control
    /// plane's protection is the sealed VM + SSRF pin + firewall — never the
    /// allowlist — so widening to public-any does not weaken control-plane
    /// isolation, only the set of *public* hosts a sandboxed VM may reach.
    pub allow_any: bool,
    /// When set, CONNECTs to package-registry hosts ([`host_is_mirrorable`]) on 443
    /// are TLS-terminated and served from the shared content cache. ALWAYS `None` in
    /// `allow_any` mode — the dockerfile proxy never MITMs (invariant I-4). Everything
    /// not mirrorable stays a blind tunnel regardless.
    pub mirror: Option<Arc<MirrorTls>>,
    /// The build-network peers this proxy serves ([`PeerRegistry`]). Set whenever the proxy
    /// fronts a `BuildNet`: only a peer holding a lease is served, and its connections are
    /// reset when the lease ends, so none survives into the slot's next (other-tenant)
    /// holder. `None` only for a proxy with no slot pool behind it (`--egress-addr`).
    pub peers: Option<Arc<PeerRegistry>>,
}

impl EgressConfig {
    pub fn with_default_allowlist() -> Self {
        Self {
            allowlist: DEFAULT_ALLOWLIST.iter().map(|s| s.to_string()).collect(),
            allow_any: false,
            mirror: None,
            peers: None,
        }
    }

    /// Public-any mode for the dockerfile-build proxy (allowlist bypassed, SSRF
    /// pin retained). See [`EgressConfig::allow_any`].
    pub fn allow_any_public() -> Self {
        Self {
            allowlist: Vec::new(),
            allow_any: true,
            mirror: None,
            peers: None,
        }
    }

    /// Attach the package mirror (narrow proxy only). REFUSES to attach in allow_any
    /// mode (I-4): the dockerfile public-any proxy must never be able to TLS-terminate,
    /// so we drop the mirror here rather than rely solely on the `should_mirror` runtime
    /// gate — a defense-in-depth invariant that survives future refactors.
    pub fn with_mirror(mut self, mirror: Option<Arc<MirrorTls>>) -> Self {
        if self.allow_any && mirror.is_some() {
            tracing::error!("refusing to attach a mirror to an allow_any egress config (I-4)");
            self.mirror = None;
        } else {
            self.mirror = mirror;
        }
        self
    }

    /// Serve only the leased peers of `peers` (see [`EgressConfig::peers`]).
    pub fn with_peers(mut self, peers: Arc<PeerRegistry>) -> Self {
        self.peers = Some(peers);
        self
    }
}

/// Allowlist the host (unless in public-any mode), resolve it *here*, and pin to a
/// safe public address. Returns the address to connect to, or a [`Deny`] reason.
async fn resolve_pinned(host: &str, port: u16, cfg: &EgressConfig) -> Result<SocketAddr, Deny> {
    // The allowlist is the ONLY thing public-any mode bypasses; everything below
    // (port restriction + SSRF address pin) applies unconditionally.
    if !cfg.allow_any && !host_allowed(host, &cfg.allowlist) {
        return Err(Deny::HostNotAllowed);
    }
    // Only the fetch protocols — never relay to SSH/SMTP/etc. on an allowed host.
    if port != 80 && port != 443 {
        return Err(Deny::HostNotAllowed);
    }
    // lookup_host handles both names and IP-literals; either way the result is
    // re-checked by pick_safe_addr, so an IP-literal host that somehow passed the
    // allowlist still can't reach a private/metadata address.
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| Deny::ResolveFailed)?;
    pick_safe_addr(addrs).ok_or(Deny::NoSafeAddr)
}

/// Whether a CONNECT should be TLS-terminated by the mirror rather than blind-tunneled.
/// The single source of truth for the MITM gate: a mirror must be attached, the proxy
/// must NOT be in allow_any mode (I-4), the port must be 443, and the host must be a
/// known package registry ([`host_is_mirrorable`]). Pure so it can be unit-tested.
fn should_mirror(cfg: &EgressConfig, host: &str, port: u16) -> bool {
    cfg.mirror.is_some() && !cfg.allow_any && port == 443 && host_is_mirrorable(host)
}

/// Serve the egress proxy on `listener` until the task is dropped. Each accepted
/// connection is handled independently.
pub async fn serve(listener: TcpListener, cfg: Arc<EgressConfig>) {
    // I-4 invariant: a TLS-terminating mirror is never armed on an allow_any proxy.
    debug_assert!(
        !(cfg.allow_any && cfg.mirror.is_some()),
        "I-4 violated: mirror attached to an allow_any egress config"
    );
    info!(
        allowlist = cfg.allowlist.len(),
        allow_any = cfg.allow_any,
        "egress proxy listening"
    );
    let sem = Arc::new(Semaphore::new(MAX_CONNS));
    let mut errors = jkbase_proxy::accept::AcceptErrors::new("egress proxy");
    loop {
        let (client, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                errors.failed(&e).await;
                continue;
            }
        };
        // Non-blocking cap: drop excess connections immediately rather than
        // queueing (which would just move the exhaustion to the accept backlog).
        let permit = match sem.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                debug!(%peer, "egress connection cap reached; dropping");
                drop(client);
                continue;
            }
        };
        // A build-network proxy serves only a peer holding a lease (refused before any
        // byte is read), and ties the connection to that lease.
        let admitted = match &cfg.peers {
            Some(peers) => match peers.admit(&client) {
                Some(a) => Some(a),
                None => {
                    debug!(%peer, "egress peer holds no build-network lease; refusing");
                    continue;
                }
            },
            None => None,
        };
        let cfg = cfg.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let conn = async move {
                match tokio::time::timeout(CONN_TIMEOUT, handle_conn(client, cfg)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => debug!(%peer, error = %e, "egress connection ended"),
                    Err(_) => debug!(%peer, "egress connection exceeded lifetime cap"),
                }
            };
            match admitted {
                Some(admitted) => admitted.run(conn).await,
                None => conn.await,
            }
        });
    }
}

const MAX_HEAD_BYTES: usize = 16 * 1024;

/// Read the request head (up to the blank line) without consuming any body
/// bytes that follow. Bounded by [`MAX_HEAD_BYTES`].
async fn read_head(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD_BYTES {
            anyhow::bail!("request head exceeded {MAX_HEAD_BYTES} bytes");
        }
    }
    Ok(buf)
}

async fn deny_response(stream: &mut TcpStream, code: u16, reason: &str) -> Result<()> {
    let body = format!("egress denied: {reason}");
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    let _ = stream.flush().await;
    Ok(())
}

fn deny_code(d: Deny) -> (u16, &'static str) {
    match d {
        Deny::HostNotAllowed => (403, "Forbidden"),
        Deny::ResolveFailed => (502, "Bad Gateway"),
        Deny::NoSafeAddr => (403, "Forbidden"),
    }
}

async fn handle_conn(mut client: TcpStream, cfg: Arc<EgressConfig>) -> Result<()> {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(r) => r?,
        Err(_) => anyhow::bail!("request head not received within {HEAD_TIMEOUT:?}"),
    };
    let head_str = String::from_utf8_lossy(&head);
    let request_line = head_str.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method.eq_ignore_ascii_case("CONNECT") {
        // HTTPS tunnel: target is "host:port".
        let (host, port) = match split_authority(target, 443) {
            Some(hp) => hp,
            None => {
                deny_response(&mut client, 400, "Bad Request").await?;
                return Ok(());
            }
        };
        match resolve_pinned(&host, port, &cfg).await {
            Ok(addr) => {
                // MITM only for package registries on the narrow proxy (I-4). The SSRF
                // gate above already vetted+pinned `addr`; the mirror dials exactly it
                // (no re-resolve, I-5). Everything else is a blind tunnel.
                if should_mirror(&cfg, &host, port) {
                    let mirror = cfg
                        .mirror
                        .clone()
                        .expect("should_mirror() guarantees mirror is present");
                    client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await?;
                    info!(%host, %addr, "egress CONNECT mirror-MITM");
                    mirror.handle_mitm(client, host, addr).await;
                    return Ok(());
                }
                let mut upstream = TcpStream::connect(addr).await?;
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                info!(%host, %addr, "egress CONNECT tunnel");
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
            Err(d) => {
                warn!(%host, ?d, "egress CONNECT denied");
                let (code, reason) = deny_code(d);
                deny_response(&mut client, code, reason).await?;
            }
        }
        return Ok(());
    }

    // Plaintext HTTP forward proxy: target is an absolute-form URI.
    let Some((host, port, path)) = parse_absolute_http(target) else {
        deny_response(&mut client, 400, "Bad Request").await?;
        return Ok(());
    };
    match resolve_pinned(&host, port, &cfg).await {
        Ok(addr) => {
            let mut upstream = TcpStream::connect(addr).await?;
            // Rewrite request-line to origin-form and forward the (rewritten) head.
            let rewritten = head_str.replacen(target, &path, 1);
            upstream.write_all(rewritten.as_bytes()).await?;
            info!(%host, %addr, "egress HTTP forward");
            // Stream request body + response; the client re-requests each redirect
            // through the proxy, so every hop is independently re-gated.
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
        Err(d) => {
            warn!(%host, ?d, "egress HTTP denied");
            let (code, reason) = deny_code(d);
            deny_response(&mut client, code, reason).await?;
        }
    }
    Ok(())
}

/// Split `host:port` (or bare `host`) into `(host, port)`, defaulting the port.
/// Handles bracketed IPv6 literals (`[::1]:443`).
fn split_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        // [ipv6]:port
        let (host, after) = rest.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => {
            let port = p.parse().ok()?;
            Some((h.to_string(), port))
        }
        _ => Some((authority.to_string(), default_port)),
    }
}

/// Parse an absolute-form HTTP request target (`http://host[:port]/path`) into
/// `(host, port, origin-form-path)`. Returns `None` for non-http schemes.
fn parse_absolute_http(target: &str) -> Option<(String, u16, String)> {
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = split_authority(authority, 80)?;
    Some((host, port, path.to_string()))
}

#[cfg(test)]
mod tests;
