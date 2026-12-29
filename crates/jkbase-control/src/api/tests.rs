use super::db::hardlink_clone_dir;
use super::{check_build_limits, ct_eq, resolve_quota, SetQuotaRequest};
use axum::http::StatusCode;
use crate::store::{QuotaLimits, DEFAULT_QUOTA};

const GIB: u64 = 1 << 30;

// A partial quota update must PRESERVE the caps the caller didn't pass, not reset
// them to 0. This is the prod footgun (2026-07-02): `--set-bandwidth-gib 1024` under
// `--admin-token` briefly zeroed an untouched storage cap.
#[test]
fn partial_quota_set_preserves_unspecified_caps() {
    // A project carrying an admin-granted storage cap ABOVE the platform default.
    let current = QuotaLimits {
        storage_bytes_max: 100 * GIB,
        bandwidth_bytes_per_month: 50 * GIB,
        build_seconds_per_month: 4242,
        max_objects: 5000,
        max_buckets: 9,
        build_mem_mib: Some(8192),
        build_timeout_secs: Some(2700),
        build_vcpus: Some(8),
        mail_sent_per_day: 4000,
        mail_queued_bytes_max: 1 << 20,
        mail_received_per_day: 2000,
        slow_storage_bytes_max: 7 * GIB,
        slow_read_bytes_per_month: 3 * GIB,
        files_requests_per_sec: None,
        files_downloads: None,
    };

    // Admin raises ONLY bandwidth (above default); every other cap omitted.
    let req = SetQuotaRequest {
        bandwidth_bytes_per_month: Some(200 * GIB),
        ..Default::default()
    };
    let out = resolve_quota(&req, &current, true);
    assert_eq!(out.bandwidth_bytes_per_month, 200 * GIB, "admin may raise it");
    // The untouched caps are preserved — NOT zeroed (the bug), NOT clamped to default.
    assert_eq!(out.storage_bytes_max, current.storage_bytes_max);
    assert_eq!(out.build_seconds_per_month, current.build_seconds_per_month);
    assert_eq!(out.max_objects, current.max_objects);
    assert_eq!(out.max_buckets, current.max_buckets);
    assert_eq!(out.build_mem_mib, current.build_mem_mib);
    assert_eq!(out.slow_storage_bytes_max, current.slow_storage_bytes_max);
    assert_eq!(out.slow_read_bytes_per_month, current.slow_read_bytes_per_month);
    assert_eq!(out.build_timeout_secs, current.build_timeout_secs);
    assert_eq!(out.build_vcpus, current.build_vcpus);

    // A non-admin tenant partial set: the omitted (admin-granted, above-default)
    // storage cap is preserved, NOT clawed back to the default; the passed cap clamps.
    let req_tenant = SetQuotaRequest {
        bandwidth_bytes_per_month: Some(u64::MAX),
        ..Default::default()
    };
    let out2 = resolve_quota(&req_tenant, &current, false);
    assert_eq!(
        out2.storage_bytes_max, current.storage_bytes_max,
        "omitted cap kept as current, not reset to default"
    );
    assert_eq!(
        out2.bandwidth_bytes_per_month, DEFAULT_QUOTA.bandwidth_bytes_per_month,
        "a tenant's explicitly-passed cap is clamped to the platform default"
    );
}

// A tenant asking for MORE than it has must never end up with LESS. plotweb (2026-12-12..14)
// held a 400-minute admin grant over the 200-minute default; its owner asked for more and the
// clamp-to-default wrote 200, which `jkbase quota` then showed and the build gate enforced.
#[test]
fn tenant_raise_never_lowers_an_admin_grant() {
    let default = DEFAULT_QUOTA.build_seconds_per_month;
    let build = |v| SetQuotaRequest {
        build_seconds_per_month: Some(v),
        ..Default::default()
    };
    let granted = QuotaLimits {
        build_seconds_per_month: default * 3,
        ..DEFAULT_QUOTA
    };
    let set = |v, current: &QuotaLimits| resolve_quota(&build(v), current, false).build_seconds_per_month;

    assert_eq!(set(u64::MAX, &granted), default * 3, "a raise past the grant keeps the grant");
    assert_eq!(set(default * 2, &granted), default * 2, "lowering within a grant is honoured");
    assert_eq!(set(60, &granted), 60);
    // Without a grant the ceiling is the default, both from the default and from a restriction.
    assert_eq!(set(u64::MAX, &DEFAULT_QUOTA), default);
    let restricted = QuotaLimits {
        build_seconds_per_month: 150 * 60,
        ..DEFAULT_QUOTA
    };
    assert_eq!(set(u64::MAX, &restricted), default, "a restriction can be lifted to the default");
    assert_eq!(set(100 * 60, &restricted), 100 * 60);
    // The same rule holds for every cap, not only build minutes.
    let big = QuotaLimits {
        storage_bytes_max: 64 * GIB,
        ..DEFAULT_QUOTA
    };
    let storage = SetQuotaRequest {
        storage_bytes_max: Some(u64::MAX),
        ..Default::default()
    };
    assert_eq!(resolve_quota(&storage, &big, false).storage_bytes_max, 64 * GIB);
}

// The platform default: 1000 build-minutes a month (raised from 200 on 2026-12-14, when
// Rust targets were measured at ~6–9 min each).
#[test]
fn default_build_quota_is_1000_minutes() {
    assert_eq!(DEFAULT_QUOTA.build_seconds_per_month, 1000 * 60);
}

// The wire contract the CLI now relies on: a partial JSON body (only the passed caps)
// deserializes with every untouched cap as `None`, so the merge preserves them.
#[test]
fn partial_quota_body_deserializes_untouched_caps_as_none() {
    let req: SetQuotaRequest =
        serde_json::from_str(r#"{"bandwidth_bytes_per_month": 1099511627776}"#).unwrap();
    assert_eq!(req.bandwidth_bytes_per_month, Some(1099511627776));
    assert_eq!(req.storage_bytes_max, None);
    assert_eq!(req.build_seconds_per_month, None);
    assert_eq!(req.max_objects, None);
    assert_eq!(req.max_buckets, None);

    let current = QuotaLimits {
        storage_bytes_max: 100 * GIB,
        ..DEFAULT_QUOTA
    };
    let out = resolve_quota(&req, &current, true);
    assert_eq!(out.storage_bytes_max, 100 * GIB, "untouched cap preserved");
    assert_eq!(out.bandwidth_bytes_per_month, 1099511627776);
}

#[test]
fn build_failure_log_summary_is_one_bounded_line() {
    assert_eq!(super::log_summary("a: b\nlog tail"), "a: b");
    let long = "x".repeat(1000);
    let s = super::log_summary(&long);
    assert_eq!(s.chars().count(), super::LOG_SUMMARY_MAX + 1);
    assert!(s.ends_with('…'));
    assert_eq!(super::log_summary(""), "");
}

// Build memory spends shared host RAM: a tenant can't touch it (refused, not dropped);
// an admin may set it within the typo-guard range or clear it with 0.
#[test]
fn build_mem_is_admin_only_range_checked_and_clearable() {
    use crate::store::{BUILD_MEM_MIB_MAX, BUILD_MEM_MIB_MIN};
    let req = |v| SetQuotaRequest {
        build_mem_mib: Some(v),
        ..Default::default()
    };
    assert!(!req(8192).is_empty(), "a build-mem-only body is not a no-op");
    assert_eq!(
        check_build_limits(&req(8192), false).unwrap_err().0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        check_build_limits(&req(0), false).unwrap_err().0,
        StatusCode::FORBIDDEN,
        "a tenant can't clear an admin grant either"
    );
    for ok in [0, BUILD_MEM_MIB_MIN, 8192, BUILD_MEM_MIB_MAX] {
        assert!(check_build_limits(&req(ok), true).is_ok(), "{ok}");
    }
    for bad in [1, BUILD_MEM_MIB_MIN - 1, BUILD_MEM_MIB_MAX + 1] {
        assert_eq!(
            check_build_limits(&req(bad), true).unwrap_err().0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    assert!(check_build_limits(&SetQuotaRequest::default(), false).is_ok());

    let granted = QuotaLimits {
        build_mem_mib: Some(8192),
        ..DEFAULT_QUOTA
    };
    assert_eq!(resolve_quota(&req(12288), &DEFAULT_QUOTA, true).build_mem_mib, Some(12288));
    assert_eq!(resolve_quota(&req(0), &granted, true).build_mem_mib, None, "0 clears");
    // A tenant's write of OTHER caps leaves the admin grant alone.
    let other = SetQuotaRequest {
        max_buckets: Some(5),
        ..Default::default()
    };
    assert_eq!(resolve_quota(&other, &granted, false).build_mem_mib, Some(8192));
    // Overrides stored before the field existed read back as "host default".
    let old: QuotaLimits = serde_json::from_str(
        r#"{"storage_bytes_max":1,"bandwidth_bytes_per_month":2}"#,
    )
    .unwrap();
    assert_eq!(old.build_mem_mib, None);
}

// Build timeout and vCPUs follow build memory's rules: admin-only (a tenant body carrying
// either is refused, even a clear), range-checked, `0` clears, and a write of any other
// field (tenant or admin) leaves them alone.
#[test]
fn build_timeout_and_vcpus_are_admin_only_range_checked_and_clearable() {
    use crate::store::{
        BUILD_TIMEOUT_SECS_MAX, BUILD_TIMEOUT_SECS_MIN, BUILD_VCPUS_MAX, BUILD_VCPUS_MIN,
    };
    let timeout = |v| SetQuotaRequest {
        build_timeout_secs: Some(v),
        ..Default::default()
    };
    let vcpus = |v| SetQuotaRequest {
        build_vcpus: Some(v),
        ..Default::default()
    };
    assert!(!timeout(3600).is_empty() && !vcpus(8).is_empty(), "not no-ops");
    for r in [timeout(3600), timeout(0), vcpus(8), vcpus(0)] {
        let (status, msg) = check_build_limits(&r, false).unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(msg.contains("platform operator"), "{msg}");
    }
    // A tenant body mixing an allowed cap with an admin-only field is refused whole.
    let mixed = SetQuotaRequest {
        max_buckets: Some(5),
        build_vcpus: Some(2),
        ..Default::default()
    };
    assert_eq!(check_build_limits(&mixed, false).unwrap_err().0, StatusCode::FORBIDDEN);

    for ok in [0, BUILD_TIMEOUT_SECS_MIN, 2700, BUILD_TIMEOUT_SECS_MAX] {
        assert!(check_build_limits(&timeout(ok), true).is_ok(), "{ok}");
    }
    for bad in [1, 900, BUILD_TIMEOUT_SECS_MIN - 1, BUILD_TIMEOUT_SECS_MAX + 1] {
        let (status, msg) = check_build_limits(&timeout(bad), true).unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(msg.starts_with("build_timeout_secs "), "{msg}");
    }
    for ok in [0, BUILD_VCPUS_MIN, 8, BUILD_VCPUS_MAX] {
        assert!(check_build_limits(&vcpus(ok), true).is_ok(), "{ok}");
    }
    for bad in [BUILD_VCPUS_MAX + 1, 64, u32::MAX] {
        let (status, msg) = check_build_limits(&vcpus(bad), true).unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(msg.starts_with("build_vcpus "), "{msg}");
    }

    let granted = QuotaLimits {
        build_mem_mib: Some(8192),
        build_timeout_secs: Some(2700),
        build_vcpus: Some(8),
        ..DEFAULT_QUOTA
    };
    let out = resolve_quota(&timeout(3600), &granted, true);
    assert_eq!(out.build_timeout_secs, Some(3600));
    assert_eq!((out.build_mem_mib, out.build_vcpus), (Some(8192), Some(8)), "others kept");
    let out = resolve_quota(&vcpus(16), &granted, true);
    assert_eq!(out.build_vcpus, Some(16));
    assert_eq!((out.build_mem_mib, out.build_timeout_secs), (Some(8192), Some(2700)));
    assert_eq!(resolve_quota(&timeout(0), &granted, true).build_timeout_secs, None, "0 clears");
    assert_eq!(resolve_quota(&vcpus(0), &granted, true).build_vcpus, None, "0 clears");
    let other = SetQuotaRequest {
        max_buckets: Some(5),
        ..Default::default()
    };
    let out = resolve_quota(&other, &granted, false);
    assert_eq!((out.build_timeout_secs, out.build_vcpus), (Some(2700), Some(8)));
    // Overrides stored before the fields existed read back as "host default".
    let old: QuotaLimits = serde_json::from_str(
        r#"{"storage_bytes_max":1,"bandwidth_bytes_per_month":2,"build_mem_mib":8192}"#,
    )
    .unwrap();
    assert_eq!((old.build_timeout_secs, old.build_vcpus), (None, None));
    assert_eq!(old.build_mem_mib, Some(8192));
    // The wire names the CLI sends.
    let req: SetQuotaRequest =
        serde_json::from_str(r#"{"build_timeout_secs":3600,"build_vcpus":8}"#).unwrap();
    assert_eq!((req.build_timeout_secs, req.build_vcpus), (Some(3600), Some(8)));
}

// A restart relaunches the CURRENT live version (to re-inject secrets) and
// fails closed when the project has never been deployed.
#[test]
fn plan_restart_targets_current_version_or_fails_closed() {
    use super::{plan_restart, RestartError};
    use crate::store::{Project, ProjectState};

    let mk = |current_version| Project {
        id: "app".into(),
        name: "app".into(),
        tenant_id: Some("t1".into()),
        current_version,
        state: ProjectState::Active,
        vm_ip: None,
        domains: vec![],
        generation: None,
    };

    // A deployed project restarts its current live version — never a rebuild
    // or a version change.
    assert_eq!(plan_restart(&mk(Some(7))), Ok(7));

    // Nothing deployed yet ⇒ there's no server to restart.
    assert_eq!(plan_restart(&mk(None)), Err(RestartError::NoDeployment));
}

#[test]
fn l4_pin_validates_conflicts_placeholder_and_move() {
    use super::{plan_l4_pin, L4PinError};
    use crate::store::PortAllocation;

    let mk = |proj: &str, name: &str, ext: u16| PortAllocation {
        project_id: proj.into(),
        name: name.into(),
        proto: "udp".into(),
        external_port: ext,
        guest_port: 9987,
        agent_udp_port: 40000,
        pinned: false,
        host_id: String::new(),
        placement_epoch: 0,
    };

    // Zero / reserved platform ports are rejected.
    for p in [0u16, 80, 443] {
        assert!(matches!(
            plan_l4_pin(None, &[], "p", "voice", p),
            Err(L4PinError::ReservedPort(q)) if q == p
        ));
    }

    // A port held by ANOTHER (project, name) is a conflict — a pin never evicts it.
    let others = vec![mk("other", "voice", 9987)];
    assert!(matches!(
        plan_l4_pin(None, &others, "p", "voice", 9987),
        Err(L4PinError::Conflict(9987))
    ));

    // Pre-deploy pin: placeholder (guest/transit = 0), pinned, nothing to quarantine.
    let (alloc, q) = plan_l4_pin(None, &[], "p", "voice", 9987).unwrap();
    assert_eq!((alloc.external_port, alloc.pinned), (9987, true));
    assert_eq!((alloc.guest_port, alloc.agent_udp_port), (0, 0));
    assert_eq!(q, None);

    // Post-deploy pin MOVING a port: preserve tenant fields, quarantine the old port.
    let cur = mk("p", "voice", 25000);
    let (alloc, q) = plan_l4_pin(Some(&cur), std::slice::from_ref(&cur), "p", "voice", 9987)
        .unwrap();
    assert_eq!(alloc.external_port, 9987);
    assert!(alloc.pinned);
    assert_eq!(alloc.guest_port, 9987, "tenant guest_port preserved");
    assert_eq!(alloc.agent_udp_port, 40000, "transit port preserved");
    assert_eq!(q, Some(25000), "moved-from public port quarantined");

    // Re-pinning to the SAME port is idempotent — no quarantine, no self-conflict.
    let same = mk("p", "voice", 9987);
    let (_, q) = plan_l4_pin(Some(&same), std::slice::from_ref(&same), "p", "voice", 9987)
        .unwrap();
    assert_eq!(q, None);
}

// The set handler rejects a body that carries no cap (would write a no-op override),
// and serde rejects a misspelled cap rather than silently dropping it.
#[test]
fn empty_and_mistyped_quota_bodies_are_rejected() {
    let empty: SetQuotaRequest = serde_json::from_str("{}").unwrap();
    assert!(empty.is_empty(), "an empty body sets nothing → rejected by the handler");

    let full: SetQuotaRequest =
        serde_json::from_str(r#"{"storage_bytes_max": 1}"#).unwrap();
    assert!(!full.is_empty());

    // A typo'd cap name is a deserialize error (deny_unknown_fields), not a silent drop.
    assert!(serde_json::from_str::<SetQuotaRequest>(r#"{"storage_gib": 50}"#).is_err());
}

#[test]
fn ct_eq_matches_only_identical_bytes() {
    assert!(ct_eq(b"s3cr3t-admin-token", b"s3cr3t-admin-token"));
    assert!(!ct_eq(b"s3cr3t-admin-token", b"s3cr3t-admin-toker")); // last byte
    assert!(!ct_eq(b"s3cr3t-admin-token", b"S3cr3t-admin-token")); // first byte
    assert!(!ct_eq(b"short", b"longer-token")); // length mismatch
    assert!(!ct_eq(b"", b"x"));
    assert!(ct_eq(b"", b"")); // both empty
}

// The load-bearing safety property of the schema-only redeploy: cloning a version
// hard-links its (large, immutable) artifacts, but the schema-apply's remove-then-write
// MUST NOT mutate the prior version through the shared inode.
#[test]
fn hardlink_clone_shares_inodes_but_remove_then_write_isolates() {
    use std::os::unix::fs::MetadataExt;
    let base = std::env::temp_dir().join(format!("jkb-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (src, dst) = (base.join("v1"), base.join("v2"));
    std::fs::create_dir_all(src.join("_database")).unwrap();
    std::fs::create_dir_all(src.join("_layers")).unwrap();
    std::fs::write(src.join("_database/schema.rhype"), b"type User { name: String }").unwrap();
    std::fs::write(src.join("_layers/blob.erofs"), b"BLOBDATA").unwrap();
    std::fs::write(src.join("_database.json"), br#"{"engine":"rhypedb"}"#).unwrap();

    hardlink_clone_dir(&src, &dst).unwrap();

    // The erofs blob is hard-linked — same inode, no bytes duplicated on disk.
    let (a, b) = (
        std::fs::metadata(src.join("_layers/blob.erofs")).unwrap(),
        std::fs::metadata(dst.join("_layers/blob.erofs")).unwrap(),
    );
    assert_eq!(a.ino(), b.ino(), "blob should be hard-linked");

    // Remove-then-write the schema in the CLONE, exactly as db_schema_apply does.
    let schema_dst = dst.join("_database/schema.rhype");
    std::fs::remove_file(&schema_dst).unwrap();
    std::fs::write(&schema_dst, b"type User { name: String age: Int }").unwrap();

    // The SOURCE version's schema is UNTOUCHED (remove broke the hard-link first).
    assert_eq!(
        std::fs::read(src.join("_database/schema.rhype")).unwrap(),
        b"type User { name: String }",
        "source schema must not be mutated by the clone's schema swap"
    );
    // The shared blob is still shared + intact.
    assert_eq!(
        std::fs::metadata(src.join("_layers/blob.erofs")).unwrap().ino(),
        std::fs::metadata(dst.join("_layers/blob.erofs")).unwrap().ino(),
    );
    let _ = std::fs::remove_dir_all(&base);
}
