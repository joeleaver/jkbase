use super::*;

const NOW: u64 = 1_800_000_000;

fn deferred(s: &Store, id: &str) -> Option<u64> {
    s.earlier_deferral(id).unwrap().map(|d| d.until_unix)
}

fn spoil(s: &Store, id: &str) {
    let txn = s.db.begin_write().unwrap();
    txn.open_table(EARLIER_VM_DEFERRALS)
        .unwrap()
        .insert(id, &b"{"[..])
        .unwrap();
    txn.commit().unwrap();
}

/// Neither a restart nor a clock that went back moves it.
#[test]
fn the_time_of_the_first_start_is_kept_once_and_for_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    for now in [NOW, NOW + 5, NOW - 5] {
        let s = Store::open(&path).unwrap();
        assert_eq!(s.earlier_vms_since(now).unwrap(), NOW);
    }
}

#[test]
fn a_deferral_has_an_end_at_most_30_days_ahead_and_can_be_renewed() {
    let (s, _path) = tmp_db();
    project(&s, "app", "t");
    let most = NOW + EARLIER_DEFERRAL_MAX_SECS;
    let set = |id: &str, until| s.set_earlier_deferral(id, until, NOW).unwrap();
    for bad in [0, NOW - 1, NOW, most + 1, u64::MAX] {
        assert_eq!(set("app", bad), DeferralSet::BadEnd, "{bad}");
    }
    assert_eq!(set("nobody", most), DeferralSet::NoSuchProject);
    assert_eq!(deferred(&s, "app"), None);
    assert_eq!(set("app", NOW + 1), DeferralSet::Set);
    assert_eq!(set("app", most), DeferralSet::Set);
    assert_eq!(deferred(&s, "app"), Some(most));
    // Renewed, so the end of the one before is none.
    assert!(!s.end_earlier_deferral("app", NOW + 1).unwrap());
    assert!(s.end_earlier_deferral("app", most).unwrap());
    assert!(!s.end_earlier_deferral("app", most).unwrap());
    assert_eq!(set("app", most), DeferralSet::Set);
    assert!(s.clear_earlier_deferral("app").unwrap());
    assert!(!s.clear_earlier_deferral("app").unwrap());
}

/// It is an error, never "none"; the others are read all the same, and the operator can take it away.
#[test]
fn a_deferral_that_cant_be_read_is_that_projects_alone() {
    let (s, _path) = tmp_db();
    for id in ["bad", "good"] {
        project(&s, id, "t");
        s.set_earlier_deferral(id, NOW + 9, NOW).unwrap();
    }
    spoil(&s, "bad");
    assert!(s.earlier_deferral("bad").is_err());
    assert_eq!(deferred(&s, "good"), Some(NOW + 9));
    assert_eq!(s.earlier_deferred_projects().unwrap(), ["bad", "good"]);
    assert!(!s.end_earlier_deferral("bad", u64::MAX).unwrap());
    assert!(s.clear_earlier_deferral("bad").unwrap());
    assert_eq!(deferred(&s, "bad"), None);
}

/// Whichever way the project goes, and even if the row stayed.
#[test]
fn whoever_gets_the_name_next_gets_neither_deferral_nor_term() {
    for tombstone in [true, false] {
        let (s, _path) = tmp_db();
        project(&s, "app", "t");
        s.set_earlier_deferral("app", NOW + 9, NOW).unwrap();
        for vm in ["app", "app.db", "app2"] {
            s.set_earlier_vm_term(vm, NOW).unwrap();
        }
        let row = {
            let txn = s.db.begin_read().unwrap();
            let t = txn.open_table(EARLIER_VM_DEFERRALS).unwrap();
            t.get("app").unwrap().unwrap().value().to_vec()
        };
        if tombstone {
            s.tombstone_project("app").unwrap().unwrap();
            s.clear_project_tombstone("app").unwrap();
        } else {
            assert!(s.delete_project("app").unwrap());
        }
        assert!(s.earlier_deferred_projects().unwrap().is_empty());
        let term = |vm| s.earlier_vm_term(vm).unwrap();
        assert_eq!(
            (term("app"), term("app.db"), term("app2")),
            (None, None, Some(NOW))
        );
        project(&s, "app", "other");
        let txn = s.db.begin_write().unwrap();
        txn.open_table(EARLIER_VM_DEFERRALS)
            .unwrap()
            .insert("app", row.as_slice())
            .unwrap();
        txn.commit().unwrap();
        assert_eq!(deferred(&s, "app"), None);
    }
}

#[test]
fn a_term_is_kept_for_as_long_as_its_vm() {
    let (s, _path) = tmp_db();
    s.set_earlier_vm_term("a", 1).unwrap();
    s.set_earlier_vm_term("b.db", 2).unwrap();
    s.keep_earlier_vm_terms(|id| id == "b.db").unwrap();
    assert_eq!(s.earlier_vm_term("a").unwrap(), None);
    assert_eq!(s.earlier_vm_term("b.db").unwrap(), Some(2));
}
