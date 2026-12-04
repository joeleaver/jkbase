//! What is specific to a `builder = "dockerfile"` build: its larger drive budget, the
//! toolchain it requires, its per-target layer cache in place of the per-language warm
//! cache (design §6), the boot hint that
//! steers the in-VM lifecycle, the Dockerfile path it is handed, and the per-lease
//! public-any egress grant its fetch runs under.
//!
//! A Dockerfile carries its own runtime and base image, so this path builds a single
//! self-contained image layer rather than a thin app layer over the shared stack.

use super::BuildDeps;
use super::net::BuildNet;
use super::targets::sanitize;
use super::warm_cache::{self, CacheRequest};
use anyhow::{Result, bail};
use std::path::Path;
use tracing::error;

/// Minimum scratch/output drive sizes for a `builder = "dockerfile"` build. A
/// Dockerfile build stores, on the scratch drive, the pulled base-image layers +
/// the container-storage overlay + the `buildah mount` merged rootfs + the erofs
/// blob — far more than a thin buildpack app layer — and the output blob is a full
/// self-contained image rootfs. The thin-buildpack defaults (≈4 GiB scratch /
/// 1 GiB output) SIGXFSZ-kill a `FROM node:20` + `npm ci` build opaquely, so
/// dockerfile builds get materially more room (the backing files are sparse, so an
/// unused budget costs little). Tunable upward via the BuildDeps defaults.
const DOCKERFILE_MIN_SCRATCH_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB
const DOCKERFILE_MIN_OUTPUT_BYTES: u64 = 6 * 1024 * 1024 * 1024; // 6 GiB

/// The (scratch, output) drive sizes for a build VM. Dockerfile builds need a much bigger
/// budget (base layers + container overlay + merged mount + image blob) than a thin buildpack
/// layer, so they are raised to at least the `DOCKERFILE_MIN_*` floors.
pub(super) fn drive_sizes(deps: &BuildDeps, is_dockerfile: bool) -> (u64, u64) {
    if is_dockerfile {
        (
            deps.scratch_size_bytes.max(DOCKERFILE_MIN_SCRATCH_BYTES),
            deps.output_size_bytes.max(DOCKERFILE_MIN_OUTPUT_BYTES),
        )
    } else {
        (deps.scratch_size_bytes, deps.output_size_bytes)
    }
}

/// A `builder = "dockerfile"` build MUST resolve to the real dockerfile toolchain
/// (buildah &c.). `select_toolchain` falls back through `<kind>.ext4`/`default.ext4`
/// when `dockerfile.ext4` is absent — but a busybox passthrough can't build a
/// Dockerfile, and (critically) we must NOT hand that fallback VM the public-any
/// (:3129) egress grant keyed on the raw builder flag: that would arm broad egress
/// for a build the operator never provisioned the feature for. Fail clearly here so
/// `is_dockerfile` past this point implies the dockerfile toolchain actually ran.
pub(super) fn ensure_toolchain(toolchain: &Path, toolchain_dir: &Path) -> Result<()> {
    let resolved_dockerfile =
        toolchain.file_name().and_then(|s| s.to_str()) == Some("dockerfile.ext4");
    if !resolved_dockerfile {
        bail!(
            "builder = \"dockerfile\" requires the dockerfile build toolchain \
             (dockerfile.ext4), which is not provisioned in {}",
            toolchain_dir.display()
        );
    }
    Ok(())
}

/// The key of the per-`(project,language)` warm cache this build attaches, if any. Skipped for
/// dockerfile builds (they take a per-target layer cache instead, [`cache_request`]) and when no
/// language resolves pre-boot (can't pick the per-language image — the guest's tmpfs `/cache`
/// fallback covers that case). A language that would read as a layer-cache key (`df-…`, the
/// tenant's own `language` string) gets none, so the two kinds never share a lock or a name.
pub(super) fn warm_cache_language(
    is_dockerfile: bool,
    toolchain_lang: Option<&str>,
) -> Option<String> {
    (!is_dockerfile)
        .then_some(toolchain_lang)
        .flatten()
        .map(sanitize)
        .filter(|l| !l.is_empty() && !l.starts_with(warm_cache::layer::LAYER_KEY_PREFIX))
}

/// The layer-cache key of the Dockerfile target tagged `tag`: one image per (project, target),
/// so two Dockerfile targets neither serialize on the cache lock nor evict each other (§6.1).
pub(super) fn layer_cache_key(tag: &str) -> String {
    format!("{}{tag}", warm_cache::layer::LAYER_KEY_PREFIX)
}

/// The logical size of the cache image a target's build may attach: a Dockerfile target's layer
/// cache, any other target its language's warm cache (`language_cache_bytes`, the configured
/// size). [`cache_request`] creates images at this size and `warm_cache::attach` drops any
/// longer one, so it bounds every attached cache — what `job_need` sets aside for it (twice:
/// the image and its seal-time capture).
pub(super) fn cache_bytes(language_cache_bytes: u64, is_dockerfile: bool) -> u64 {
    if is_dockerfile {
        warm_cache::layer::DOCKERFILE_CACHE_BYTES
    } else {
        language_cache_bytes
    }
}

/// What a target build asks of the cache drive: a Dockerfile target its layer cache (16 GiB,
/// captured at the seal, held to the layer rules against `toolchain_digest`), any other target
/// its language's warm cache (`language_cache_bytes`), or nothing. `reset` is `--no-cache`.
///
/// A layer cache requires `seal_captured` (the toolchain's capture mode): kept live, it would
/// keep what the build's offline `RUN` steps wrote, for the next build's network-up fetch to run
/// (§6.1, N3). A Dockerfile target whose toolchain isn't seal-captured gets no cache at all.
pub(super) fn cache_request(
    language_cache_bytes: u64,
    is_dockerfile: bool,
    tag: &str,
    toolchain_lang: Option<&str>,
    seal_captured: bool,
    toolchain_digest: Option<&str>,
    reset: bool,
) -> Option<CacheRequest> {
    if is_dockerfile {
        if !seal_captured {
            error!(
                target_tag = tag,
                "a Dockerfile toolchain that isn't seal-captured; no layer cache"
            );
            return None;
        }
        return Some(CacheRequest {
            key: layer_cache_key(tag),
            seal_captured,
            size_bytes: cache_bytes(language_cache_bytes, true),
            layer: Some(warm_cache::layer::LayerPolicy {
                toolchain_digest: toolchain_digest.map(str::to_string),
            }),
            reset,
        });
    }
    warm_cache_language(false, toolchain_lang).map(|key| CacheRequest {
        key,
        seal_captured,
        size_bytes: cache_bytes(language_cache_bytes, false),
        layer: None,
        reset,
    })
}

/// The `builder` hint handed to the in-VM lifecycle: a dockerfile build is steered by
/// `jkbase.builder`, not by `jkbase.lang`.
pub(super) fn builder_hint(is_dockerfile: bool) -> Option<String> {
    is_dockerfile.then(|| "dockerfile".to_string())
}

/// What to tell a tenant whose build ran out of disk (SIGXFSZ): a dockerfile build should
/// trim its image; a buildpack build can move to the much larger dockerfile budget.
pub(super) fn disk_budget_hint(is_dockerfile: bool) -> &'static str {
    if is_dockerfile {
        " — the image or its intermediate layers are too large; trim the build (fewer/smaller layers, multi-stage, prune caches)"
    } else {
        " — try `builder = \"dockerfile\"` (a much larger build budget) or trim dependencies"
    }
}

/// The per-lease public-any egress grant. Dockerfile builds fetch base images and arbitrary
/// `RUN` downloads, so they get the public-any proxy (allowlist bypassed, SSRF pin retained) —
/// reachable only by the one guest IP a dockerfile lease was granted (see
/// [`BuildNet::acquire`]), never by every build VM on the bridge, and only until the lease
/// ends — at the seal, or the VM's exit if it never seals ([`super::lease::SharedLease`]).
impl BuildNet {
    /// The egress proxy URL to hand a build VM. Dockerfile builds get the public-any
    /// proxy (when configured); everything else gets the narrow allowlist proxy.
    pub fn proxy_url_for(&self, is_dockerfile: bool) -> String {
        match (is_dockerfile, self.proxy_any_port) {
            (true, Some(port)) => format!("http://{}:{}", self.gateway, port),
            _ => self.proxy_url(),
        }
    }

    /// The JKBUILD rule spec (sans verb) granting ONE guest IP reach to the
    /// public-any (dockerfile) egress proxy port. Kept exact so the `-I` (install)
    /// and `-D` (revoke) forms match the same rule.
    pub(super) fn any_egress_rule(&self, guest_ip: &str, any_port: u16) -> Vec<String> {
        vec![
            "-s".into(),
            guest_ip.to_string(),
            "-p".into(),
            "tcp".into(),
            "-d".into(),
            self.gateway.clone(),
            "--dport".into(),
            any_port.to_string(),
            "-j".into(),
            "ACCEPT".into(),
        ]
    }

    /// Remove EVERY JKBUILD rule granting `guest_ip` the public-any port (there may
    /// be a stale one from a crashed lease on the same, since-reused slot).
    /// Idempotent: loops until `iptables -D` reports no matching rule. `-w` makes the
    /// "no match" verdict trustworthy — without it, losing the xtables lock to a
    /// concurrent edit returns the same nonzero exit as "rule absent", which would
    /// silently leave a stale grant installed (a fail-open in the revoke path). Call
    /// under `fw_lock` so this process's own edits never contend.
    pub(super) async fn clear_any_egress(&self, guest_ip: &str, any_port: u16) {
        let spec = self.any_egress_rule(guest_ip, any_port);
        for _ in 0..64 {
            let mut args = vec!["-w".to_string(), "-D".to_string(), "JKBUILD".to_string()];
            args.extend(spec.iter().cloned());
            if !self.host.run("iptables", args).await {
                break;
            }
        }
    }

    /// Grant ONE dockerfile-build guest IP reach to the public-any proxy. Inserted
    /// at the top of JKBUILD so it precedes the chain's terminal DROP. `-w` waits for
    /// the xtables lock instead of failing the build on contention. Call under
    /// `fw_lock`.
    pub(super) async fn install_any_egress(&self, guest_ip: &str, any_port: u16) -> Result<()> {
        let mut args = vec![
            "-w".to_string(),
            "-I".to_string(),
            "JKBUILD".to_string(),
            "1".to_string(),
        ];
        args.extend(self.any_egress_rule(guest_ip, any_port));
        if !self.host.run("iptables", args).await {
            bail!("iptables -I JKBUILD (per-lease public-any egress) failed for {guest_ip}");
        }
        Ok(())
    }
}

/// The Dockerfile path RELATIVE to the build VM's `/src` (which is mounted from the
/// server's `source_dir`). `dockerfile_path` is relative to the project root, so we
/// strip the `source_dir` prefix. Both are normalised (leading `./` removed). When
/// the Dockerfile isn't under `source_dir` (a misconfig), the path is returned
/// unchanged and the in-VM buildpack surfaces a clear "Dockerfile not found" error.
pub(super) fn dockerfile_relpath(dockerfile_path: &str, source_dir: &str) -> String {
    let df = dockerfile_path.trim_start_matches("./");
    let sd = source_dir.trim_start_matches("./").trim_end_matches('/');
    if sd.is_empty() || sd == "." {
        return df.to_string();
    }
    df.strip_prefix(sd)
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or(df)
        .to_string()
}
