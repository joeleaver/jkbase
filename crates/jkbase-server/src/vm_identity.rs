//! Per-VM identity for the dedicated-DB-VM model (P2).
//!
//! A project may run up to two Firecrackers: its **App VM** (the tenant's server / site /
//! functions) and — opt-in via `[database] tier = "dedicated"` — a sibling **DB VM** that runs
//! only rhypedb. The two are distinguished by a [`VmRole`] and share nothing on disk or in the
//! platform maps. See `docs/managed-rhypedb-p2-design.md` §7.1.
//!
//! ## The one threading rule
//! - **Base `project_id`** keys the *deployment / store / routes / quota*: `hosting/<id>/live`,
//!   `store.get_project`, quota, active domains, `db-backups/<id>`. The DB VM has **no**
//!   `hosting/<id>.db/` — it reuses the app's deployment tree.
//! - **Rendered [`vm_id`]** keys *per-VM-instance* state: the 5 `PlatformState` maps, `run/<id>`,
//!   `snapshots/<id>`, `content-images/<id>.ext4`, the data disk `<id>.img` + lease scope, the
//!   runtime cgroup leaf, the FC api-sock, the `VmAllocation` row, and `run/<id>/handoff.json`.
//!
//! The **App role renders to the bare `project_id`**, so every pre-existing single-VM path is
//! byte-identical (zero migration for the whole GA fleet); the DB VM is a purely additive `…​.db`
//! keyspace that never existed before.
//!
//! The **mail VM** (`{id}.mail`) is a third, for projects with managed mailboxes: no deployment, no
//! routes, jailed, and its files under `mail/` ([`jkbase_common::vm_paths`]).
//!
//! ## Roles
//! Everything that differs between a project's VMs is an exhaustive `match` on [`VmRole`], here or
//! where it is decided, so that a new role stops the build at each of them. Don't compare roles
//! with `==`. See [`jkbase_common::vm_role`].

pub use jkbase_common::vm_role::{VmRole, base_project_id, split_vm_id, vm_id};

/// Whether the proxy may route to a VM of this role: a routing-table entry `foo.db` would be
/// reachable by anyone through a `foo.db.jkbase.app` Host. One that isn't routed is reached
/// host-mediated only, at its allocation's address.
pub fn proxy_routed(role: VmRole) -> bool {
    match role {
        VmRole::App => true,
        VmRole::Db | VmRole::Mail => false,
    }
}

/// Whether a VM of this role runs what the project deployed: with none of that left, it can't wake
/// and the project needs a redeploy.
pub fn runs_deployment(role: VmRole) -> bool {
    match role {
        VmRole::App | VmRole::Db => true,
        VmRole::Mail => false,
    }
}

/// Whether the watchdog restarts a VM of this role: the owner-facing restart relaunches the base
/// project, which a wedged DB VM alone doesn't warrant.
pub fn restarted_by_watchdog(role: VmRole) -> bool {
    match role {
        VmRole::App => true,
        VmRole::Db | VmRole::Mail => false,
    }
}

/// Whether a deploy of the project (re)boots its VM of this role, and so has to settle that VM's
/// state when it fails.
pub fn booted_by_deploy(role: VmRole) -> bool {
    match role {
        VmRole::App | VmRole::Db => true,
        VmRole::Mail => false,
    }
}

/// Whether the wake of a VM of this role that has no allocation deploys its project anew. Only the
/// project's own deploy boots a VM beside the app's: whoever holds such a VM's lock may not ask for
/// the app's ([`crate::vm_lock`]).
pub fn deployed_by_wake(role: VmRole) -> bool {
    match role {
        VmRole::App => true,
        VmRole::Db | VmRole::Mail => false,
    }
}

/// A VM's Firecracker machine sizing (vCPUs + RAM MiB). Threaded through deploy / wake / hibernate
/// so a project's App and DB VMs boot — and snapshot/restore — at their own size. The **hibernate
/// snapshot size MUST equal the restore size** or the mem file won't map; both are sourced from
/// [`vm_size_for`] keyed by the same [`VmRole`], so they can't drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmSize {
    pub vcpu_count: u32,
    pub mem_size_mib: u32,
}

/// The App VM's historical fixed sizing (3072 MiB / 4 vCPU) — UNCHANGED, so every pre-existing
/// snapshot restores byte-identical and no running app VM is resized.
pub const APP_VM_SIZE: VmSize = VmSize {
    vcpu_count: 4,
    mem_size_mib: 3072,
};

/// The dedicated DB VM's lean floor (1024 MiB / 1 vCPU). RhypeDB runs lean (ONNX dropped);
/// `@vectorize` schemas may want more later. Proven bootable at the orch layer (512/1) and in the
/// managed-DB smokes (1024/2). Joe's decision #5.
pub const DB_VM_SIZE: VmSize = VmSize {
    vcpu_count: 1,
    mem_size_mib: 1024,
};

/// The mail VM (512 MiB / 1 vCPU). Its jail's memory limit is this plus the VMM's own
/// ([`crate::vm_launch`]).
pub const MAIL_VM_SIZE: VmSize = VmSize {
    vcpu_count: 1,
    mem_size_mib: jkbase_common::mailbox::MAIL_VM_MEM_MIB,
};

/// The [`VmSize`] for `role`: App keeps its historical fixed size; Db gets the lean floor.
pub fn vm_size_for(role: VmRole) -> VmSize {
    match role {
        VmRole::App => APP_VM_SIZE,
        VmRole::Db => DB_VM_SIZE,
        VmRole::Mail => MAIL_VM_SIZE,
    }
}

/// The ERE `pkill -f` pattern anchoring the Firecracker api-sock path segment for a rendered
/// `vm_id` (`/{id}/firecracker\.sock`). The rendered id can contain a literal `.` (the DB `.db`
/// suffix), which is an ERE metacharacter: left unescaped, `foo.db` would match
/// `/fooadb/firecracker.sock` and SIGKILL a **different** tenant's Firecracker (cross-tenant
/// kill). Every `.` in the id is escaped so the segment matches literally. (Base ids are
/// `[a-z0-9-]` with no ERE metacharacters; the role suffix's `.` is the only one.)
pub fn fc_sock_pkill_pattern(id: &str) -> String {
    format!("/{}/firecracker\\.sock", id.replace('.', "\\."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkill_pattern_escapes_the_db_dot() {
        // App id: unchanged from the historical pattern.
        assert_eq!(fc_sock_pkill_pattern("foo"), "/foo/firecracker\\.sock");
        // DB id: the `.` is escaped so it can't wildcard-match a sibling tenant.
        assert_eq!(
            fc_sock_pkill_pattern("foo.db"),
            "/foo\\.db/firecracker\\.sock"
        );
        // The escaped pattern must NOT be a regex that matches a different literal segment.
        // `foo\.db` matches only `foo.db`, never `fooadb`.
        assert!(!fc_sock_pkill_pattern("foo.db").contains("/foo.db/"));
    }

    /// The answers per role, spelled out: a role given another's would fail here.
    #[test]
    fn what_each_role_may_and_gets() {
        for role in VmRole::ALL {
            let (routed, runs, watched, deployed, by_wake, size) = match role {
                VmRole::App => (true, true, true, true, true, (4, 3072)),
                VmRole::Db => (false, true, false, true, false, (1, 1024)),
                VmRole::Mail => (false, false, false, false, false, (1, 512)),
            };
            assert_eq!(proxy_routed(*role), routed, "{role:?}");
            assert_eq!(runs_deployment(*role), runs, "{role:?}");
            assert_eq!(restarted_by_watchdog(*role), watched, "{role:?}");
            assert_eq!(booted_by_deploy(*role), deployed, "{role:?}");
            assert_eq!(deployed_by_wake(*role), by_wake, "{role:?}");
            let s = vm_size_for(*role);
            assert_eq!((s.vcpu_count, s.mem_size_mib), size, "{role:?}");
        }
    }
}
