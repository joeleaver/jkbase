//! The redb table definitions — the on-disk schema. Names and key/value types are the
//! persistence format: never rename or retype one.

use super::*;

pub(super) const PROJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("projects");
pub(super) const VM_ALLOCATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("vm_allocations");
/// `{host_id}|{ip}` → [`super::RetiredSlot`]: a slot not free yet ([`super::vm_slots`]).
pub(super) const RETIRED_SLOTS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("retired_slots");
pub(super) const TENANTS: TableDefinition<&str, &[u8]> = TableDefinition::new("tenants");
pub(super) const API_TOKENS: TableDefinition<&str, &[u8]> = TableDefinition::new("api_tokens");
pub(super) const SECRETS: TableDefinition<&str, &[u8]> = TableDefinition::new("secrets");
pub(super) const SNAPSHOTS: TableDefinition<&str, &[u8]> = TableDefinition::new("snapshots");
pub(super) const DEPLOYMENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("deployments");
pub(super) const BUILDS: TableDefinition<&str, &[u8]> = TableDefinition::new("builds");
pub(super) const DOMAINS: TableDefinition<&str, &[u8]> = TableDefinition::new("domains");
/// Wildcard registrations (`*.<base>` → [`DomainRecord`] of kind
/// [`DomainKind::Wildcard`]). A SEPARATE table on purpose: a binary from before wildcards
/// never opens it, so a rollback can't choke on the new kind (its `DomainKind` has no
/// catch-all, and one undecodable DOMAINS row empties its whole domain map) — only the
/// wildcard hosts stop routing. The key spaces are disjoint (exact keys never contain
/// `*`), so global uniqueness needs no cross-table check.
pub(super) const WILDCARD_DOMAINS: TableDefinition<&str, &[u8]> = TableDefinition::new("wildcard_domains");
/// Platform-wide secrets minted once and kept (name → raw bytes). `domain_claims`: the
/// HMAC key deriving each tenant's wildcard verification token + ACME delegation label
/// (see `auth::wildcard_claim_proof`).
pub(super) const PLATFORM_SECRETS: TableDefinition<&str, &[u8]> = TableDefinition::new("platform_secrets");
/// Tenant-initiated ACME orders (custom + wildcard certs): `tenant_id` → JSON list of
/// order timestamps inside the budget window. Keyed by TENANT, so removing / re-adding
/// domains or restarting the server never refunds spent orders.
pub(super) const TENANT_ACME_ORDERS: TableDefinition<&str, &[u8]> = TableDefinition::new("tenant_acme_orders");
/// Generation of each tenant's wildcard claim proof for a host (`"{tenant}\0{host}"` →
/// counter; absent = 0), mixed into `auth::wildcard_claim_proof`. Bumped whenever a
/// VERIFIED wildcard is released (removed, project deleted, purged), so TXT/CNAME
/// records a former owner left in DNS stop being valid proof for them. Never bumped
/// for pending claims: re-claims and takeovers of an unverified name keep the records.
pub(super) const CLAIM_GENERATIONS: TableDefinition<&str, u64> = TableDefinition::new("claim_generations");
pub(super) const SCHEDULES: TableDefinition<&str, &[u8]> = TableDefinition::new("schedules");
pub(super) const USAGE: TableDefinition<&str, &[u8]> = TableDefinition::new("usage");
pub(super) const QUOTAS: TableDefinition<&str, &[u8]> = TableDefinition::new("quotas");
pub(super) const QUOTA_STATUS: TableDefinition<&str, &[u8]> = TableDefinition::new("quota_status");
/// Per-TENANT resource limits, keyed by `tenant_id` (the others are per project): what its
/// managed-DB relays may hold warm, and how many projects it may have. Absent override -> [`DEFAULT_TENANT_QUOTA`].
pub(super) const TENANT_QUOTAS: TableDefinition<&str, &[u8]> = TableDefinition::new("tenant_quotas");
/// Per-project L4 EGRESS limits, keyed by `project_id`. Absent override -> the platform defaults
/// resolved from `L4PlaneLimits`. Platform-admin-set only: these numbers govern how much a project
/// may reply, so a tenant that could set its own would simply set them to infinity.
pub(super) const L4_EGRESS_LIMITS: TableDefinition<&str, &[u8]> = TableDefinition::new("l4_egress_limits");
/// Per-project connected-repo trigger credentials (build · D): the git-push
/// token fingerprint, bound to the owning tenant. Kept out of the app-`SECRETS`
/// table (those are tenant env vars) so the two never leak into each other.
pub(super) const REPO_TRIGGERS: TableDefinition<&str, &[u8]> = TableDefinition::new("repo_triggers");
/// Tenant S3 access keys for the object store, keyed by the (globally unique)
/// access-key id → the full [`AccessKey`] record (incl. the secret, which must be
/// recoverable to verify SigV4 signatures). This is the O(1) lookup the object-store
/// auth path hits on every request, given only the access-key id from a signature.
pub(super) const ACCESS_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("access_keys");
/// Secondary index for per-project list/revoke, keyed `{project_id}:{access_key_id}`
/// (the `:` makes the prefix exact, like `SECRETS`). Value is the access-key id, so a
/// project scan yields its ids without a full `ACCESS_KEYS` walk. Both tables are
/// written in one txn so they never diverge.
pub(super) const ACCESS_KEYS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("access_keys_by_project");

/// Managed-DB reach-plane access keys — a credential keyspace ENTIRELY SEPARATE from the
/// S3 `ACCESS_KEYS` above ([R2]). A distinct table + a distinct `JKBD` akid prefix means an
/// object-store key can never resolve on the DB reach path and a DB key can never sign
/// SigV4 — a partition, not a shared `scope` flag one default-value bug from cross-streaming.
/// Records store ONLY a sha256 fingerprint of the secret ([R4]), never the secret. Mirrors
/// the primary + per-project-index split so listing/teardown stay O(keys-for-this-project).
pub(super) const DB_ACCESS_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("db_access_keys");
pub(super) const DB_ACCESS_KEYS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("db_access_keys_by_project");
/// Per-project managed-DB reach-plane **splice secret** ([R3]): the host→agent shared
/// secret the edge presents on the `/_jkbase/db` upgrade and the in-VM agent verifies
/// before splicing to the loopback DB. Generated host-side at deploy and written into
/// the per-VM metadata image (which the host never reads back — it never mounts the
/// guest fs), so the edge needs an independent copy here to present it. `project_id` →
/// secret; overwritten each deploy (like the own-bucket binding), purged on teardown.
pub(super) const DB_SPLICE: TableDefinition<&str, &[u8]> = TableDefinition::new("db_splice_secret");
/// Per-project **L4 transit secret** (`jkbl_…`): the host↔guest shared key authenticating
/// every L4 UDP transit datagram. Minted sticky (once per project, reused across redeploys)
/// so the host relay's copy and the agent's baked `_l4.json` copy always agree. Distinct
/// from `DB_SPLICE` — L4 is not DB-coupled. See docs/managed-l4-udp-ingress-design.md §3(a-auth).
pub(super) const L4_TRANSIT: TableDefinition<&str, &[u8]> = TableDefinition::new("l4_transit_secret");
/// Per-project rhypedb **admin token** ([RB1]): the per-deploy `RHYPEDB_ADMIN_TOKEN` the
/// agent injects into the DB env to authorize `/admin/backup/stream`. Like [`DB_SPLICE`],
/// it is generated host-side at deploy, baked into the per-VM image (which the host never
/// reads back), so the backup executor needs an independent copy here. `project_id` →
/// token; overwritten each deploy, purged on teardown.
pub(super) const DB_ADMIN_TOKEN: TableDefinition<&str, &[u8]> = TableDefinition::new("db_admin_token");
/// Per-project managed-DB **deployed tier** (`"colocated"` | `"dedicated"`), stamped when a
/// deploy commits a VM running a managed DB, and kept across deploys that drop `[database]` (the
/// data stays on its tier's disk). The deploy path reads it BEFORE swapping `live` to refuse an
/// in-place tier FLIP (which would strand the old-tier DB data on its disk — colocated data on
/// `{id}.img`, dedicated data on `{id}.db.img` — and silently start an empty DB or orphan the
/// sibling VM). Absent ⇒ first deploy / pre-P2 project ⇒ no flip to detect. Purged on teardown so
/// a recreated same-slug project starts fresh.
pub(super) const DB_DEPLOYED_TIER: TableDefinition<&str, &[u8]> = TableDefinition::new("db_deployed_tier");
/// Per-project highest deployment version ever ALLOCATED (`project_id` → version). Allocation
/// goes past it, so a version undone after a refusal (its history row + dir dropped) is never
/// handed out again — a snapshot or wake stamped with it can't be mistaken for a later deploy's.
/// Purged on teardown.
pub(super) const DEPLOY_VERSION_HWM: TableDefinition<&str, u64> = TableDefinition::new("deploy_version_hwm");
/// The deployment each project SERVES (`project_id` → JSON
/// [`jkbase_common::served_deployment::ServedDeployment`]): written at an activation's commit
/// point (deploy or rollback), never before, and absent for a deleted project. While an activation
/// is under way, or the project needs a redeploy, only the entry's id stays: "withdrawn", serving
/// nothing (`served_deployments`).
/// The proxy's version table is rebuilt from it at boot. Removed in the same transaction that
/// tombstones the project, so no entry outlives its incarnation.
pub(super) const SERVED_DEPLOYMENTS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("served_deployments");
/// Per-project managed-DB **backup catalog** (primary, key = `backup_id`) + its
/// per-project index (`"{project_id}:{backup_id}"` → `backup_id`), mirroring the
/// [`DB_ACCESS_KEYS`] primary+index split so list/teardown stay O(backups-for-this-project)
/// and a tenant can't resolve another project's backup by guessing an id. Rows hold only
/// metadata (the tar lives in the platform object store); purged on teardown.
pub(super) const DB_BACKUPS: TableDefinition<&str, &[u8]> = TableDefinition::new("db_backups");
pub(super) const DB_BACKUPS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("db_backups_by_project");
/// Per-project last managed-DB restore (`project_id` → JSON [`super::DbRestore`]). Deleted with
/// the project.
pub(super) const DB_RESTORES: TableDefinition<&str, &[u8]> = TableDefinition::new("db_restores");
/// jkbase-Auth (P3) per-project **signing-key state**, keyed by `project_id` → [`SigningKeyState`]:
/// the CURRENT Ed25519 keypair (32-byte private seed recoverable at rest, host-only — P0-AUTH-2)
/// plus the set of rotated-out *public* keys still inside their overlap windows so tokens minted
/// under them still verify (P0-AUTH-4). Purged on teardown so a recreated same-slug project starts
/// with a fresh key.
pub(super) const AUTH_SIGNING_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_signing_keys");
/// jkbase-Auth **issuer keys** — the `jkbk_` bearer a tenant's own backend presents to the `auth.`
/// mint endpoint to have a per-end-user JWT signed. A keyspace ENTIRELY SEPARATE from the S3
/// (`JKBA`) and DB (`JKBD`) keys: distinct `jkbk_` prefix + distinct table. Keyed by the secret's
/// sha256 fingerprint for an O(1) auth lookup (the secret itself is never stored — [R4] discipline);
/// the record carries `project_id`+`tenant_id` for owner-rebind (P0-AUTH-3).
pub(super) const AUTH_ISSUER_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("auth_issuer_keys");
/// Secondary index for per-project list/revoke/teardown, keyed `{project_id}:{key_id}` → the
/// primary's fingerprint. Mirrors the [`DB_ACCESS_KEYS_BY_PROJECT`] split so list/teardown stay
/// O(keys-for-this-project) and one project can't address another's key by guessing an id.
pub(super) const AUTH_ISSUER_KEYS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("auth_issuer_keys_by_project");
/// Managed mail (M1) **mail domains**, keyed by the (normalised) domain → [`super::MailDomain`].
/// Global like the custom domain each rides on; its validity is always re-derived from `DOMAINS`.
pub(super) const MAIL_DOMAINS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_domains");
/// Per-project index for mail domains: `{project_id}:{domain}` → domain.
pub(super) const MAIL_DOMAINS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_domains_by_project");
/// Managed mail **DKIM key state**, keyed by the mail domain's `dom_id` → [`super::DkimState`]
/// (RSA-2048 private keys, host-only — P0-MAIL-8). Keyed by the never-reused id rather than the
/// domain, so a domain re-added by anyone starts with fresh keys.
pub(super) const MAIL_DKIM_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_dkim_keys");
/// Managed mail **sending keys** (`jkmk_`), keyed by the secret's sha256 fingerprint →
/// [`super::MailKey`]. Its own keyspace (table + prefix), like the issuer keys.
pub(super) const MAIL_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_keys");
/// Per-project index for mail keys: `{project_id}:{key_id}` → fingerprint.
pub(super) const MAIL_KEYS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_keys_by_project");
/// Managed mail (M2) **outbound approval**, keyed by project id → [`super::MailOutbound`]
/// (D11 approval, pauses, warm-up clock, the project's `mail_id`).
pub(super) const MAIL_OUTBOUND: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_outbound");
/// Managed mail **mail approval** (MB2), keyed by project id → [`super::MailApproval`]: the
/// admin's per-project yes to any mail at all, which outbound approval and mailboxes need first.
pub(super) const MAIL_APPROVALS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_approvals");
/// Platform-wide singletons: the outbound kill switch (`outbound` → [`super::GlobalOutbound`]), the
/// platform DKIM key, and one-time migration markers (`approval_backfill_v1`). Not only mail's: the
/// static edge's switch is here too (`static_edge:…`, `store::static_edge`).
pub(super) const MAIL_GLOBAL: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_global");
/// What exists at the delivery provider per `mail_id` → [`super::MailProvisioned`]. Outlives the
/// project row, so teardown knows what to delete at the provider.
pub(super) const MAIL_PROVISIONED: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_provisioned");
/// The send ledger, keyed by send id → [`super::SendRecord`] (envelope metadata only, 30 days).
pub(super) const MAIL_SENDS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_sends");
/// Per-project log index: `{project_id}:{created:020}:{send_id}` → send id.
pub(super) const MAIL_SENDS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_sends_by_project");
/// Provider message id → send id, written at `submitted`: the ONLY way an event finds its
/// project (P0-MAIL-9).
pub(super) const MAIL_PROVIDER_IDS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_provider_ids");
/// Per-day counters, `{mail_id}:{day:010}` → [`super::MailDay`] (cap reservations, gate counts).
pub(super) const MAIL_DAILY: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_daily");
/// The suppression list, `{mail_id}:{folded address}` → [`super::Suppression`].
pub(super) const MAIL_SUPPRESSION: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_suppression");
/// Hard bounces of the `personal` stream, `{mail_id}:{address}` → [`super::mail_personal::Bounces`].
/// Never a suppression: it runs out by itself, and binds no other stream.
pub(super) const MAIL_PERSONAL_BOUNCES: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_personal_bounces");
/// Applied provider notification ids → applied-at (u64 LE): the event replay cache.
pub(super) const MAIL_SNS_SEEN: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_sns_seen");
/// Inbound ledger (M4), `{in_id}|{project_id}|{folded rcpt}` → [`super::InboundRecord`].
/// And a mailbox's copies, `{mbx_id}|{mailbox id}|{w or s}|{in_id}` → [`super::MailboxCopy`]
/// ([`super::mailbox_held`]).
pub(super) const MAIL_INBOUND: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_inbound");
/// `{project_id}:{created:020}:{row key}` → row key: the owner's newest-first log and GC.
pub(super) const MAIL_INBOUND_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_inbound_by_project");
/// `{project_id}:{day:010}` → recipients accepted that UTC day (u64 JSON).
pub(super) const MAIL_INBOUND_DAILY: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_inbound_daily");
/// Inbound cap reservations (M4), `{in_id}|{project_id}|{folded rcpt}` →
/// [`super::mail_inbound_gate::Reservation`]: a place counted in [`MAIL_INBOUND_DAILY`] before
/// `250`, consumed by the report or given back.
pub(super) const MAIL_INBOUND_RESERVED: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_inbound_reserved");
/// `project_id` → the inbound POST signing secret (`jkms_…`).
pub(super) const MAIL_INBOUND_SECRETS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_inbound_secrets");
// -- Managed mail M2b: the marketing stream (design §4(l)). All keyed by the outbound `mail_id`,
// so a project re-created under the same slug inherits none of it.
/// Per-project marketing state, `mail_id` → [`super::MkState`] (token MAC key, reach count,
/// confirmation cap window, queue counters).
pub(super) const MAIL_MK_STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_mk_state");
/// Unsubscribe tokens, row id (32 hex) → [`super::UnsubToken`] (project, list, recipient).
pub(super) const MAIL_UNSUB_TOKENS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_unsub_tokens");
/// `{mail_id}:{list}:{address}` → token row id, so repeat sends reuse one token.
pub(super) const MAIL_UNSUB_TOKEN_INDEX: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_unsub_token_index");
/// `{mail_id}:{address}` → [`super::UnsubState`]: the address's records, Undo slot and 30-day
/// confirmation window.
pub(super) const MAIL_UNSUB: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_unsub");
/// Lists a project sent on, `{mail_id}:{list}` → last send (u64 LE).
pub(super) const MAIL_MK_LISTS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_mk_lists");
/// Marketing reach, `{mail_id}:{address}` → last marketing send (u64 LE), 30 days.
pub(super) const MAIL_MK_REACH: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_mk_reach");
/// The reach rows by time, `{last:020}:{mail_id}:{address}` → empty: the 30-day sweep's index.
pub(super) const MAIL_MK_REACH_BY_TIME: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_mk_reach_by_time");
/// The re-subscribe queue, `{mail_id}:{seq:020}` → [`super::QueueEntry`] (FIFO per project).
pub(super) const MAIL_RESUB_QUEUE: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_resub_queue");
/// `{mail_id}:{address}` → queue seq (u64 LE): one entry per address, a repeat keeps its place.
pub(super) const MAIL_RESUB_PENDING: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_resub_pending");
/// jkbase's confirmations, `conf_id` → [`super::ConfirmSend`]. Never in `MAIL_SENDS`.
pub(super) const MAIL_CONFIRMS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_confirms");
/// Provider message id → `conf_id`: how a confirmation's events find their project.
pub(super) const MAIL_CONF_PROVIDER_IDS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_conf_provider_ids");
/// Confirmation links, sha256(token) hex → [`super::ConfirmToken`] (7 days, single use).
pub(super) const MAIL_CONFIRM_TOKENS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_confirm_tokens");
/// Addresses no project may send a confirmation to, folded address → [`super::ConfirmBlock`]
/// (a complaint: 180 days; a hard bounce: for good). Platform-wide by design (§4(l)).
pub(super) const MAIL_CONF_BLOCK: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_conf_block");
/// Same transactional body to many recipients, `{mail_id}:{day:010}:{hash}` → recipients (u64 LE).
pub(super) const MAIL_BODY_COUNTS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_body_counts");
/// Admin flags for the daily digest, `{day:010}:{mail_id}:{kind}` → [`super::AdminFlag`].
pub(super) const MAIL_ADMIN_FLAGS: TableDefinition<&str, &[u8]> = TableDefinition::new("mail_admin_flags");
/// Events for the project's `[mail.events]` route, `{project_id}:{seq:020}` →
/// [`super::TenantMailEvent`]. Never holds anything about a confirmation.
pub(super) const MAIL_TENANT_EVENTS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_tenant_events");
/// The last event sequence number handed out per `mail_id` (u64 LE). Kept apart from the events
/// so the retention sweep emptying a quiet project never resets its cursor.
pub(super) const MAIL_TENANT_EVENT_SEQ: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mail_tenant_event_seq");
/// Cluster fleet membership (HA), one row per `jkbase-server` host instance, keyed
/// by `host_id`. The leader's placement + dead-host detection (P3) read this; at HA
/// P0 it is schema only — CRUD + tests, no loop touches it yet.
pub(super) const HOSTS: TableDefinition<&str, &[u8]> = TableDefinition::new("hosts");

/// L4 (UDP/TCP) public-port allocations, keyed by the composite `{project_id}:{name}`
/// so one project can hold several named ports (many-per-project like `SECRETS`, unlike
/// the one-per-project `VM_ALLOCATIONS`). Each row reserves one always-on host edge
/// port. See docs/managed-l4-udp-ingress-design.md §3(b).
pub(super) const PORT_ALLOCATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("port_allocations");

/// Recently-freed L4 external ports in a reuse-cooldown, keyed by the port (decimal
/// string) → freed-at unix seconds. `allocate_port` skips a port still within the
/// cooldown so a torn-down tenant's stale clients can't have their datagrams admitted
/// into a different tenant that reused the port [threat M1]. Pruned on expiry.
pub(super) const PORT_QUARANTINE: TableDefinition<&str, &[u8]> = TableDefinition::new("port_quarantine");

/// Projects whose delete has begun but whose cleanup has not yet fully succeeded
/// (`project_id` → JSON [`super::ProjectTombstone`]). Written in the SAME transaction that
/// removes the `PROJECTS` row and cleared only once every cleanup step has succeeded; while a
/// row exists the id can't be re-registered (project ids are a global first-come slug
/// namespace, so leftover per-id state would otherwise be inherited by the next tenant). A
/// separate table on purpose: a stale whole-row `PROJECTS` upsert can never overwrite it.
pub(super) const PROJECT_TOMBSTONES: TableDefinition<&str, &[u8]> = TableDefinition::new("project_tombstones");

/// Per-project backup/slow-tier data keys (`project_id` → JSON [`super::StoredDataKey`]): one
/// 256-bit key per project, stored only wrapped twice (host key file + offline recovery key,
/// `jkbase_seal::wrap`). Deleted with the project. Its rows reach Virginia in every
/// control-store backup, which is what lets a key be marked confirmed (see `data_keys`).
pub(super) const PROJECT_DATA_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("project_data_keys");

// -- Off-host backups (docs/cold-storage-tier-design.md, "Backups"). The catalogue OUTLIVES the
// project: retired items stay so a restore and the keeper's report can still find their copies.
// Items carry the project generation, so a recreated slug never matches an old item.
/// Backed-up things, item id (hex `jkbase_backup::ItemId`) → [`super::BackupItem`].
pub(super) const BACKUP_ITEMS: TableDefinition<&str, &[u8]> = TableDefinition::new("backup_items");
/// `{project_id}:{item}` → item: retire by project in O(items of that project).
pub(super) const BACKUP_ITEMS_BY_PROJECT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_items_by_project");
/// Copies sent, `{item}:{taken_unix:020}:{record name}` → [`super::BackupCopy`].
pub(super) const BACKUP_COPIES: TableDefinition<&str, &[u8]> = TableDefinition::new("backup_copies");
/// Copies by send time, `{item}:{sent_unix:020}:{record name}` → empty: the daily copy cap
/// counts what went out, not when its data was taken. An upload begun and not recorded, or not yet, is
/// there as `{item}:{begun_unix:020}:o/{file id}`.
pub(super) const BACKUP_COPIES_SENT: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_copies_sent");
/// Retired items whose retire note is not yet off-host, item → empty. The backup job drains it.
pub(super) const BACKUP_RETIRE_PENDING: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_retire_pending");
/// The backup job's own clocks (`control_store_sent_unix`), name → unix seconds; also the
/// limit-notice counter (`limit_notice_seq`).
pub(super) const BACKUP_STATE: TableDefinition<&str, u64> = TableDefinition::new("backup_state");
/// Per-project managed-DB **incarnation** (`project_id` → JSON [`super::DbIncarnation`]): minted
/// when a deploy first commits a managed DB, removed in the transaction that records its drop
/// (or deletes the project). Database backup items belong to exactly one (P0-CAT-2).
pub(super) const DB_INCARNATIONS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("db_incarnations");
/// Per-project highest object-index sequence the keeper confirmed off-host, `project_id` → seq.
/// Only ever raised (max). Deleted with the project.
pub(super) const INDEX_BACKUP_CONFIRMED: TableDefinition<&str, u64> =
    TableDefinition::new("index_backup_confirmed");
/// Copies by record name, `{record name}` → its [`BACKUP_COPIES`] key: how a keeper verdict,
/// which names only the record, finds its copy. Written with the copy (backfilled at open).
pub(super) const BACKUP_COPIES_BY_RECORD: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_copies_by_record");

// -- The files limit (docs/cold-storage-tier-design.md, "A limit on files that keep changing").
// Keyed by OWNER (`t:`/`p:`, [`super::LedgerOwner`]) so a delete/recreate never resets it.
/// What each project's current copies name off-host, `{owner}\0{project_id}` →
/// [`super::NamedRow`]. Set by the sender from the index's counters; moved into the owner's
/// tail in the transaction that deletes the project.
pub(super) const BACKUP_NAMED: TableDefinition<&str, &[u8]> = TableDefinition::new("backup_named");
/// Versions no longer named but still locked off-host, `{owner}\0{expiry_day:010}` →
/// [`super::Usage`]: each version in the row of the first UTC day boundary at or after its
/// upload + 30 days, so a row counts until `expiry_day` and never stops before a real lock.
/// Rows leave by expiry; an upload that never arrived is taken back out of its row
/// ([`super::Store::take_back_tail`]).
pub(super) const BACKUP_TAIL: TableDefinition<&str, &[u8]> = TableDefinition::new("backup_tail");
/// Off-host files already counted in [`BACKUP_TAIL`], `{project}\0{generation}\0{file_id}` →
/// the expiry of the tail row it went into (unix secs): what makes a replayed outbox a no-op.
/// Keyed by file, not segment: a resent segment is two locked files. Swept with that row.
pub(super) const BACKUP_TAIL_SEEN: TableDefinition<&str, u64> =
    TableDefinition::new("backup_tail_seen");
/// Bytes and files in flight, owner → [`super::Usage`]. Cleared at start-up: one worker, so
/// nothing is in flight before it runs.
pub(super) const BACKUP_RESERVED: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_reserved");
/// Each owner's last limit level, owner → [`super::LimitState`]: a transition fires once.
pub(super) const BACKUP_LIMIT_STATE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_limit_state");
/// Level transitions not yet delivered, `{seq:020}` → [`super::LimitNotice`]; the seq is
/// `limit_notice_seq` in [`BACKUP_STATE`].
pub(super) const BACKUP_LIMIT_NOTICES: TableDefinition<&str, &[u8]> =
    TableDefinition::new("backup_limit_notices");
/// What was taken in of the keeper's reports, one row → [`super::KeeperState`]; and the version of
/// the control-store copy sent last, which has no row in the catalogue.
pub(super) const KEEPER_STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("keeper_state");
/// Live projects by owner, `{owner}\0{project_id}` → empty: the files limit sums an owner's
/// quotas without scanning [`PROJECTS`]. Kept with the row's create and remove; reconciled at
/// open (`project_owners`).
pub(super) const PROJECTS_BY_OWNER: TableDefinition<&str, &[u8]> =
    TableDefinition::new("projects_by_owner");

// -- Slow storage tier (docs/cold-storage-tier-design.md) --

/// Each project's COMMITTED slow set, `project_id` → [`jkbase_common::config::SlowSet`] JSON.
/// Written only at a deploy's commit point (and put back by a refused deploy's undo); a
/// rollback never touches it. Kept out of the deployment tree so it doesn't follow `live`.
/// Absent = nothing slow. Purged on teardown.
pub(super) const SLOW_SETS: TableDefinition<&str, &[u8]> = TableDefinition::new("slow_sets");
/// Who may read each project's stored files, `project_id` → `access_map::AccessRow`: the map in
/// force, and beside it the one an activation staged. In force only while [`SERVED_DEPLOYMENTS`]
/// holds the id it names. Absent = every key private. Purged on teardown, and cleared on a new host: a restored copy may hold an older, wider map.
pub(super) const ACCESS_MAPS: TableDefinition<&str, &[u8]> = TableDefinition::new("access_maps");
/// Early-deletion ledger, `{owner}\0{write_day:010}\0{project_id}` → [`super::LedgerRow`]: slow
/// bytes deleted before their 30-day minimum, still counted until write time + 30 days. Keyed by
/// OWNER (the tenant, see [`super::ledger_owner`]) so it outlives the project. Never purged with
/// a project; rows leave only by expiry.
pub(super) const SLOW_LEDGER: TableDefinition<&str, &[u8]> = TableDefinition::new("slow_ledger");
/// Segments already counted in [`SLOW_LEDGER`], `{owner}\0{segment_id}` → expiry (unix secs):
/// what makes a retried record a no-op. Pruned at expiry, when a replay is a no-op anyway.
pub(super) const SLOW_LEDGER_SEEN: TableDefinition<&str, u64> = TableDefinition::new("slow_ledger_seen");
/// Remote objects to delete, `{target}\0{object}` → [`super::RemoteDelete`]. Outlives projects:
/// a deleted project's remote segments are handed over here before its directory goes.
pub(super) const REMOTE_DELETE_QUEUE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("remote_delete_queue");
/// The queue's claim order, `{target}\0{due:020}\0{object}` → empty. Exactly one row per
/// [`REMOTE_DELETE_QUEUE`] row, its `due` mirrored, written in the same transaction.
pub(super) const REMOTE_DELETE_DUE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("remote_delete_due");

/// What a build must be able to do to run on this store, name → [`super::StoreNeed`]
/// ([`jkbase_common::needs`]). Nothing removes a row by itself.
pub(super) const NEEDS: TableDefinition<&str, &[u8]> = TableDefinition::new("needs");

/// Managed mailboxes (docs/managed-mailboxes-design.md §8.1): project → [`super::MailboxPlane`].
pub(super) const MAILBOX_PLANE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mailbox_plane");
/// `{mbx_id}|{main address}` → [`super::Mailbox`]. Under the plane, so an address says nothing
/// about another customer's.
pub(super) const MAILBOXES: TableDefinition<&str, &[u8]> = TableDefinition::new("mailboxes");
/// `{mbx_id}|{seq, 16 hex}` → [`super::MailboxChangeEntry`].
pub(super) const MAILBOX_LOG: TableDefinition<&str, &[u8]> = TableDefinition::new("mailbox_log");
/// `{mbx_id}` or `{mbx_id}|{mailbox id}` → when it was purged, and for a plane what its VM may have
/// left on the host. Outlives the project.
pub(super) const MAILBOX_PURGED: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mailbox_purged");
/// `{mail domain}|{label}` → [`super::ServerName`]. An older build doesn't open it, and needn't.
pub(super) const MAILBOX_SERVER_NAMES: TableDefinition<&str, &[u8]> =
    TableDefinition::new("mailbox_server_names");

/// The CDN's zone pool (docs/cdn-operations.md): zone id, 20 digits → [`super::CdnZoneRow`]. The
/// only place the server learns a zone id from. A row is never removed: a zone never comes back.
pub(super) const CDN_ZONES: TableDefinition<&str, &[u8]> = TableDefinition::new("cdn_zones");
/// project → the zone assigned to it, written with [`CDN_ZONES`]. For the calls every file write
/// makes, nearly all of them for projects without one.
pub(super) const CDN_ZONE_OF_PROJECT: TableDefinition<&str, u64> =
    TableDefinition::new("cdn_zone_of_project");
/// project → [`super::CdnBudgetRow`].
pub(super) const CDN_BUDGETS: TableDefinition<&str, &[u8]> = TableDefinition::new("cdn_budgets");
/// `{zone id, 20 digits}|{YYYY-MM}` → [`super::CdnUsageRow`]. By zone, as a zone never changes
/// hands and a project's name does. Outlives the project: it is what the provider bills us.
pub(super) const CDN_USAGE: TableDefinition<&str, &[u8]> = TableDefinition::new("cdn_usage");
/// Zone id, 20 digits → what is still to be purged there ([`super::CdnPurges`]).
pub(super) const CDN_PURGES: TableDefinition<&str, &[u8]> = TableDefinition::new("cdn_purges");

/// [`super::Store::earlier_vms_since`] under one key, for VMs that an earlier release started.
pub(super) const EARLIER_VMS_SINCE: TableDefinition<&str, u64> =
    TableDefinition::new("earlier_vms_since");
/// project → until when the operator lets its VMs of that kind be ([`super::EarlierDeferral`]).
pub(super) const EARLIER_VM_DEFERRALS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("earlier_vm_deferrals");
/// VM id → until when one may run that was restored after the others' time was over, unix seconds.
pub(super) const EARLIER_VM_TERMS: TableDefinition<&str, u64> =
    TableDefinition::new("earlier_vm_terms");

/// Every `&str → &[u8]` table. [`super::Store::open`] creates them all and
/// [`super::Store::snapshot_to`] copies them all: a table missing here is neither made nor
/// known, so a copy that holds one is marked and no restore takes it.
pub(super) const BYTES_TABLES: &[TableDefinition<&str, &[u8]>] = &[
    PROJECTS,
    VM_ALLOCATIONS,
    RETIRED_SLOTS,
    TENANTS,
    API_TOKENS,
    SECRETS,
    SNAPSHOTS,
    DEPLOYMENTS,
    BUILDS,
    DOMAINS,
    WILDCARD_DOMAINS,
    PLATFORM_SECRETS,
    TENANT_ACME_ORDERS,
    SCHEDULES,
    USAGE,
    QUOTAS,
    QUOTA_STATUS,
    TENANT_QUOTAS,
    L4_EGRESS_LIMITS,
    REPO_TRIGGERS,
    ACCESS_KEYS,
    ACCESS_KEYS_BY_PROJECT,
    DB_ACCESS_KEYS,
    DB_ACCESS_KEYS_BY_PROJECT,
    DB_SPLICE,
    L4_TRANSIT,
    DB_ADMIN_TOKEN,
    DB_DEPLOYED_TIER,
    SERVED_DEPLOYMENTS,
    DB_BACKUPS,
    DB_BACKUPS_BY_PROJECT,
    DB_RESTORES,
    AUTH_SIGNING_KEYS,
    AUTH_ISSUER_KEYS,
    AUTH_ISSUER_KEYS_BY_PROJECT,
    MAIL_DOMAINS,
    MAIL_DOMAINS_BY_PROJECT,
    MAIL_DKIM_KEYS,
    MAIL_KEYS,
    MAIL_KEYS_BY_PROJECT,
    MAIL_OUTBOUND,
    MAIL_GLOBAL,
    MAIL_APPROVALS,
    MAIL_PROVISIONED,
    MAIL_SENDS,
    MAIL_SENDS_BY_PROJECT,
    MAIL_PROVIDER_IDS,
    MAIL_DAILY,
    MAIL_SUPPRESSION,
    MAIL_PERSONAL_BOUNCES,
    MAIL_SNS_SEEN,
    MAIL_INBOUND,
    MAIL_INBOUND_BY_PROJECT,
    MAIL_INBOUND_DAILY,
    MAIL_INBOUND_RESERVED,
    MAIL_INBOUND_SECRETS,
    MAIL_MK_STATE,
    MAIL_UNSUB_TOKENS,
    MAIL_UNSUB_TOKEN_INDEX,
    MAIL_UNSUB,
    MAIL_MK_LISTS,
    MAIL_MK_REACH,
    MAIL_MK_REACH_BY_TIME,
    MAIL_RESUB_QUEUE,
    MAIL_RESUB_PENDING,
    MAIL_CONFIRMS,
    MAIL_CONF_PROVIDER_IDS,
    MAIL_CONFIRM_TOKENS,
    MAIL_CONF_BLOCK,
    MAIL_BODY_COUNTS,
    MAIL_ADMIN_FLAGS,
    MAIL_TENANT_EVENTS,
    MAIL_TENANT_EVENT_SEQ,
    HOSTS,
    PORT_ALLOCATIONS,
    PORT_QUARANTINE,
    PROJECT_TOMBSTONES,
    PROJECT_DATA_KEYS,
    SLOW_SETS,
    ACCESS_MAPS,
    SLOW_LEDGER,
    REMOTE_DELETE_QUEUE,
    REMOTE_DELETE_DUE,
    BACKUP_ITEMS,
    BACKUP_ITEMS_BY_PROJECT,
    BACKUP_COPIES,
    BACKUP_COPIES_SENT,
    BACKUP_RETIRE_PENDING,
    BACKUP_COPIES_BY_RECORD,
    BACKUP_NAMED,
    BACKUP_TAIL,
    BACKUP_RESERVED,
    BACKUP_LIMIT_STATE,
    BACKUP_LIMIT_NOTICES,
    KEEPER_STATE,
    PROJECTS_BY_OWNER,
    DB_INCARNATIONS,
    NEEDS,
    MAILBOX_PLANE,
    MAILBOXES,
    MAILBOX_LOG,
    MAILBOX_PURGED,
    MAILBOX_SERVER_NAMES,
    CDN_ZONES,
    CDN_BUDGETS,
    CDN_USAGE,
    CDN_PURGES,
    EARLIER_VM_DEFERRALS,
];

/// Every `&str → u64` table (see [`BYTES_TABLES`]).
pub(super) const U64_TABLES: &[TableDefinition<&str, u64>] = &[
    CLAIM_GENERATIONS,
    DEPLOY_VERSION_HWM,
    SLOW_LEDGER_SEEN,
    BACKUP_STATE,
    INDEX_BACKUP_CONFIRMED,
    BACKUP_TAIL_SEEN,
    CDN_ZONE_OF_PROJECT,
    EARLIER_VMS_SINCE,
    EARLIER_VM_TERMS,
];
