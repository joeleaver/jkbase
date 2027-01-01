//! Command-line surface of `jkbase-server`: the run-time [`Args`], their up-front validation,
//! and the host facts resolved from them (host id, guest kernel).

use crate::secret_file::{EnvSecrets, Secret, resolve};
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use tracing::warn;

/// The smallest `--build-disk-floor-gib` accepted: room for one deploy's unreserved staging
/// (a 2 GiB upload, its unpacked tree) plus the control store and logs, so no setting can
/// hand build VMs the disk those writes need.
pub(crate) const MIN_BUILD_DISK_FLOOR_GIB: u64 = 4;

/// The secrets the environment may still carry (`main` takes them out of it before any thread
/// exists). Kept so an upgrade alone breaks nothing; the `_FILE` form is the one to use.
pub(crate) const SECRET_ENV: &[&str] = &[CLOUDFLARE_TOKEN, TSIG_SECRET, ADMIN_TOKEN];
const CLOUDFLARE_TOKEN: &str = "CLOUDFLARE_API_TOKEN";
const TSIG_SECRET: &str = "RFC2136_TSIG_SECRET";
const ADMIN_TOKEN: &str = "JKBASE_ADMIN_TOKEN";

#[derive(Parser)]
#[command(name = "jkbase-server", about = "jkbase platform server")]
pub(crate) struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    pub(crate) data_dir: PathBuf,

    #[arg(long)]
    pub(crate) fc_dir: PathBuf,

    #[arg(long)]
    pub(crate) agent_bin: PathBuf,

    #[arg(long, default_value = "9090")]
    pub(crate) api_port: u16,

    /// Local port for the tenant S3 object-store service. Bound on 127.0.0.1 and
    /// reached only via the proxy's `storage.{domain}` reserved-host branch.
    #[arg(long, default_value = "9091")]
    pub(crate) storage_port: u16,

    /// Local port for the jkbase-Auth issuer service (P3). Bound on 127.0.0.1 and
    /// reached only via the proxy's `auth.{domain}` reserved-host branch.
    #[arg(long, default_value = "9092")]
    pub(crate) auth_port: u16,

    #[arg(long, default_value = "8080")]
    pub(crate) proxy_port: u16,

    #[arg(long, default_value = "jkbase.app")]
    pub(crate) domain: String,

    #[arg(long)]
    pub(crate) tls: bool,

    #[arg(long, default_value = "443")]
    pub(crate) https_port: u16,

    /// ACME DNS-01 provider for the wildcard cert: "cloudflare" (default) or "rfc2136".
    #[arg(long, env = "ACME_DNS_PROVIDER", default_value = "cloudflare")]
    pub(crate) acme_dns_provider: String,

    // --- Cloudflare provider (ACME_DNS_PROVIDER=cloudflare) ---
    /// Cloudflare API token, as a value: every local user can read it in `ps`. Hidden, kept for
    /// setups that have it.
    #[arg(long, hide = true)]
    pub(crate) cloudflare_token: Option<Secret>,

    /// File holding the Cloudflare API token, alone on one line: a regular file owned by root
    /// (or this server's user), mode 0600. Not together with `CLOUDFLARE_API_TOKEN`.
    #[arg(long, env = "CLOUDFLARE_API_TOKEN_FILE")]
    pub(crate) cloudflare_token_file: Option<PathBuf>,

    #[arg(long, env = "CLOUDFLARE_ZONE_ID")]
    pub(crate) cloudflare_zone_id: Option<String>,

    #[arg(long, env = "ACME_EMAIL")]
    pub(crate) acme_email: Option<String>,

    // --- RFC2136 provider (ACME_DNS_PROVIDER=rfc2136): dynamic DNS UPDATE + TSIG ---
    /// Authoritative nameserver to send dynamic updates to, as host:port.
    #[arg(long, env = "RFC2136_NAMESERVER")]
    pub(crate) rfc2136_nameserver: Option<String>,

    /// Zone origin to update; defaults to --domain.
    #[arg(long, env = "RFC2136_ZONE")]
    pub(crate) rfc2136_zone: Option<String>,

    /// TSIG key name (must match the server's key).
    #[arg(long, env = "RFC2136_TSIG_NAME")]
    pub(crate) rfc2136_tsig_name: Option<String>,

    /// TSIG shared secret, as a value: see `cloudflare_token`.
    #[arg(long, hide = true)]
    pub(crate) rfc2136_tsig_secret: Option<Secret>,

    /// File holding the TSIG shared secret, base64-encoded (as in a BIND key file). Same rules
    /// as `--cloudflare-token-file`. Not together with `RFC2136_TSIG_SECRET`.
    #[arg(long, env = "RFC2136_TSIG_SECRET_FILE")]
    pub(crate) rfc2136_tsig_secret_file: Option<PathBuf>,

    /// TSIG algorithm: hmac-sha256 (default) | hmac-sha384 | hmac-sha512.
    #[arg(long, env = "RFC2136_TSIG_ALGORITHM", default_value = "hmac-sha256")]
    pub(crate) rfc2136_tsig_algorithm: String,

    /// Zone under --domain holding the DNS-01 TXT answers for tenant wildcard domains
    /// (their `_acme-challenge.<base>` CNAMEs to `<random>.<this zone>`). Must be
    /// writable by the ACME DNS-01 backend. Defaults to `_acme-delegation.<domain>`.
    #[arg(long, env = "ACME_DELEGATION_ZONE")]
    pub(crate) acme_delegation_zone: Option<String>,

    /// Max wildcard domains (any status) per tenant. Each is an ACME order stream on the
    /// shared platform account, so keep this small.
    #[arg(long, env = "MAX_WILDCARD_DOMAINS_PER_TENANT", default_value = "20")]
    pub(crate) max_wildcard_domains_per_tenant: usize,

    /// Global cap on TENANT-initiated ACME orders (custom + wildcard certs, all tenants)
    /// per 3 hours. Keep it well under the CA's per-account order limit (Let's Encrypt:
    /// 300 / 3 h): the remainder is reserved for the platform's own certs.
    #[arg(long, env = "TENANT_ACME_ORDERS_PER_3H", default_value = "60")]
    pub(crate) tenant_acme_orders_per_3h: u32,

    /// Per-tenant ACME order budget per 24 hours (persisted; survives domain removal,
    /// re-add and restart). Over it, the tenant's certs report `tls: failed` with a
    /// retry time.
    #[arg(long, env = "TENANT_ACME_ORDERS_PER_DAY", default_value = "20")]
    pub(crate) tenant_acme_orders_per_day: usize,

    /// Max share (percent) of `TENANT_ACME_ORDERS_PER_3H` any ONE tenant may use per 3 h,
    /// so a single tenant can't starve everyone else's issuance.
    #[arg(long, env = "TENANT_ACME_MAX_SHARE_PERCENT", default_value = "25")]
    pub(crate) tenant_acme_max_share_percent: u32,

    /// Percent of `TENANT_ACME_ORDERS_PER_3H` reserved for RENEWALS of certs already
    /// issued, so new-cert churn can't block renewals.
    #[arg(
        long,
        env = "TENANT_ACME_RENEWAL_RESERVE_PERCENT",
        default_value = "33"
    )]
    pub(crate) tenant_acme_renewal_reserve_percent: u32,

    /// Idle timeout in seconds before VMs hibernate (0 = disable)
    #[arg(long, default_value = "300")]
    pub(crate) idle_timeout_secs: u64,

    /// Start apps' and databases' VMs the way earlier releases did, for as long as it is given: if some
    /// don't come up with this one. None of them is put to sleep with its RAM then: they boot at their
    /// next request.
    #[arg(long, env = "JKBASE_EARLIER_LAUNCH")]
    pub(crate) earlier_launch: bool,

    /// Use the Let's Encrypt staging environment (untrusted certs; avoids prod rate limits)
    #[arg(long)]
    pub(crate) acme_staging: bool,

    /// ACME directory URL to use instead of Let's Encrypt (a private CA such as step-ca, or
    /// Pebble for tests). Overrides --acme-staging.
    #[arg(long, env = "ACME_DIRECTORY_URL")]
    pub(crate) acme_directory_url: Option<String>,

    /// PEM root(s) to trust for the ACME directory's own HTTPS, when it isn't publicly trusted.
    #[arg(long, env = "ACME_CA_ROOT")]
    pub(crate) acme_ca_root: Option<std::path::PathBuf>,

    /// Bind address for the build egress proxy (host-side default-deny forward
    /// proxy with allowlist + public-IP pinning). Disabled when unset. Build VMs
    /// route their dependency fetches through this; bind it where only the build
    /// network can reach it (e.g. the build gateway IP). Ignored when --build-net
    /// is set (then it binds on the build gateway automatically).
    #[arg(long)]
    pub(crate) egress_addr: Option<String>,

    /// Enable the isolated build network so build VMs fetch deps through the
    /// egress proxy and are sealed for compile (provision the bridge + firewall
    /// first with tools/setup-build-net.sh).
    #[arg(long)]
    pub(crate) build_net: bool,

    /// Cap on build and ops disk bandwidth, MiB/s each way, on a data dir backed by spinning
    /// disks (`io.max` on the build cgroup and `jkbase-ops`). 0 lifts it. With both caps 0 a
    /// cap left by an earlier start is cleared. See docs/build-io-priority-design.md.
    #[arg(long, default_value_t = crate::disk_io_priority::DEFAULT_MAX_MIBPS)]
    pub(crate) build_io_max_mibps: u64,

    /// Cap on build and ops disk IOPS, each way, alongside `--build-io-max-mibps`. 0 lifts it.
    #[arg(long, default_value_t = crate::disk_io_priority::DEFAULT_MAX_IOPS)]
    pub(crate) build_io_max_iops: u64,

    #[arg(long, default_value = "jkbuild0")]
    pub(crate) build_bridge: String,

    #[arg(long, default_value = "172.31.0.1")]
    pub(crate) build_gateway: String,

    #[arg(long, default_value = "3128")]
    pub(crate) build_proxy_port: u16,

    /// Port of the SECOND egress proxy — public-any mode (allowlist bypassed, SSRF
    /// pin retained) — used only by `builder = "dockerfile"` builds (their FROM/RUN
    /// need broad egress). OPT-IN: unset (default) = no public-any proxy, so a box's
    /// egress posture is unchanged until an operator deliberately enables it. To
    /// turn it on, set this (e.g. 3129) AND pass the same PROXY_ANY_PORT to
    /// tools/setup-build-net.sh so the firewall opens it.
    #[arg(long)]
    pub(crate) build_proxy_any_port: Option<u16>,

    /// Enable the cross-tenant package MIRROR on the narrow build proxy: CONNECTs to
    /// package registries (crates.io/npm/PyPI) are TLS-terminated and served from a
    /// shared content-addressed cache ({data_dir}/buildmirror), so an upstream package
    /// is fetched once and reused by every tenant. OPT-IN and DORMANT by default — a
    /// box's egress posture is unchanged until enabled. Requires the shared build CA at
    /// {data_dir}/build-ca/ca.key AND build toolchains baked to trust it (run
    /// `jkbase-server gen-build-ca` then rebake the toolchains). Only meaningful with
    /// --build-net (the mirror rides the narrow proxy).
    #[arg(long)]
    pub(crate) build_mirror: bool,

    /// Host-wide build-memory budget (MiB) shared by EVERY build VM of every tenant: a VM
    /// reserves its cgroup cap (guest RAM + VMM headroom; 4608 MiB for a default 4096 MiB VM)
    /// before booting; builds that don't fit queue, admitted fairly across tenants (the tenant
    /// holding least goes first, so one tenant's backlog can't stall others), for at most twice
    /// the longest build-VM timeout (2 h) before failing "capacity busy". This is what makes an
    /// admin-granted bigger build VM (`jkbase quota --set-build-mem-mib`) safe on a shared host. The default admits four
    /// default-size VMs at once; size it to the RAM the box can give builds alongside its
    /// tenant VMs. The server refuses to start with a budget too small for one default VM.
    #[arg(long, default_value = "18432")]
    pub(crate) build_mem_budget_mib: u32,

    /// Fixed floor (GiB) of free {data_dir} disk that build VMs may never reserve. Every build
    /// VM reserves its drives' logical size (plus a cache-capture allowance) before booting,
    /// from the filesystem's free space minus this floor minus every data disk's unallocated
    /// remainder; builds that don't fit queue, fairly per tenant, like build memory. The floor
    /// covers host writes no reservation tracks: package-mirror growth up to its 10 GiB cap,
    /// deploy staging (a 2 GiB upload unpacked, its source image and collected artifacts),
    /// hibernation snapshots, the control store and logs. At least
    /// [`MIN_BUILD_DISK_FLOOR_GIB`]: a smaller floor lets one unreserved deploy staging fill
    /// the disk that redb and every tenant's data disk share.
    #[arg(long, default_value = "16",
          value_parser = clap::value_parser!(u64).range(MIN_BUILD_DISK_FLOOR_GIB..))]
    pub(crate) build_disk_floor_gib: u64,

    /// Ceiling (bytes) on the package mirror's content store. Once the cached blobs
    /// exceed this, the mirror evicts least-recently-used artifacts (via the substrate
    /// delete seam) back under the cap, so an untrusted tenant flooding the mirror with
    /// distinct registry artifacts cannot fill {data_dir} (shared with redb/runtime
    /// data) and DoS the host. Only consulted when --build-mirror is set; default 10 GiB.
    /// Set well above a single artifact (per-blob cap is 1 GiB) for an effective cache.
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024)]
    pub(crate) build_mirror_max_bytes: u64,

    /// The admin token, as a value: see `cloudflare_token`.
    #[arg(long, hide = true)]
    pub(crate) admin_token: Option<Secret>,

    /// File holding the platform-operator admin token. When set, a `POST /projects/{id}/quota`
    /// bearing `X-Admin-Token: <this>` may raise per-project limits ABOVE the
    /// platform defaults and target any project. Unset (default) = no admin path:
    /// every tenant stays clamped to defaults. This is an OPERATOR credential,
    /// not a tenant privilege — keep it out of tenant reach. Same rules as
    /// `--cloudflare-token-file`. Not together with `JKBASE_ADMIN_TOKEN`.
    #[arg(long, env = "JKBASE_ADMIN_TOKEN_FILE")]
    pub(crate) admin_token_file: Option<PathBuf>,

    // --- Managed mail (docs/managed-mail-design.md) ---
    /// Where jkbase's own mail DNS records live (DKIM keys, bounce domains). Default `m.{domain}`.
    #[arg(long, env = "JKBASE_MAIL_DNS_SUFFIX")]
    pub(crate) mail_dns_suffix: Option<String>,

    /// Cloudflare zone id holding the mail DNS suffix. Set together with the token file to publish
    /// mail records; unset = nothing is published.
    #[arg(long, env = "JKBASE_MAIL_DNS_ZONE_ID")]
    pub(crate) mail_dns_zone_id: Option<String>,

    /// File holding a Cloudflare API token scoped to DNS edit on that zone only. A file, not a
    /// flag, so the token never shows in `ps` or the unit file.
    #[arg(long, env = "JKBASE_MAIL_DNS_TOKEN_FILE")]
    pub(crate) mail_dns_token_file: Option<PathBuf>,

    /// File holding the CDN provider's key, limited to the pool's zones (docs/cdn-operations.md).
    /// Root-only. Unset = no CDN.
    #[arg(long, env = "JKBASE_CDN_KEY_FILE")]
    pub(crate) cdn_key_file: Option<PathBuf>,

    /// The name CDN zones fetch files from: `cdn-origin.<domain>`. It must lead straight to this
    /// server. Set together with the key file; needs the files address, TLS and Cloudflare DNS too.
    #[arg(long, env = "JKBASE_CDN_ORIGIN_HOST")]
    pub(crate) cdn_origin_host: Option<String>,

    /// How often each CDN zone's usage is read and held against its budget. Shorter bounds what is
    /// sent past a budget better, and costs a few provider calls a zone each time.
    #[arg(long, env = "JKBASE_CDN_POLL_SECS", default_value_t = 60,
          value_parser = clap::value_parser!(u64).range(15..=900))]
    pub(crate) cdn_poll_secs: u64,

    /// jkbase's inbound MX host (M4). Set, marketing mail names the mailto unsubscribe address
    /// `u-…@unsub.{suffix}` and its MX record points here; unset (until the listener runs), the
    /// one-click HTTPS link is the only unsubscribe, so no address goes unread.
    #[arg(long, env = "JKBASE_MAIL_INBOUND_MX")]
    pub(crate) mail_inbound_mx: Option<String>,

    /// SES region (bounce domains' feedback MX).
    #[arg(long, env = "JKBASE_MAIL_SES_REGION", default_value = "ca-central-1")]
    pub(crate) mail_ses_region: String,

    /// 0600 drop-in with the `jkbase-mail-control` SES key pair (`AWS_ACCESS_KEY_ID=` /
    /// `AWS_SECRET_ACCESS_KEY=` lines), which provisions tenants and identities but can't send.
    /// Unset = no provider: provisioning is recorded locally (dev, the on-box e2e).
    #[arg(long, env = "JKBASE_MAIL_SES_CONTROL_CREDENTIALS_FILE")]
    pub(crate) mail_ses_control_credentials_file: Option<PathBuf>,

    /// The SNS topic every configuration set sends its events to; it also fixes the SES account.
    /// Required with the credentials file.
    #[arg(long, env = "JKBASE_MAIL_SES_EVENTS_TOPIC_ARN")]
    pub(crate) mail_ses_events_topic_arn: Option<String>,

    /// Off-host backups: a TOML file owned by this server's user (see `jkbase-offsite`'s `config.rs`)
    /// naming the bucket, its key-pair file, the host key, the keeper's and recovery keys and
    /// a work dir. Checked at boot; any fault stops the server. Unset = no off-host backups.
    #[arg(long, env = "JKBASE_BACKUP_CONFIG")]
    pub(crate) backup_config: Option<PathBuf>,

    /// The slow storage tier's provider copies: a TOML file owned by this server's user (see
    /// `slow_remote/config.rs`) with a `work_dir` and one `[[target]]` per copy (`name`, an
    /// https `endpoint`, `region`, `bucket`, a 0600 `credentials_file`). Checked at boot; any
    /// fault stops the server. Unset = the tier is off: nothing moves, no remote reads, and
    /// STANDARD_IA uploads stay on local disk. Moving also needs `--backup-config` (its keys
    /// seal each project's data key); without it the tier waits and says so once.
    #[arg(long, env = "JKBASE_SLOW_TIER_CONFIG")]
    pub(crate) slow_tier_config: Option<PathBuf>,

    /// Path of the mail edge's policy socket (jkbase-mail's `--policy-socket`). Unset = no socket.
    #[arg(long, env = "JKBASE_MAIL_SOCKET")]
    pub(crate) mail_socket: Option<PathBuf>,

    /// The only uid allowed on the mail socket (the `jkbase-mail` user; never 0). Required with it.
    #[arg(long, env = "JKBASE_MAIL_EDGE_UID")]
    pub(crate) mail_edge_uid: Option<u32>,

    /// Loopback address of jkbase-mail's HTTP listener; `mail.{domain}` is forwarded there.
    /// Unset = the `mail.` host isn't served.
    #[arg(long, env = "JKBASE_MAIL_EDGE_ADDR")]
    pub(crate) mail_edge_addr: Option<std::net::SocketAddr>,

    /// Serve mail programs of the managed mailboxes on 993, 465 and 587 (needs `--tls`). Off: no
    /// port, no certificate order. Before the first use: docs/mailbox-client-ports.md.
    #[arg(long, env = "JKBASE_MAILBOX_PORTS")]
    pub(crate) mailbox_ports: bool,

    /// The three ports, IMAP, submission and submission with STARTTLS, where the server binds
    /// them itself instead of getting them from systemd.
    #[arg(long, value_delimiter = ',', num_args = 1, default_values_t = [993u16, 465, 587])]
    pub(crate) mailbox_port_numbers: Vec<u16>,

    /// Host memory for the managed mailboxes' VMs, in MiB. A project's share (640) is reserved
    /// when its mailboxes are enabled and held for as long as its VM may run; beyond the total
    /// none can be enabled. 0: none at all.
    #[arg(long, env = "JKBASE_MAIL_VM_BUDGET_MIB", default_value_t = 0)]
    pub(crate) mail_vm_budget_mib: u64,

    /// Where a server from before `--mail-source-template` offers the source of the mail server, a plain
    /// https URL. This one gives it to no mail VM: it keeps it for going back to such a server, which
    /// boots none without it. The mailbox setup page names it while `--mail-source-on-request` is
    /// not set.
    #[arg(long, env = "JKBASE_MAIL_SOURCE_URL")]
    pub(crate) mail_source_url: Option<String>,

    /// Where the source of the mail server that runs is offered to its users (AGPL section 13): a
    /// plain https URL with `{tag}` in it, which becomes the version of the layer each mail VM has.
    /// Without it no mail VM is started on a published layer.
    #[arg(long, env = "JKBASE_MAIL_SOURCE_TEMPLATE")]
    pub(crate) mail_source_template: Option<String>,

    /// `<project>=<https URL>`: the operator's own project, whose mail VM may run a layer whose
    /// source isn't published, and the page that says so, offered in place of the source. For any
    /// other project such a layer isn't started without `--mail-source-on-request`.
    #[arg(long, env = "JKBASE_MAIL_UNPUBLISHED_SOURCE")]
    pub(crate) mail_unpublished_source: Option<String>,

    /// Where the users of every project's mailboxes read how they get the source of a mail layer that
    /// isn't published, on request and free: a plain https URL. Such a layer then runs for each project
    /// approved for mail; the project in `--mail-unpublished-source` keeps its own address.
    #[arg(long, env = "JKBASE_MAIL_SOURCE_ON_REQUEST")]
    pub(crate) mail_source_on_request: Option<String>,

    /// The platform's own public/uplink IP(s) (comma-separated) — where the proxy /
    /// control API / object-store terminate. Stamped into each VM's `_platform.json` as the
    /// Zone-2 deny-set so a function cannot reach `api.{domain}` (control plane) by IP or
    /// domain-fronting (P0-EGRESS-PLATFORM-BY-IP). When unset, the server auto-discovers
    /// the global IPs on the default-route uplink (mirrors tools/setup-bridge.sh). Set this
    /// to be explicit / on hosts where auto-discovery is wrong (e.g. behind NAT).
    #[arg(long, env = "JKBASE_PLATFORM_IPS", value_delimiter = ',')]
    pub(crate) platform_ips: Vec<String>,

    // --- HA cluster identity (HA P0: schema/config only — parsed, validated, and
    // logged, but NOT yet wired into placement/failover; later phases consume it) ---
    /// Stable, cluster-unique id for THIS server instance. Unset = derive from the
    /// system hostname (single-node default); give each node a distinct id to form a
    /// cluster (and a distinct id per process for a single-box sim cluster).
    #[arg(long, env = "JKBASE_HOST_ID")]
    pub(crate) host_id: Option<String>,

    /// Placement region for this host; projects are placed least-loaded WITHIN a
    /// region (P3). Default "default" = one flat region (single-node).
    #[arg(long, env = "JKBASE_REGION", default_value = "default")]
    pub(crate) region: String,

    /// Address peers/the proxy use to forward to THIS host (deploy forwarding P3,
    /// routing backend P4). Unset on single-node.
    #[arg(long, env = "JKBASE_PUBLIC_ADDR")]
    pub(crate) public_addr: Option<String>,

    /// Firecracker CPU template this host bakes into its VMs from first boot (P5); a
    /// warm cross-host restore needs source+target to match. Unset = cold-boot only.
    #[arg(long, env = "JKBASE_CPU_TEMPLATE_ID")]
    pub(crate) cpu_template_id: Option<String>,

    /// Guest-kernel identity for warm/cold migration decisions (P5). Unset = derived
    /// later from the resolved guest kernel.
    #[arg(long, env = "JKBASE_KERNEL_ID")]
    pub(crate) kernel_id: Option<String>,

    /// Declared scheduling capacity for placement bin-packing (P3): host vCPUs.
    /// 0 = unset/auto (no declared bound).
    #[arg(long, default_value_t = 0)]
    pub(crate) host_vcpus: u32,
    /// Declared host memory (MiB) for placement (P3). 0 = unset/auto.
    #[arg(long, default_value_t = 0)]
    pub(crate) host_mem_mib: u64,
    /// Declared max concurrent VMs for placement (P3). 0 = unset/auto.
    #[arg(long, default_value_t = 0)]
    pub(crate) host_max_vms: u32,

    // --- [substrate] backend selection (HA P0: schema/config only) ---
    /// Control-store backend: "redb" (default, single-node) | "etcd" (clustered).
    #[arg(long, env = "JKBASE_SUBSTRATE_CONTROL_STORE", default_value = "redb")]
    pub(crate) substrate_control_store: String,
    /// Lease backend: "flock" (default, single-node) | "etcd" (clustered).
    #[arg(long, env = "JKBASE_SUBSTRATE_LEASE", default_value = "flock")]
    pub(crate) substrate_lease: String,
    /// Data-disk provider: "localloop" (default) | "cephrbd" (clustered).
    #[arg(long, env = "JKBASE_SUBSTRATE_DATA_DISK", default_value = "localloop")]
    pub(crate) substrate_data_disk: String,
    /// Blob store: "localfs" (default) | "s3" (clustered/offsite).
    #[arg(long, env = "JKBASE_SUBSTRATE_BLOB_STORE", default_value = "localfs")]
    pub(crate) substrate_blob_store: String,

    // --- Static edge (docs/static-edge-cdn-design.md, Part A) ---
    /// What the proxy does with static-site requests to a running VM: `off` (today's path),
    /// `compare` (the VM answers; the proxy works out its own answer for a sample and logs any
    /// difference) or `serve` (the proxy answers static files itself, the VM the rest).
    #[arg(long, env = "JKBASE_STATIC_EDGE", value_enum, default_value_t = StaticEdgeArg::Compare)]
    pub(crate) static_edge: StaticEdgeArg,
    /// Projects (comma-separated ids) the proxy serves static files for while `--static-edge`
    /// is `compare`. `off` turns them off too.
    #[arg(long, env = "JKBASE_STATIC_EDGE_SERVE", value_delimiter = ',')]
    pub(crate) static_edge_serve: Vec<String>,
    /// Compare one static request in this many (0: none).
    #[arg(long, env = "JKBASE_STATIC_EDGE_SAMPLE", default_value_t = 20)]
    pub(crate) static_edge_sample: u32,
    /// Per project: MiB a second the static edge may read from disk for it (page-cache misses
    /// only; the edge's equivalent of a VM's `io.max`). 0 lifts it.
    #[arg(long, env = "JKBASE_STATIC_EDGE_READ_MIBPS", default_value_t = 32)]
    pub(crate) static_edge_read_mibps: u32,
    /// Per project: disk reads a second (page-cache misses) for the static edge. 0 lifts it.
    #[arg(long, env = "JKBASE_STATIC_EDGE_READ_IOPS", default_value_t = 128)]
    pub(crate) static_edge_read_iops: u32,

    // --- Public files address (docs/files-address.md) ---
    /// Serve the objects a project declares public at `https://<project>.files.<domain>/<bucket>/
    /// <key>`, and keep a certificate for these names. Their DNS records come first. Off: these are
    /// names nobody has.
    #[arg(long, env = "JKBASE_FILES_ADDRESS")]
    pub(crate) files_address: bool,
    /// Per project: MiB a second the files address may read from disk for it (page-cache misses
    /// only). 0 lifts it.
    #[arg(long, env = "JKBASE_FILES_READ_MIBPS", default_value_t = 32)]
    pub(crate) files_read_mibps: u32,
    /// Per project: disk reads a second (page-cache misses) for the files address. 0 lifts it.
    #[arg(long, env = "JKBASE_FILES_READ_IOPS", default_value_t = 128)]
    pub(crate) files_read_iops: u32,
}

impl Args {
    /// Settle each secret from its flag, the environment (`env`) or its file, leaving it in the
    /// value field its users read. Any fault stops the boot.
    pub(crate) fn load_secrets(&mut self, env: &EnvSecrets) -> Result<()> {
        for (name, value, file) in [
            (
                CLOUDFLARE_TOKEN,
                &mut self.cloudflare_token,
                &self.cloudflare_token_file,
            ),
            (
                TSIG_SECRET,
                &mut self.rfc2136_tsig_secret,
                &self.rfc2136_tsig_secret_file,
            ),
            (ADMIN_TOKEN, &mut self.admin_token, &self.admin_token_file),
        ] {
            let flag = value.take();
            if flag.is_some() {
                warn!(
                    "{name} is given as an argument, which every local user can read in `ps`; use {name}_FILE"
                );
            }
            *value = resolve(name, flag.or_else(|| env.get(name)), file.as_deref())?;
        }
        Ok(())
    }
}

/// `--static-edge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum StaticEdgeArg {
    Off,
    Compare,
    Serve,
}

/// Validate the `[substrate]` backend selection (HA P0). Accepts the single-node
/// defaults and the known clustered backends; bails on an unknown name so a typo
/// fails fast instead of silently falling back. A non-default (clustered) backend is
/// accepted as config but warns that it is NOT wired until HA P1+.
pub(crate) fn validate_substrate_selection(args: &Args) -> Result<()> {
    fn check(role: &str, val: &str, allowed: &[&str]) -> Result<()> {
        if !allowed.contains(&val) {
            anyhow::bail!("unknown substrate {role} backend {val:?}; expected one of {allowed:?}");
        }
        Ok(())
    }
    check(
        "control-store",
        &args.substrate_control_store,
        &["redb", "etcd"],
    )?;
    check("lease", &args.substrate_lease, &["flock", "etcd"])?;
    check(
        "data-disk",
        &args.substrate_data_disk,
        &["localloop", "cephrbd"],
    )?;
    check("blob-store", &args.substrate_blob_store, &["localfs", "s3"])?;
    let clustered = args.substrate_control_store != "redb"
        || args.substrate_lease != "flock"
        || args.substrate_data_disk != "localloop"
        || args.substrate_blob_store != "localfs";
    if clustered {
        warn!(
            "non-default substrate backend selected; accepted as config but NOT wired until HA P1"
        );
    }
    Ok(())
}

/// This host's identity when `--host-id` is unset: the system hostname, or
/// "node-local" if that can't be read. (Single-node default; a cluster sets --host-id.)
pub(crate) fn resolve_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node-local".to_string())
}

/// Pick the guest kernel: prefer the bumped 6.12 LTS image (erofs/fs-verity/
/// dm-verity — required for the layered runtime) when present, else fall back to
/// the historical `vmlinux.bin` so a server whose provisioning hasn't published
/// 6.12 yet still boots. Used for both the runtime VM and the build-kernel source.
pub(crate) fn resolve_guest_kernel(fc_dir: &std::path::Path) -> std::path::PathBuf {
    let lts = fc_dir.join("vmlinux-6.12.92.bin");
    if lts.exists() {
        lts
    } else {
        fc_dir.join("vmlinux.bin")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_floor(gib: &str) -> Result<u64, clap::Error> {
        Args::try_parse_from([
            "jkbase-server",
            "--fc-dir",
            "/fc",
            "--agent-bin",
            "/agent",
            "--build-disk-floor-gib",
            gib,
        ])
        .map(|a| a.build_disk_floor_gib)
    }

    #[test]
    fn a_build_disk_floor_below_the_minimum_is_refused() {
        for low in [0, MIN_BUILD_DISK_FLOOR_GIB - 1] {
            let err = parse_floor(&low.to_string()).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{low}: {err}"
            );
        }
        assert_eq!(
            parse_floor(&MIN_BUILD_DISK_FLOOR_GIB.to_string()).unwrap(),
            MIN_BUILD_DISK_FLOOR_GIB
        );
    }

    const BASE: [&str; 5] = ["jkbase-server", "--fc-dir", "/fc", "--agent-bin", "/agent"];

    fn load(more: &[&str], env: &[(&'static str, &str)]) -> Result<Args> {
        let mut args = Args::try_parse_from(BASE.iter().chain(more))?;
        args.load_secrets(&EnvSecrets::of(env))?;
        Ok(args)
    }

    fn values(a: &Args) -> [Option<&str>; 3] {
        [&a.cloudflare_token, &a.rfc2136_tsig_secret, &a.admin_token]
            .map(|s| s.as_ref().map(Secret::expose))
    }

    /// Each secret lands in its own field, whichever way it came, and never in two ways at once.
    #[test]
    fn each_secret_comes_from_its_env_its_file_or_its_flag() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("{name}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            path.to_str().unwrap().to_string()
        };
        let (cf, tsig, admin) = (file("cf"), file("tsig"), file("admin"));
        let all = [Some("cf"), Some("tsig"), Some("admin")];
        let env = [
            (CLOUDFLARE_TOKEN, "cf"),
            (TSIG_SECRET, "tsig"),
            (ADMIN_TOKEN, "admin"),
        ];
        let files = [
            ["--cloudflare-token-file", &cf],
            ["--rfc2136-tsig-secret-file", &tsig],
            ["--admin-token-file", &admin],
        ];

        assert_eq!(values(&load(&[], &[]).unwrap()), [None; 3]);
        assert_eq!(values(&load(&[], &env).unwrap()), all);
        assert_eq!(values(&load(&files.concat(), &[]).unwrap()), all);
        let flags = [
            "--cloudflare-token=cf",
            "--rfc2136-tsig-secret=tsig",
            "--admin-token=admin",
        ];
        assert_eq!(values(&load(&flags, &[]).unwrap()), all);
        // As before: the flag wins over the environment.
        let a = load(&["--admin-token=flag"], &env).unwrap();
        assert_eq!(values(&a)[2], Some("flag"));

        for (n, name) in SECRET_ENV.iter().enumerate() {
            for both in [
                load(&files[n], &[env[n]]),
                load(&[files[n][0], files[n][1], flags[n]], &[]),
            ] {
                let said = format!("{:#}", both.err().unwrap());
                assert_eq!(
                    said,
                    format!("{name} and {name}_FILE are both set; keep only {name}_FILE")
                );
            }
        }
        assert!(load(&["--admin-token-file", "/nonexistent/admin"], &[]).is_err());
    }

    /// clap prints the current value of a setting's env in `--help`: no secret may have one.
    #[test]
    fn clap_knows_only_the_paths() {
        use clap::CommandFactory;
        let cmd = Args::command();
        let known: Vec<_> = cmd.get_arguments().filter_map(|a| a.get_env()).collect();
        for name in SECRET_ENV {
            assert!(!known.contains(&std::ffi::OsStr::new(name)), "{name}");
            let file = format!("{name}_FILE");
            assert!(known.contains(&std::ffi::OsStr::new(&file)), "{file}");
        }
    }
}
