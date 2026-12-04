//! The build egress proxies: the narrow default-deny proxy (optionally with the package
//! mirror) and the public-any proxy for dockerfile builds.

use super::builds::PublicAnyProxy;
use crate::cli::Args;
use crate::egress_peers::PeerRegistry;
use crate::{build_ca, egress, mirror};
use std::path::Path;
use std::sync::Arc;
use tracing::info;

/// Which build egress proxies this server runs, decided from its flags and build pool alone.
#[derive(Debug, PartialEq)]
struct EgressPlan<L> {
    /// Where the narrow (default-deny + SSRF-pinned) proxy binds, if it runs at all.
    narrow_addr: Option<String>,
    /// The bound public-any (:3129) listener to serve, if any.
    public_any: Option<L>,
}

/// With --build-net the narrow proxy binds on the build gateway (where the firewall lets the
/// build VMs reach it); otherwise on an explicit --egress-addr. With --build-net but NO pool,
/// build networking was refused at boot (`BuildNetwork::Refused`): no proxy at all — neither
/// on the gateway nor falling back to --egress-addr, since an ungated proxy would serve any
/// peer. The public-any proxy runs only beside a narrow one and only for a pool's leased peers.
/// Generic over the listener so the decision is testable without binding.
fn plan_egress<L>(
    build_net: bool,
    has_pool: bool,
    build_gateway: &str,
    build_proxy_port: u16,
    egress_addr: Option<&str>,
    public_any: Option<L>,
) -> EgressPlan<L> {
    let narrow_addr = if build_net {
        has_pool.then(|| format!("{build_gateway}:{build_proxy_port}"))
    } else {
        egress_addr.map(str::to_string)
    };
    let public_any = public_any.filter(|_| has_pool && narrow_addr.is_some());
    EgressPlan {
        narrow_addr,
        public_any,
    }
}

pub(crate) fn spawn_egress_proxies(
    args: &Args,
    data_dir: &Path,
    public_any_proxy: Option<PublicAnyProxy>,
    build_peers: Option<Arc<PeerRegistry>>,
) {
    // With --build-net both proxies serve only the build pool's leased peers, and reset a
    // peer's connections when its lease ends (egress_peers). Without it there is no pool.
    let gate = |cfg: egress::EgressConfig| match &build_peers {
        Some(peers) => cfg.with_peers(Arc::clone(peers)),
        None => cfg,
    };
    let plan = plan_egress(
        args.build_net,
        build_peers.is_some(),
        &args.build_gateway,
        args.build_proxy_port,
        args.egress_addr.as_deref(),
        public_any_proxy,
    );
    if let Some(egress_addr) = plan.narrow_addr {
        // Optionally attach the cross-tenant package mirror to the NARROW proxy only.
        // Dormant unless --build-mirror; the public-any proxy below always stays
        // mirror-less (I-4). On any init failure we log and fall back to blind tunnels
        // rather than breaking builds.
        let mirror = if args.build_mirror {
            let ca_dir = data_dir.join("build-ca");
            match build_ca::BuildCa::load_or_generate(&ca_dir) {
                Ok(ca) => {
                    let fp = ca.fingerprint();
                    // A freshly generated CA means the operator skipped the
                    // gen-build-ca + rebake step: the build toolchains do NOT trust this
                    // CA, so every MITM'd registry handshake will fail. Warn loudly (we
                    // still proceed dormant-safe: builds fall back to the real registry
                    // cert path only if NOT mirrored — but mirrored hosts will break).
                    if ca.generated {
                        tracing::warn!(
                            ca_dir = %ca_dir.display(), fingerprint = %fp,
                            "build mirror enabled but a NEW CA was generated — toolchains must be \
                             rebaked to trust it (run `jkbase-server gen-build-ca` then rebake), \
                             else registry TLS will fail"
                        );
                    }
                    match mirror::MirrorTls::new(
                        data_dir,
                        Arc::new(build_ca::CertSigner::new(ca)),
                        args.build_mirror_max_bytes,
                    ) {
                        Ok(m) => {
                            info!(ca_dir = %ca_dir.display(), fingerprint = %fp,
                                "build package mirror enabled (narrow proxy)");
                            Some(m)
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "failed to init build mirror; serving blind tunnels");
                            None
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to load build CA; serving blind tunnels");
                    None
                }
            }
        } else {
            None
        };
        let cfg = Arc::new(gate(
            egress::EgressConfig::with_default_allowlist().with_mirror(mirror),
        ));
        tokio::spawn(async move {
            match tokio::net::TcpListener::bind(&egress_addr).await {
                Ok(listener) => {
                    info!(addr = %egress_addr, "egress proxy starting");
                    egress::serve(listener, cfg).await;
                }
                Err(e) => {
                    tracing::error!(error = %e, addr = %egress_addr, "failed to bind egress proxy")
                }
            }
        });
        // The SECOND proxy — public-any (allowlist bypassed, SSRF pin retained) — for
        // dockerfile builds. Already bound above (bind-before-arm); just serve it.
        if let Some((_, any_addr, listener)) = plan.public_any {
            let any_cfg = Arc::new(gate(egress::EgressConfig::allow_any_public()));
            tokio::spawn(async move {
                info!(addr = %any_addr, "public-any egress proxy starting (dockerfile builds)");
                egress::serve(listener, any_cfg).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GW: &str = "172.31.0.1";

    #[test]
    fn build_net_with_a_pool_runs_both_proxies_on_the_gateway() {
        let plan = plan_egress(true, true, GW, 3128, Some("0.0.0.0:3128"), Some("any"));
        assert_eq!(plan.narrow_addr.as_deref(), Some("172.31.0.1:3128"));
        assert_eq!(plan.public_any, Some("any"));
    }

    /// Build networking refused at boot: no proxy at all, and no fallback to --egress-addr.
    #[test]
    fn build_net_without_a_pool_runs_no_proxy() {
        let plan = plan_egress(true, false, GW, 3128, Some("0.0.0.0:3128"), Some("any"));
        assert_eq!(
            plan,
            EgressPlan {
                narrow_addr: None,
                public_any: None
            }
        );
    }

    #[test]
    fn without_build_net_only_an_explicit_egress_addr_runs_the_narrow_proxy() {
        let plan = plan_egress(false, false, GW, 3128, Some("127.0.0.1:3128"), Some("any"));
        assert_eq!(plan.narrow_addr.as_deref(), Some("127.0.0.1:3128"));
        assert_eq!(
            plan.public_any, None,
            "public-any serves only a pool's leased peers"
        );
        let plan = plan_egress::<&str>(false, false, GW, 3128, None, None);
        assert_eq!(plan.narrow_addr, None);
    }
}
