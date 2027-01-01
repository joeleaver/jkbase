use super::*;
use jkbase_backup::ItemKind;
use jkbase_seal::{HostKey, Identity};
use redb::TableHandle;
use std::collections::HashMap;

fn row(store: &Store, id: &str) -> StoredDataKey {
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(PROJECT_DATA_KEYS).unwrap();
    serde_json::from_slice(t.get(id).unwrap().unwrap().value()).unwrap()
}

fn put_row(store: &Store, id: &str, row: &StoredDataKey) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(PROJECT_DATA_KEYS)
        .unwrap()
        .insert(id, serde_json::to_vec(row).unwrap().as_slice())
        .unwrap();
    txn.commit().unwrap();
}

fn put_raw(store: &Store, def: TableDefinition<&str, &[u8]>, key: &str, value: &[u8]) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(def).unwrap().insert(key, value).unwrap();
    txn.commit().unwrap();
}

fn rows_in(store: &Store, def: TableDefinition<&str, &[u8]>) -> usize {
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(def).unwrap();
    t.iter().unwrap().count()
}

/// Register `id` with a data key under `host`.
fn keyed(store: &Store, id: &str, host: &HostKey, recovery: &Identity) -> String {
    project(store, id, "t");
    let g = store.project_generation(id).unwrap().unwrap();
    store
        .ensure_project_data_key(id, &g, host, &recovery.to_public())
        .unwrap();
    g
}

/// A host key and what a restore is given to get it.
fn host_file(dir: &Path) -> (HostKey, impl Fn() -> Result<HostKey> + use<>) {
    let path = dir.join("host.key");
    let key = HostKey::create_file(&path).unwrap();
    (key, move || Ok(HostKey::load(&path)?))
}

#[test]
fn every_key_moves_to_the_new_host_key_and_keeps_its_state() {
    let (store, _p) = tmp_db();
    let dir = tempfile::tempdir().unwrap();
    let (old, recovery) = (HostKey::generate(), Identity::generate());
    let (new, load) = host_file(dir.path());
    let ids: Vec<String> = (0..40).map(|i| format!("p{i}")).collect();
    let room = |q| TenantQuotaLimits {
        projects_max: 40,
        ..q
    };
    store.update_tenant_quota("t", room).unwrap();
    for id in &ids[..39] {
        keyed(&store, id, &old, &recovery);
    }
    let sent = store.pending_project_data_keys().unwrap();
    store.confirm_project_data_keys(&sent).unwrap();
    let g = keyed(&store, &ids[39], &old, &recovery);
    let before: Vec<_> = ids.iter().map(|id| row(&store, id)).collect();
    assert!(store.verify_host_wrappings(&recovery, &new).is_err());

    let moved = store.move_to_new_host(&recovery, load).unwrap();
    assert_eq!(moved.data_keys, 40);
    assert_eq!(store.verify_host_wrappings(&recovery, &new).unwrap(), 40);
    assert!(store.verify_host_wrappings(&recovery, &old).is_err());
    for (id, was) in ids.iter().zip(before) {
        let now = row(&store, id);
        assert_ne!(now.host_wrapped, was.host_wrapped);
        let host_wrapped = was.host_wrapped.clone();
        let same = StoredDataKey {
            host_wrapped,
            ..now
        };
        assert_eq!(
            serde_json::to_string(&same).unwrap(),
            serde_json::to_string(&was).unwrap()
        );
    }
    // Still not to be used before a copy holds it.
    assert_eq!(store.pending_project_data_keys().unwrap().len(), 1);
    assert!(matches!(
        store.project_data_key("p39", &g, &new).unwrap(),
        DataKeyState::Pending { .. }
    ));
}

#[test]
fn one_key_that_does_not_open_stops_everything_before_a_host_key_is_made() {
    let (store, _p) = tmp_db();
    let (old, recovery) = (HostKey::generate(), Identity::generate());
    for id in ["a", "b", "c"] {
        keyed(&store, id, &old, &recovery);
    }
    // Another project's wrapping: whole, but bound to that one.
    let good = row(&store, "b");
    let swapped = StoredDataKey {
        recovery_wrapped: row(&store, "a").recovery_wrapped,
        ..good.clone()
    };
    put_row(&store, "b", &swapped);
    put_raw(&store, HOSTS, "h", b"{}");
    let refused = |recovery: &Identity| {
        let e = store
            .move_to_new_host(recovery, || panic!("asked for a host key"))
            .unwrap_err();
        assert_eq!(rows_in(&store, HOSTS), 1, "nothing was written");
        format!("{e:#}")
    };
    let e = refused(&recovery);
    assert!(e.contains("1 of 3 data keys"), "{e}");
    assert!(e.contains("data key for b"), "{e}");
    let e = refused(&Identity::generate());
    assert!(e.contains("3 of 3 data keys"), "{e}");

    // The host key failing writes nothing either.
    put_row(&store, "b", &good);
    let e = store
        .move_to_new_host(&recovery, || anyhow::bail!("no such directory"))
        .unwrap_err();
    assert!(e.to_string().contains("no such directory"));
    assert_eq!(rows_in(&store, HOSTS), 1);
    assert_eq!(store.verify_host_wrappings(&recovery, &old).unwrap(), 3);
}

#[test]
fn a_host_wrapping_of_another_key_is_found() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let g = keyed(&store, "a", &host, &recovery);
    let first = row(&store, "a");
    assert_eq!(store.verify_host_wrappings(&recovery, &host).unwrap(), 1);
    // Another data key, wrapped by the right host key for the very same row.
    let id = jkbase_seal::DataKeyId::from_hex(&first.key_id).unwrap();
    let ctx = jkbase_seal::wrap::KeyContext {
        project_id: "a",
        project_generation: &g,
        key_id: &id,
    };
    let other = jkbase_seal::wrap::for_host(&host, &jkbase_seal::DataKey::generate(), ctx);
    let host_wrapped = base64::engine::general_purpose::STANDARD.encode(other);
    put_row(
        &store,
        "a",
        &StoredDataKey {
            host_wrapped,
            ..first
        },
    );
    let e = store.verify_host_wrappings(&recovery, &host).unwrap_err();
    assert!(e.to_string().contains("another key"), "{e}");
}

fn now() -> u64 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    t.unwrap().as_secs()
}

fn build(id: u64, phase: BuildPhase) -> BuildRecord {
    serde_json::from_value(serde_json::json!({
        "project_id": "ran", "build_id": id, "phase": phase,
        "targets": [{"name": "web", "kind": "server", "phase": phase}],
        "created_at": 1, "updated_at": 1,
    }))
    .unwrap()
}

/// What a move does to a table's rows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    /// Every row goes.
    Cleared,
    /// Every row stays as it is.
    Kept,
    /// Some rows change, as the tests below say.
    Rewritten,
}

/// Every table there is, by name. A new one is put here by hand, whoever adds it having asked
/// whether its rows still hold on another machine.
const FATES: &[(&str, Fate)] = {
    use Fate::*;
    &[
        // About the lost machine, or files that were only there.
        ("vm_allocations", Cleared),
        ("retired_slots", Cleared),
        ("hosts", Cleared),
        ("snapshots", Cleared),
        ("served_deployments", Cleared),
        ("deployments", Cleared),
        ("db_backups", Cleared),
        ("db_backups_by_project", Cleared),
        ("db_restores", Cleared),
        ("access_maps", Cleared),
        ("backup_reserved", Cleared),
        ("earlier_vms_since", Cleared),
        ("earlier_vm_deferrals", Cleared),
        ("earlier_vm_terms", Cleared),
        ("projects", Rewritten),
        ("builds", Rewritten),
        ("port_allocations", Rewritten),
        ("deploy_version_hwm", Rewritten),
        ("project_data_keys", Rewritten),
        ("db_incarnations", Rewritten),
        ("backup_state", Rewritten),
        ("backup_items", Rewritten),
        ("backup_named", Rewritten),
        ("backup_tail", Rewritten),
        // The tenants' own, the platform's, or about what a provider holds.
        ("tenants", Kept),
        ("api_tokens", Kept),
        ("secrets", Kept),
        ("domains", Kept),
        ("wildcard_domains", Kept),
        ("platform_secrets", Kept),
        ("tenant_acme_orders", Kept),
        ("claim_generations", Kept),
        ("schedules", Kept),
        ("usage", Kept),
        ("quotas", Kept),
        ("quota_status", Kept),
        ("tenant_quotas", Kept),
        ("l4_egress_limits", Kept),
        ("repo_triggers", Kept),
        ("access_keys", Kept),
        ("access_keys_by_project", Kept),
        ("db_access_keys", Kept),
        ("db_access_keys_by_project", Kept),
        ("db_splice_secret", Kept),
        ("l4_transit_secret", Kept),
        ("db_admin_token", Kept),
        ("db_deployed_tier", Kept),
        ("auth_signing_keys", Kept),
        ("auth_issuer_keys", Kept),
        ("auth_issuer_keys_by_project", Kept),
        ("mail_domains", Kept),
        ("mail_domains_by_project", Kept),
        ("mail_dkim_keys", Kept),
        ("mail_keys", Kept),
        ("mail_keys_by_project", Kept),
        ("mail_outbound", Kept),
        ("mail_approvals", Kept),
        ("mail_global", Kept),
        ("mail_provisioned", Kept),
        ("mail_sends", Kept),
        ("mail_sends_by_project", Kept),
        ("mail_provider_ids", Kept),
        ("mail_daily", Kept),
        ("mail_suppression", Kept),
        ("mail_personal_bounces", Kept),
        ("mail_sns_seen", Kept),
        ("mail_inbound", Kept),
        ("mail_inbound_by_project", Kept),
        ("mail_inbound_daily", Kept),
        ("mail_inbound_reserved", Kept),
        ("mail_inbound_secrets", Kept),
        ("mail_mk_state", Kept),
        ("mail_unsub_tokens", Kept),
        ("mail_unsub_token_index", Kept),
        ("mail_unsub", Kept),
        ("mail_mk_lists", Kept),
        ("mail_mk_reach", Kept),
        ("mail_mk_reach_by_time", Kept),
        ("mail_resub_queue", Kept),
        ("mail_resub_pending", Kept),
        ("mail_confirms", Kept),
        ("mail_conf_provider_ids", Kept),
        ("mail_confirm_tokens", Kept),
        ("mail_conf_block", Kept),
        ("mail_body_counts", Kept),
        ("mail_admin_flags", Kept),
        ("mail_tenant_events", Kept),
        ("mail_tenant_event_seq", Kept),
        ("port_quarantine", Kept),
        ("project_tombstones", Kept),
        ("backup_items_by_project", Kept),
        ("backup_copies", Kept),
        ("backup_copies_sent", Kept),
        ("backup_retire_pending", Kept),
        ("index_backup_confirmed", Kept),
        ("backup_tail_seen", Kept),
        ("backup_copies_by_record", Kept),
        // What an owner used stays used, so its level holds, and who was told of it.
        ("backup_limit_state", Kept),
        ("backup_limit_notices", Kept),
        // The keeper numbers its reports on whatever host reads them.
        ("keeper_state", Kept),
        ("projects_by_owner", Kept),
        ("slow_sets", Kept),
        ("slow_ledger", Kept),
        ("slow_ledger_seen", Kept),
        ("remote_delete_queue", Kept),
        ("remote_delete_due", Kept),
        // What the data needs of a build, wherever it is.
        ("needs", Kept),
        ("mailbox_plane", Kept),
        ("mailboxes", Kept),
        ("mailbox_log", Kept),
        ("mailbox_purged", Kept),
        // The mail moves with its passwords, so what they may be sent to stays held for it.
        ("mailbox_server_names", Kept),
        // The provider still has the zones, and still bills them.
        ("cdn_zones", Kept),
        ("cdn_zone_of_project", Kept),
        // Kept, and marked as an older copy's ([`CdnHold`]).
        ("cdn_budgets", Rewritten),
        ("cdn_usage", Kept),
        // Everything is purged once.
        ("cdn_purges", Rewritten),
    ]
};

fn dump(store: &Store) -> std::collections::BTreeMap<String, Vec<(String, Vec<u8>)>> {
    let txn = store.db.begin_read().unwrap();
    let mut out = std::collections::BTreeMap::new();
    for def in BYTES_TABLES {
        let t = txn.open_table(*def).unwrap();
        let rows = t.iter().unwrap().map(|r| r.unwrap());
        let rows = rows.map(|(k, v)| (k.value().to_string(), v.value().to_vec()));
        out.insert(def.name().to_string(), rows.collect());
    }
    for def in U64_TABLES {
        let t = txn.open_table(*def).unwrap();
        let rows = t.iter().unwrap().map(|r| r.unwrap());
        let rows = rows.map(|(k, v)| (k.value().to_string(), v.value().to_le_bytes().to_vec()));
        out.insert(def.name().to_string(), rows.collect());
    }
    out
}

/// A row in every table, then a move: each is cleared or kept as listed, and none is unlisted.
#[test]
fn every_table_is_cleared_kept_or_rewritten_on_purpose() {
    let (store, _p) = tmp_db();
    let fates: HashMap<&str, Fate> = FATES.iter().copied().collect();
    assert_eq!(fates.len(), FATES.len(), "a table is listed twice");
    let tables = dump(&store);
    for name in tables.keys() {
        assert!(
            fates.contains_key(name.as_str()),
            "table {name} is new: does what it holds outlive the machine it was written on?"
        );
    }
    assert_eq!(fates.len(), tables.len(), "a listed table is gone");
    // Rows no code reads, but for those of rewritten tables, whose own tests fill them, and the
    // deployment history, which is read for its version numbers.
    store.save_deployment(&meta("ran", 7)).unwrap();
    let txn = store.db.begin_write().unwrap();
    for def in BYTES_TABLES {
        if fates[def.name()] != Fate::Rewritten && def.name() != "deployments" {
            let mut t = txn.open_table(*def).unwrap();
            t.insert("x", &b"{}"[..]).unwrap();
        }
    }
    for def in U64_TABLES {
        if fates[def.name()] != Fate::Rewritten {
            txn.open_table(*def).unwrap().insert("x", 7).unwrap();
        }
    }
    txn.commit().unwrap();

    let before = dump(&store);
    store
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    let after = dump(&store);
    for (name, fate) in FATES {
        match fate {
            Fate::Cleared => {
                assert!(!before[*name].is_empty());
                assert!(after[*name].is_empty(), "{name} was kept");
            }
            Fate::Kept => {
                assert!(!before[*name].is_empty());
                assert_eq!(after[*name], before[*name], "{name} was changed");
            }
            Fate::Rewritten => {}
        }
    }
    // What was purged after the copy was made is unknown: each zone in use is purged whole.
    let queued = [&before, &after].map(|t| t["cdn_purges"].len());
    assert_eq!(queued, [0, 1]);
}

/// Noted when the copy was taken, sent since: the restored store can't know, so its delete says so.
#[test]
fn an_item_noted_as_due_gets_a_retire_note_after_a_move() {
    let (store, _p) = tmp_db();
    for id in ["a", "b"] {
        project(&store, id, "t");
    }
    let of = |id: &str| store.project_generation(id).unwrap().unwrap();
    let noted = store
        .note_backup_item("a", &of("a"), ItemKind::Files, "files")
        .unwrap();
    let sent = store
        .backup_item("b", &of("b"), ItemKind::Files, "files")
        .unwrap();
    assert!(store.get_backup_item(&noted).unwrap().unwrap().noted);
    let before = store.get_backup_item(&sent).unwrap();
    store
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    assert!(!store.get_backup_item(&noted).unwrap().unwrap().noted);
    assert_eq!(store.get_backup_item(&sent).unwrap(), before);
    store.delete_project("a").unwrap();
    assert_eq!(store.pending_retire_notes().unwrap(), [noted]);
}

/// What was used stays used, so a move crosses no level: whoever was told isn't told again, and
/// whoever wasn't still is.
#[test]
fn a_limit_reached_before_a_move_is_told_once() {
    let (store, _p) = tmp_db();
    let warned = |tenant: &'static str| {
        project(&store, tenant, tenant);
        let quota = QuotaLimits {
            storage_bytes_max: 100,
            ..DEFAULT_QUOTA
        };
        store.set_quota(tenant, &quota).unwrap();
        let g = store.project_generation(tenant).unwrap().unwrap();
        store.set_backup_named(tenant, &g, 170, 1).unwrap();
        reserve(&store, tenant);
    };
    fn reserve(store: &Store, tenant: &str) {
        let owner = LedgerOwner::Tenant(tenant);
        let r = store.reserve_backup(owner, 1, 1, now()).unwrap();
        assert_eq!(r, Reserve::Granted);
    }
    warned("told");
    let (keys, told): (Vec<_>, Vec<_>) = store.backup_alerts().unwrap().into_iter().unzip();
    assert_eq!(told.len(), 1);
    store.backup_alerted(&keys).unwrap();
    warned("untold");
    let untold = store.backup_alerts().unwrap();
    assert_eq!(untold.len(), 1);

    store
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    for tenant in ["told", "untold"] {
        reserve(&store, tenant);
    }
    assert_eq!(store.backup_alerts().unwrap(), untold);
    let for_owners = store.drain_backup_notices(9).unwrap();
    assert_eq!(for_owners.len(), 1);
    assert_eq!(for_owners[0].owner, told[0].owner);
}

#[test]
fn who_is_registered_is_read_from_a_copy_a_crash_left_too() {
    let (store, p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    project(&store, "none", "t");
    for id in ["pending", "used", "stale"] {
        keyed(&store, id, &host, &recovery);
    }
    let used = store.pending_project_data_keys().unwrap();
    let used: Vec<_> = used.into_iter().filter(|(id, _)| id != "pending").collect();
    assert_eq!(store.confirm_project_data_keys(&used).unwrap(), 2);
    let mut other = row(&store, "stale");
    other.project_generation = "another".into();
    put_row(&store, "stale", &other);
    let of = |id: &str, key: bool, key_used| Registered {
        generation: Some(store.project_generation(id).unwrap().unwrap()),
        data_key: key.then(|| row(&store, id).key_id),
        key_used,
    };
    let want: HashMap<_, _> = [
        ("none".to_string(), of("none", false, false)),
        ("pending".to_string(), of("pending", true, false)),
        ("used".to_string(), of("used", true, true)),
        ("stale".to_string(), of("stale", false, false)),
    ]
    .into();
    let dir = tempfile::tempdir().unwrap();
    // Copied while open: as a machine that lost its power leaves it.
    let copy = dir.path().join("copy");
    std::fs::copy(&*p, &copy).unwrap();
    assert_eq!(registered_projects(&copy).unwrap(), want);
    drop(store);
    std::fs::copy(&*p, &copy).unwrap();
    assert_eq!(registered_projects(&copy).unwrap(), want);

    std::fs::write(&copy, b"rubble").unwrap();
    registered_projects(&copy).unwrap_err();
    std::fs::write(&copy, b"").unwrap();
    registered_projects(&copy).unwrap_err();
}

#[test]
fn what_was_true_only_of_the_lost_machine_goes_and_the_rest_stays() {
    let (store, _p) = tmp_db();
    let recovery = Identity::generate();
    for id in ["ran", "slept", "stopped", "never"] {
        project(&store, id, "t");
    }
    for (id, state, version) in [
        ("ran", ProjectState::Active, Some(4)),
        ("slept", ProjectState::Hibernated, Some(2)),
        ("stopped", ProjectState::Stopped, Some(1)),
        ("never", ProjectState::Active, None),
    ] {
        let mut p = store.get_project(id).unwrap().unwrap();
        (p.state, p.current_version) = (state, version);
        p.vm_ip = Some("172.16.0.9".into());
        store.update_project(&p).unwrap();
    }
    store.save_deployment(&meta("ran", 7)).unwrap();
    store.save_build(&build(1, BuildPhase::Succeeded)).unwrap();
    store.save_build(&build(2, BuildPhase::Building)).unwrap();
    store.set_secret("ran", "KEY", "value").unwrap();
    store.set_deployed_tier("ran", "dedicated").unwrap();
    let db = store.db_incarnation("ran").unwrap().unwrap();
    let item = store
        .db_backup_item("ran", &db.project_generation, &db.incarnation)
        .unwrap();
    let port = PortAllocation {
        project_id: "ran".into(),
        name: "voice".into(),
        proto: "udp".into(),
        external_port: 20_007,
        guest_port: 9987,
        agent_udp_port: 1,
        pinned: false,
        host_id: "lost-host".into(),
        placement_epoch: 0,
    };
    store.save_port_allocation(&port).unwrap();
    store.record_index_backup_confirmed("ran", 7).unwrap();
    store.record_control_store_sent(99, "v1").unwrap();
    let owner = LedgerOwner::Tenant("t");
    let held = Usage {
        bytes: 1000,
        files: 3,
    };
    let g = store.project_generation("ran").unwrap().unwrap();
    store
        .set_backup_named("ran", &g, held.bytes, held.files)
        .unwrap();
    let before = store.backup_usage(owner, now()).unwrap();

    let host = || Ok(HostKey::generate());
    let moved = store.move_to_new_host(&recovery, host).unwrap();
    assert_eq!(moved.to_redeploy, ["ran", "slept"]);
    let state = |id: &str| store.get_project(id).unwrap().unwrap().state;
    assert_eq!(state("ran"), ProjectState::NeedsRedeploy);
    assert_eq!(state("slept"), ProjectState::NeedsRedeploy);
    assert_eq!(state("stopped"), ProjectState::Stopped);
    assert_eq!(state("never"), ProjectState::Active);
    assert!(
        store
            .list_projects()
            .unwrap()
            .iter()
            .all(|p| p.vm_ip.is_none())
    );
    assert_eq!(store.project_generation("ran").unwrap().unwrap(), g);
    // No version number is used twice.
    assert_eq!(store.allocate_deploy_version("ran", 0).unwrap(), 8);
    assert_eq!(store.allocate_deploy_version("slept", 0).unwrap(), 3);

    let builds = store.list_builds("ran").unwrap();
    let phases: Vec<_> = builds.iter().map(|b| (b.build_id, b.phase)).collect();
    assert_eq!(
        phases,
        [(2, BuildPhase::Failed), (1, BuildPhase::Succeeded)]
    );
    assert_eq!(builds[0].targets[0].phase, BuildPhase::Failed);
    assert!(builds[0].error.is_some() && builds[1].error.is_none());

    assert_eq!(store.list_secrets("ran").unwrap().len(), 1);
    let kept = store.get_port_allocation("ran", "voice").unwrap().unwrap();
    assert_eq!((kept.external_port, kept.host_id.as_str()), (20_007, ""));
    assert_eq!(store.confirmed_index_seq("ran").unwrap(), Some(7));
    assert_eq!(store.control_store_sent_unix().unwrap(), None);
    assert_eq!(store.control_store_version().unwrap(), None);

    // The next database is another one, and the old one's copies aren't retired.
    let next = store.db_incarnation("ran").unwrap().unwrap();
    assert_ne!(next.incarnation, db.incarnation);
    assert!(
        store
            .db_backup_item("ran", &db.project_generation, &db.incarnation)
            .is_err()
    );
    let old = store.get_backup_item(&item).unwrap().unwrap();
    assert_eq!(old.retired_unix, None);
    assert_eq!(
        store.get_deployed_tier("ran").unwrap().unwrap(),
        "dedicated"
    );

    // Locked off-host all the same, now without a name.
    let after = store.backup_usage(owner, now()).unwrap();
    assert_eq!(before.named, held);
    assert_eq!(after.named, Usage::default());
    assert_eq!(after.used(), before.used());

    // Once more changes nothing.
    let again = store.move_to_new_host(&recovery, host).unwrap();
    assert_eq!(again.to_redeploy, moved.to_redeploy);
    let twice = store.backup_usage(owner, now()).unwrap();
    assert_eq!(twice.used(), before.used());
}

#[test]
fn a_store_without_projects_moves() {
    let (store, _p) = tmp_db();
    let moved = store
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    assert_eq!(moved, MovedToNewHost::default());
}

#[test]
fn a_stamped_snapshot_says_when_it_was_taken_and_what_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("src.redb")).unwrap();
    keyed(&store, "a", &HostKey::generate(), &Identity::generate());
    project(&store, "b", "t");
    let snap = dir.path().join("snap.redb");
    store.snapshot_to(&snap).unwrap();
    let facts = inspect_snapshot(&snap).unwrap();
    assert_eq!((facts.taken_unix, facts.projects), (None, 2));
    assert_eq!((facts.tenants, facts.data_keys), (0, 1));
    stamp_snapshot(&snap, 1234).unwrap();
    assert_eq!(inspect_snapshot(&snap).unwrap().taken_unix, Some(1234));

    // The stamp is the copy's alone: a store that went live from one doesn't hand it on.
    let live = Store::open(&snap).unwrap();
    live.move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap_err();
    live.delete_project_data_key("a").unwrap();
    live.move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    drop(live);
    assert_eq!(inspect_snapshot(&snap).unwrap().taken_unix, None);
}

#[test]
fn a_file_that_is_no_control_store_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n);
    let refused = |p: &Path| format!("{:#}", inspect_snapshot(p).unwrap_err());

    std::fs::write(path("text"), b"not a database at all").unwrap();
    assert!(refused(&path("text")).contains("not a control store"));

    // Some other redb file, as an object store's index is.
    let db = Database::create(path("other")).unwrap();
    let txn = db.begin_write().unwrap();
    txn.open_table(PROJECTS).unwrap();
    txn.commit().unwrap();
    drop(db);
    assert!(refused(&path("other")).contains("it has no table"));

    // One from a later version: opening it here would drop what we don't know.
    let store = Store::open(&path("newer")).unwrap();
    let txn = store.db.begin_write().unwrap();
    let new: TableDefinition<&str, &[u8]> = TableDefinition::new("from_the_future");
    txn.open_table(new).unwrap();
    txn.commit().unwrap();
    drop(store);
    assert!(refused(&path("newer")).contains("from_the_future"));
}
