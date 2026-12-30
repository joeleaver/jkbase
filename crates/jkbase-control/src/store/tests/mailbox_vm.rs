//! A plane's VM as the store knows it: who may run, the memory of all of them, late answers, the
//! secret, and what an earlier plane may have left on the host.

use super::mailboxes::{FREE, NOW, ROOM, mbx, spoil, two};
use super::*;
use crate::store::test_support::{by, mail_sender};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;

const SHARE: u64 = MAIL_VM_SHARE_MIB as u64;

fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

fn record(s: &Store) -> MailboxPlane {
    s.record_mail_vm(&plane(s)).unwrap().plane
}

fn step(s: &Store, step: PlaneStep) -> MailboxPlane {
    s.step_mailbox_plane(&plane(s), step).unwrap().unwrap()
}

fn may(s: &Store) -> bool {
    s.mail_vm_may_run("a").is_ok()
}

fn enable(s: &Store, project: &str, tenant: &str, budget: u64) -> PlaneEnable {
    s.enable_mailboxes(project, tenant, budget, NOW).unwrap()
}

/// `(reserved, of that by deleted ones)`, in shares.
fn shares(s: &Store) -> (u64, u64) {
    let m = s.mail_vm_memory().unwrap();
    assert_eq!((m.reserved_mib % SHARE, m.deleted_mib % SHARE), (0, 0));
    (m.reserved_mib / SHARE, m.deleted_mib / SHARE)
}

fn raw(s: &Store, table: TableDefinition<&str, &[u8]>, key: &str) -> serde_json::Value {
    let t = s.db.begin_read().unwrap().open_table(table).unwrap();
    serde_json::from_slice(t.get(key).unwrap().unwrap().value()).unwrap()
}

fn put(s: &Store, table: TableDefinition<&str, &[u8]>, key: &str, row: &[u8]) {
    let txn = s.db.begin_write().unwrap();
    txn.open_table(table).unwrap().insert(key, row).unwrap();
    txn.commit().unwrap();
}

/// Project `a` deleted, and its name taken by `tenant`, approved for mail.
fn retake(s: &Store, tenant: &str) {
    s.delete_mailbox_plane("a", NOW).unwrap();
    s.remove_domain("a.example").unwrap();
    s.delete_all_mail_domains("a").unwrap();
    s.delete_mail_approval("a").unwrap();
    s.delete_project("a").unwrap();
    mail_sender(s, "a", tenant, "new.example", false, NOW);
}

#[test]
fn only_an_approved_plane_in_a_state_that_runs() {
    let (_d, s) = two();
    assert!(may(&s), "starting");
    let started = record(&s);
    for state in [
        PlaneState::On,
        PlaneState::Upgrading,
        PlaneState::Off,
        PlaneState::Failed,
        PlaneState::Revoked,
    ] {
        let mut p = raw(&s, MAILBOX_PLANE, "a");
        p["state"] = serde_json::to_value(state).unwrap();
        put(&s, MAILBOX_PLANE, "a", p.to_string().as_bytes());
        // `Upgrading` without a record of how far: nothing says what is on the disk.
        let runs = state == PlaneState::On;
        assert_eq!(may(&s), runs, "{state:?}");
    }
    let good = serde_json::to_value(&started).unwrap();
    let mut unknown = good.clone();
    unknown["state"] = "moving".into();
    let mut no_memory = good.clone();
    no_memory["reserved_mem_mib"] = 0.into();
    for bad in [unknown.to_string(), no_memory.to_string(), "{".into()] {
        put(&s, MAILBOX_PLANE, "a", bad.as_bytes());
        assert!(!may(&s), "{bad}");
    }
    put(&s, MAILBOX_PLANE, "a", good.to_string().as_bytes());
    assert!(may(&s));
    // Without the approval, whatever the plane says.
    s.delete_mail_approval("a").unwrap();
    assert!(!may(&s));
    s.approve_mail("a", "", NOW).unwrap();
    assert!(may(&s));
    s.delete_project("a").unwrap();
    assert!(!may(&s));
    assert!(s.mail_vm_may_run("nobody").is_err());
}

#[test]
fn revoking_the_approval_revokes_the_plane() {
    let (_d, s) = two();
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(plane(&s).state, PlaneState::Revoked);
    assert_eq!(s.mailbox_changes("a", 1).unwrap()[0].what, "revoke");
    assert_eq!(
        s.mailbox_plane("b").unwrap().unwrap().state,
        PlaneState::Starting
    );
    // The approval alone starts nothing again.
    s.approve_mail("a", "", NOW).unwrap();
    assert!(!may(&s));
    enable(&s, "a", "t1", ROOM);
    assert!(may(&s));
    // A row that can't be read, or is a newer build's, doesn't save the approval.
    let mut newer = raw(&s, MAILBOX_PLANE, "a");
    newer["state"] = "moving".into();
    for row in ["{".to_string(), newer.to_string()] {
        s.approve_mail("a", "", NOW).unwrap();
        put(&s, MAILBOX_PLANE, "a", row.as_bytes());
        assert_eq!(s.revoke_mail("a", "", NOW).unwrap(), ApprovalWrite::Done);
        assert!(!s.mail_approved("a").unwrap() && !may(&s));
        let t =
            s.db.begin_read()
                .unwrap()
                .open_table(MAILBOX_PLANE)
                .unwrap();
        let kept = t.get("a").unwrap().unwrap();
        assert_eq!(kept.value(), row.as_bytes(), "left for who can read it");
    }
}

#[test]
fn the_budget_is_never_promised_twice() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    let names: Vec<String> = (0..6).map(|n| format!("p{n}")).collect();
    for p in &names {
        mail_sender(&s, p, "t", &format!("{p}.example"), false, NOW);
    }
    let no = |reserved_mib, budget_mib| {
        PlaneEnable::Refused(EnableRefusal::NoRoom {
            reserved_mib,
            budget_mib,
        })
    };
    assert_eq!(enable(&s, "p0", "t", 0), no(0, 0));
    assert_eq!(enable(&s, "p0", "t", SHARE - 1), no(0, SHARE - 1));
    assert_eq!(s.mailbox_plane("p0").unwrap(), None, "nothing written");
    // All at once, for two places.
    let on = std::thread::scope(|scope| {
        let all: Vec<_> = names
            .iter()
            .map(|p| scope.spawn(|| enable(&s, p, "t", 2 * SHARE + 1)))
            .collect();
        let all = all.into_iter().map(|t| t.join().unwrap());
        all.filter(|r| matches!(r, PlaneEnable::Enabled(_))).count()
    });
    assert_eq!((on, shares(&s)), (2, (2, 0)));
    // One that has its place keeps it, however small the budget is now.
    let p = s.list_mailbox_planes().unwrap().remove(0);
    let r = enable(&s, &p.project_id, "t", 0);
    assert!(matches!(r, PlaneEnable::Already(_)));
    s.step_mailbox_plane(&p, PlaneStep::Failed("x")).unwrap();
    let r = enable(&s, &p.project_id, "t", 0);
    assert!(matches!(r, PlaneEnable::Enabled(_)));
    assert_eq!(shares(&s), (2, 0));
}

/// Memory goes back only when no VM can be using it.
#[test]
fn memory_goes_back_when_the_vm_is_gone() {
    let (_d, s) = two();
    assert_eq!(shares(&s), (2, 0));
    // Never recorded, so there is no VM: at once.
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(shares(&s), (1, 0));
    s.approve_mail("a", "", NOW).unwrap();
    enable(&s, "a", "t1", ROOM);
    record(&s);
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(shares(&s), (2, 0), "it may still run");
    let revoked = plane(&s);
    assert!(s.mail_vm_stopped(&revoked).unwrap());
    assert_eq!(shares(&s), (1, 0));
    // Enabled again there is another VM: an old proof doesn't count for it.
    s.approve_mail("a", "", NOW).unwrap();
    enable(&s, "a", "t1", ROOM);
    assert!(!s.mail_vm_stopped(&plane(&s)).unwrap(), "it is to run");
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(!s.mail_vm_stopped(&revoked).unwrap());
    assert_eq!(shares(&s), (2, 0));
    // Deleted with the VM perhaps running, and one that never had one.
    let id = mbx(&s, "a");
    s.delete_mailbox_plane("a", NOW).unwrap();
    s.delete_mailbox_plane("b", NOW).unwrap();
    assert_eq!(shares(&s), (1, 1));
    assert!(s.mail_vm_removed(&id).unwrap());
    assert_eq!(shares(&s), (0, 0));
}

#[test]
fn a_row_that_cannot_be_read_counts_as_a_vm() {
    let (_d, s) = two();
    put(&s, MAILBOX_PLANE, "a", b"{");
    put(&s, MAILBOX_PURGED, "mbx-x", b"{");
    // A mailbox's record has no VM.
    put(&s, MAILBOX_PURGED, "mbx-x|mb-y", b"{");
    assert_eq!(shares(&s), (3, 1));
    assert!(s.mail_vm_records_readable().is_err());
    assert!(s.mail_vm_may_run("b").is_err());
    // What can be read is still there to be removed.
    let left = br#"{"at_unix":5,"project_id":"c","vm_recorded":true}"#;
    put(&s, MAILBOX_PURGED, "mbx-z", left);
    put(
        &s,
        MAILBOX_PURGED,
        "mbx-y",
        br#"{"at_unix":5,"vm_recorded":true}"#,
    );
    let left = s.mail_vms_to_remove().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].project_id, "c");
}

#[test]
fn a_late_answer_changes_nothing() {
    let (_d, s) = two();
    let first = record(&s);
    let on = step(&s, PlaneStep::On);
    assert_eq!(on.state, PlaneState::On);
    let late = |seen: &MailboxPlane| {
        let before = raw(&s, MAILBOX_PLANE, "a");
        let r = s.step_mailbox_plane(seen, PlaneStep::Failed("late"));
        assert_eq!(r.unwrap(), None);
        assert!(s.record_mail_vm(seen).is_err());
        assert_eq!(raw(&s, MAILBOX_PLANE, "a"), before);
    };
    late(&first);
    let failed = step(&s, PlaneStep::Failed("no\r\nslot"));
    assert_eq!(failed.failure.as_deref(), Some("noslot"));
    let long = "é".repeat(999);
    step(&s, PlaneStep::Starting);
    let failed = step(&s, PlaneStep::Failed(&long));
    assert_eq!(failed.failure.unwrap().chars().count(), 200);
    // `starting` once more, but not the one `first` was about.
    let again = step(&s, PlaneStep::Starting);
    assert_eq!((again.state, again.failure), (first.state, None));
    late(&first);
    // Limits aren't a change of state.
    let seen = plane(&s);
    s.set_max_mailboxes("a", 3, NOW).unwrap();
    let on = s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
    assert_eq!(on.max_mailboxes, 3);
    s.revoke_mail("a", "", NOW).unwrap();
    late(&on);
    let revoked = plane(&s);
    for step in [PlaneStep::On, PlaneStep::Starting, PlaneStep::Failed("x")] {
        assert!(s.step_mailbox_plane(&revoked, step).is_err(), "{step:?}");
    }
    // Replaced, by a plane in the same state.
    retake(&s, "t1");
    enable(&s, "a", "t1", ROOM);
    late(&first);
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert_eq!(s.step_mailbox_plane(&first, PlaneStep::On).unwrap(), None);
}

#[test]
fn a_vm_is_on_only_if_it_was_recorded() {
    let (_d, s) = two();
    assert!(s.step_mailbox_plane(&plane(&s), PlaneStep::On).is_err());
    assert!(s.record_mail_vm(&plane(&s)).unwrap().first);
    assert!(!s.record_mail_vm(&plane(&s)).unwrap().first);
    step(&s, PlaneStep::On);
}

#[test]
fn the_secret_is_the_planes_own_and_shown_by_nothing() {
    let (_d, s) = two();
    let of = |id: &str| s.mail_management_secret("a", id);
    let old = mbx(&s, "a");
    let secret = of(&old).unwrap();
    let facts = jkbase_common::mailbox::MailboxFacts {
        hostname: "m.example".into(),
        source_url: "https://example.com/s".into(),
        admin_secret: secret.expose().into(),
        restored_at: None,
        hold_queue: false,
    };
    facts.validate().unwrap();
    // It outlives every write of the row.
    record(&s);
    step(&s, PlaneStep::On);
    s.set_max_mailboxes("a", 3, NOW).unwrap();
    s.revoke_mail("a", "", NOW).unwrap();
    s.approve_mail("a", "", NOW).unwrap();
    enable(&s, "a", "t1", ROOM);
    assert_eq!(of(&old).unwrap(), secret);
    assert_ne!(
        s.mail_management_secret("b", &mbx(&s, "b")).unwrap(),
        secret
    );
    let p = plane(&s);
    let shown = [
        format!("{p:?} {secret:?} {:?}", s.record_mail_vm(&p)),
        serde_json::to_string(&p).unwrap(),
        serde_json::to_string(&s.mailbox_changes("a", 99).unwrap()).unwrap(),
        format!("{:?}", of("mbx-0")),
    ];
    for text in shown {
        assert!(!text.contains(secret.expose()), "{text}");
    }
    retake(&s, "t9");
    enable(&s, "a", "t9", ROOM);
    assert!(of(&old).is_err());
    assert_ne!(of(&mbx(&s, "a")).unwrap(), secret);
}

/// The disk of a deleted project is never the next owner's, and the store says whose it is.
#[test]
fn a_new_plane_waits_until_the_old_ones_vm_is_removed() {
    let (_d, s) = two();
    record(&s);
    let old = mbx(&s, "a");
    assert_eq!(s.mail_vms_to_remove().unwrap(), []);
    retake(&s, "t9");
    let left = MailVmLeft {
        mbx_id: old.clone(),
        project_id: "a".into(),
        deleted_unix: NOW,
    };
    assert_eq!(s.mail_vms_to_remove().unwrap(), [left]);
    enable(&s, "a", "t9", ROOM);
    assert!(!may(&s));
    assert!(s.record_mail_vm(&plane(&s)).is_err());
    assert!(s.mail_vm_may_run("b").is_ok(), "only that name");
    // However long it takes.
    s.delete_mailbox_plane("b", NOW + 2 * Store::PURGED_KEPT_SECS)
        .unwrap();
    assert_eq!(s.mail_vms_to_remove().unwrap().len(), 1);
    assert!(s.mail_vm_removed(&old).unwrap());
    assert_eq!(s.mail_vms_to_remove().unwrap(), []);
    assert!(s.mailbox_purged(&old, "any").unwrap(), "still on record");
    assert!(s.record_mail_vm(&plane(&s)).unwrap().first);
    assert!(!s.mail_vm_removed(&mbx(&s, "a")).unwrap(), "not deleted");
    assert!(s.mail_vm_removed("a").is_err(), "never by a project's name");
}

/// From the first time it was `on`, whatever comes after.
#[test]
fn a_plane_that_was_on_has_a_disk_for_good() {
    let (_d, s) = two();
    record(&s);
    step(&s, PlaneStep::Failed("no"));
    step(&s, PlaneStep::Starting);
    assert!(!plane(&s).had_disk(), "never on");
    step(&s, PlaneStep::On);
    assert!(plane(&s).had_disk());
    step(&s, PlaneStep::Starting);
    assert!(plane(&s).had_disk());
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(plane(&s).had_disk());
    s.approve_mail("a", "", NOW).unwrap();
    enable(&s, "a", "t1", ROOM);
    let again = plane(&s);
    assert_eq!(again.state, PlaneState::Starting);
    assert!(again.had_disk());

    // An `on` from before the field, and what becomes of it.
    step(&s, PlaneStep::On);
    let mut row = raw(&s, MAILBOX_PLANE, "a");
    row.as_object_mut().unwrap().remove("disk_made").unwrap();
    put(&s, MAILBOX_PLANE, "a", row.to_string().as_bytes());
    assert!(plane(&s).had_disk());
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(plane(&s).had_disk());
}

/// Rows from before there was a VM: no memory, no secret, no record.
#[test]
fn rows_from_before() {
    let (_d, s) = two();
    let mut p = raw(&s, MAILBOX_PLANE, "a");
    let row = p.as_object_mut().unwrap();
    for new in [
        "management_secret",
        "state_seq",
        "failure",
        "vm_recorded",
        "disk_made",
    ] {
        row.remove(new).unwrap();
    }
    row.insert("reserved_mem_mib".into(), 0.into());
    row.insert("disk_bytes".into(), 0.into());
    put(&s, MAILBOX_PLANE, "a", p.to_string().as_bytes());
    put(&s, MAILBOX_PURGED, "mbx-old", br#"{"at_unix":1000000}"#);
    let id = mbx(&s, "a");
    assert_eq!((shares(&s), may(&s)), ((1, 0), false));
    assert!(s.mail_management_secret("a", &id).is_err());
    assert_eq!(s.mail_vms_to_remove().unwrap(), []);
    // Asking for it again gives it what it lacks.
    let r = enable(&s, "a", "t1", 2 * SHARE);
    assert!(matches!(r, PlaneEnable::Enabled(_)));
    assert_eq!(
        (mbx(&s, "a"), shares(&s), may(&s)),
        (id.clone(), (2, 0), true)
    );
    s.mail_management_secret("a", &id).unwrap();
}

#[test]
fn how_large_the_disk_is() {
    let (_d, s) = two();
    assert_eq!(s.mail_disk_mib("a").unwrap(), 512);
    for (m, mib) in [("jo", 1024), ("al", 513)] {
        let (a, q) = (format!("{m}@a.example"), Some(mib << 20));
        s.add_mailbox("a", by("t1"), &a, q, FREE, NOW)
            .unwrap()
            .unwrap();
    }
    // 1537 × 1.25 = 1921.25, rounded up.
    assert_eq!(s.mail_disk_mib("a").unwrap(), 512 + 1922);
    s.delete_mailbox("a", by("t1"), "al@a.example", NOW)
        .unwrap()
        .unwrap();
    assert_eq!(s.mail_disk_mib("a").unwrap(), 512 + 1922);
    let al = s.list_mailboxes("a").unwrap().unwrap().remove(0);
    s.purge_mailbox(&mbx(&s, "a"), &al.id, NOW + Store::MAILBOX_KEPT_SECS)
        .unwrap();
    assert_eq!(s.mail_disk_mib("a").unwrap(), 512 + 1280);
    // Quotas no disk can have: no size, not a small one.
    let mut jo = s.list_mailboxes("a").unwrap().unwrap().remove(0);
    for q in [u64::MAX, u64::MAX / 5 * 4 + 5] {
        jo.quota_bytes = q;
        spoil(&s, "jo@a.example", &serde_json::to_vec(&jo).unwrap());
        assert!(s.mail_disk_mib("a").is_err(), "{q}");
    }
    spoil(&s, "jo@a.example", b"{");
    assert!(s.mail_disk_mib("a").is_err());
    assert!(s.mail_disk_mib("nobody").is_err());
}
