/// The CLI ⇄ API version contract (`GET /cli`, `jkbase upgrade`).
pub mod backup;
pub mod backup_status;
/// The CDN's budget, prices and what an owner is shown.
pub mod cdn;
pub mod cli_version;
pub mod config;
/// What passes between the backup keeper and the microVM that opens a copy.
pub mod copy_check;
/// Shared wire contract for the managed-DB reach-plane connection preamble — the ONE
/// definition used by both the `jkbase db proxy` sidecar (encode) and the edge (parse),
/// so client and server can never drift on a security seam.
pub mod db_preamble;
/// What a deployment tree says about the VMs and disks it needs.
pub mod deployment_tree;
/// The cap on low-priority work's disk I/O, and the device it is set on (Linux sysfs).
pub mod disk_backup;
#[cfg(unix)]
pub mod disk_limits;
pub mod earlier_vms;
pub mod egress;
pub mod l4_transit;
pub mod layers;
pub mod logs;
/// How a project's mailboxes stand in the nightly copies.
pub mod mail_backup;
/// The canonical form of a mail address (suppression, events, inbound rows, dedup).
pub mod mail_address;
/// Submission peer attestation (M3): the accepted socket over `SCM_RIGHTS`, never an address.
pub mod mail_attest;
/// The `jkbase-mail` ⇄ `jkbase-server` local-socket protocol (managed mail, M2).
pub mod mail_edge;
/// Inbound mail (M4): the MX's edge ⇄ server calls and the app's signed POST.
pub mod mail_inbound;
pub mod mail_letter_ids;
pub mod mail_marketing;
pub mod mail_names;
pub mod mail_notice;
pub mod mail_words;
/// Managed mailboxes: what the server and a `.mail` VM's agent agree on.
pub mod mailbox;
pub mod needs;
pub mod routing;
/// Which deployment each project serves: the proxy's version table (static edge, Part A).
pub mod served_deployment;
/// The slow storage tier's price (ONE spot), cost arithmetic and customer summary.
pub mod slow_tier;
pub mod source_globs;
/// SigV4 now lives in the `jkbase-sigv4` leaf crate (so the tenant object-store
/// client can depend on just the signer, not this whole crate). Re-exported here
/// unchanged so every existing `jkbase_common::sigv4::…` call site still resolves
/// and there remains exactly ONE implementation (byte-identical, no divergence).
pub use jkbase_sigv4 as sigv4;
pub mod disk_check;
/// The mail disks that restores replaced. Unix-only like [`storage`], which counts them.
#[cfg(unix)]
pub mod kept_mail_disks;
/// The size of a VM's metadata image, before it is written.
pub mod metadata_image;
#[cfg(unix)]
pub mod static_copies;
pub mod static_edge_switch;
/// Host-side disk accounting (allocated blocks, dev/ino hardlink dedup) — Unix-only, and only the
/// server uses it; gated so the CLI still builds for Windows.
#[cfg(unix)]
pub mod storage;
pub mod vm_paths;
pub mod vm_role;

/// In-VM agent ⇄ host control-plane protocol version, echoed by the agent on
/// `/_jkbase/health` (the [`AGENT_PROTOCOL_HEADER`] header). The host's VM re-adoption path
/// reads it at adopt time: a survivor whose agent reports a DIFFERENT version is force-
/// recycled (hibernate → cold-boot) rather than re-adopted, so a deploy that ships a
/// breaking agent-protocol change can't silently keep talking the old wire format to a
/// re-adopted old agent. **Bump this only on an incompatible change** to the unversioned
/// `/_jkbase/*` endpoints (health / sync / resync-clock / logs) the host depends on. A
/// MISSING header (a pre-versioning agent — every survivor during THIS rollout) is treated
/// by the host as compatible, so re-adoption still works; the gate is forward-looking. See
/// `docs/vm-readoption-design.md` §9.
pub const AGENT_PROTOCOL_VERSION: u32 = 1;
/// The header the agent stamps its [`AGENT_PROTOCOL_VERSION`] into on health responses.
pub const AGENT_PROTOCOL_HEADER: &str = "X-Jkbase-Agent-Proto";

/// On the agent's answer to `/_jkbase/db/restore`: its `ok` means that the backup was restored, also
/// if it is the one restored last. An agent without it says `ok` too when the engine skipped that.
pub const DB_RESTORE_REPEATS_HEADER: &str = "x-jkbase-db-restore-repeats";
/// In the query of the host's request to `/_jkbase/db/restore`: the length of the archive that
/// follows, whose end alone doesn't show that it is whole. Not sent by an older server.
pub const DB_RESTORE_BYTES_QUERY: &str = "bytes=";

/// After how long the server gives up restoring a managed-DB backup of `bytes`. Two hours for the
/// guest's part, sending included; on top, the up to four times the host reads the whole file to
/// check it: twice before it wakes the VM and, if the file changed as it was sent, twice after. At
/// 4 MiB/s, what a busy hard disk leaves one reader.
pub fn db_restore_limit(bytes: u64) -> std::time::Duration {
    const READS: u64 = 4;
    std::time::Duration::from_secs(2 * 60 * 60 + READS * (bytes / (4 << 20)))
}

/// The path segment that names the agent's host-only control namespace (`/_jkbase/health`,
/// `/logs`, `/sync`, `/resync-clock`, `/db*`). The host reaches these by connecting straight to
/// the VM; they are never a public address. The public proxy refuses ANY request whose first
/// path segment decodes to this on a tenant host (`jkbase-proxy` `control_path`), and the agent
/// refuses `/_jkbase/*` on loopback and on any request bearing [`EDGE_STAMPED_HEADERS`].
pub const AGENT_CONTROL_SEGMENT: &str = "_jkbase";

/// Headers the public proxy stamps on EVERY request it forwards to a tenant VM (replacing any
/// inbound copy), and that no host→agent caller ever sends. Their presence is how the agent
/// tells an edge-forwarded request from a host call: both arrive over eth0 from the host's
/// bridge address, so the source can't. The agent refuses its control endpoints on a request
/// carrying any of them — the second fence behind the proxy's own path refusal, so a parser
/// differential between the two can't reopen the endpoints. Keep in step with
/// `jkbase-proxy` `build_forward_headers` (a proxy test pins that every one is stamped).
pub const EDGE_STAMPED_HEADERS: [&str; 4] = [
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "x-forwarded-proto",
];
