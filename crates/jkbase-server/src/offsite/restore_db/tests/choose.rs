//! Which copy is taken unasked, from rows alone.

use super::super::choose::{Whose, by_record, copies, lost_one, newest, that_lost_one};
use super::*;
use jkbase_control::store::{Project, ProjectState, SentObject};

const NOW: u64 = 1_800_000_000;

struct Rows {
    _dir: tempfile::TempDir,
    control: Store,
}

fn rows() -> Rows {
    rows_of(Some("t"))
}

fn rows_of(tenant: Option<&str>) -> Rows {
    let dir = tempfile::tempdir().unwrap();
    let control = Store::open(&dir.path().join("c.redb")).unwrap();
    let project = Project {
        id: "p".into(),
        name: "p".into(),
        tenant_id: tenant.map(Into::into),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    };
    control.create_project(&project).unwrap();
    control.set_deployed_tier("p", "colocated").unwrap();
    Rows { _dir: dir, control }
}

impl Rows {
    /// A copy of the database there is now.
    fn copy(&self, name: &str, taken: u64) {
        let db = self.control.db_incarnation("p").unwrap().unwrap();
        let item = self
            .control
            .db_backup_item("p", &db.project_generation, &db.incarnation)
            .unwrap();
        let record = SentObject {
            name: name.into(),
            version_id: "1".into(),
        };
        self.control
            .record_backup_copy(&item, record, taken)
            .unwrap();
    }

    fn bad(&self, name: &str) {
        self.control
            .record_copy_verdict(name, "1", false, NOW)
            .unwrap();
    }

    /// The machine is lost, and its control store brought to a new one.
    fn lose(&self) {
        let (key, dir) = (Identity::generate(), tempfile::tempdir().unwrap());
        let host = || Ok(HostKey::create_file(&dir.path().join("k"))?);
        self.control.move_to_new_host(&key, host).unwrap();
    }

    /// The project is deleted, and one of the same name and owner made.
    fn make_again(&self) {
        let mut p = self.control.get_project("p").unwrap().unwrap();
        self.control.delete_project("p").unwrap();
        p.generation = None;
        self.control.create_project(&p).unwrap();
    }

    fn newest(&self, lost: bool) -> Result<(String, Vec<String>), String> {
        self.newest_by(lost, &again(true))
    }

    fn newest_by(&self, lost: bool, typed: &Typed) -> Result<(String, Vec<String>), String> {
        let named = |(name, why)| format!("{name} {why}");
        newest(&self.control, "p", lost, NOW, typed)
            .map(|n| {
                let passed_over = n.passed_over.into_iter().map(named).collect();
                (n.picked.copy.record.name, passed_over)
            })
            .map_err(|e| format!("{e:#}"))
    }

    fn whose(&self) -> Vec<Whose> {
        let all = copies(&self.control, "p").unwrap();
        all.iter().map(|f| f.whose).collect()
    }
}

#[test]
fn the_newest_that_is_not_known_bad() {
    let r = rows();
    assert!(
        r.newest(false)
            .unwrap_err()
            .contains("no copy of a database")
    );
    r.copy("b", NOW - 20);
    r.copy("a", NOW - 30);
    r.copy("c", NOW - 10);
    assert_eq!(r.newest(false).unwrap(), ("c".into(), vec![]));
    r.bad("c");
    r.copy("ahead", NOW + 100_000);
    assert_eq!(
        r.newest(false).unwrap(),
        (
            "b".into(),
            vec!["ahead dated in the future".into(), "c found BAD".into()]
        )
    );
    r.bad("a");
    r.bad("b");
    assert!(r.newest(false).unwrap_err().contains("every copy"));
}

#[test]
fn a_machines_own_database_is_not_a_lost_one() {
    let r = rows();
    r.copy("a", NOW - 30);
    assert_eq!(r.whose(), [Whose::Current]);
    assert!(!lost_one(&r.control, "p").unwrap());
    r.newest(true).unwrap_err();
    r.lose();
    assert_eq!(r.whose(), [Whose::Lost]);
    assert_eq!(that_lost_one(&r.control).unwrap(), ["p"]);
    assert_eq!(r.newest(true).unwrap().0, "a");
    assert_eq!(r.newest(false).unwrap().0, "a");
}

/// The new machine ran a while: its empty database has a newer copy, and nobody asked for that.
#[test]
fn between_two_databases_the_operator_chooses() {
    let r = rows();
    r.copy("full", NOW - 30);
    r.lose();
    r.control.set_deployed_tier("p", "colocated").unwrap();
    r.copy("empty", NOW - 10);
    assert_eq!(r.whose(), [Whose::Lost, Whose::Current]);
    assert_eq!(r.newest(true).unwrap().0, "full");
    assert!(
        r.newest(false)
            .unwrap_err()
            .contains("copies of 2 databases")
    );
    // And if that one is lost too. Each one's newest that is fit is named.
    r.copy("later-but-bad", NOW - 5);
    r.bad("later-but-bad");
    r.lose();
    let e = r.newest(true).unwrap_err();
    assert!(e.contains("copies of 2 databases"), "{e}");
    let (full, empty) = (
        e.find("\nagain --project p --record full\n"),
        e.find("\nagain --project p --record empty\n"),
    );
    assert!(full.unwrap() < empty.unwrap(), "{e}");
    assert!(
        e.contains("  taken 2027-01-15 07:59:30 UTC, 0 min ago, "),
        "{e}"
    );
    assert!(!e.contains("later-but-bad"), "{e}");
    assert!(e.ends_with("\nagain --project p"), "{e}");
}

/// Each command goes through as printed: it asks for what it would be refused without.
#[test]
fn a_choice_that_takes_more_options_is_printed_with_them() {
    let r = rows();
    r.copy("bad", NOW - 30);
    r.bad("bad");
    r.lose();
    r.control.set_deployed_tier("p", "colocated").unwrap();
    r.copy("good", NOW - 10);
    let line = |recovery_key, name| {
        let e = r.newest_by(false, &again(recovery_key)).unwrap_err();
        let start = format!("again --project p --record {name}");
        let line = e.lines().find(|l| l.starts_with(&start)).unwrap();
        line.strip_prefix(&start).unwrap().to_string()
    };
    assert_eq!(line(true, "bad"), " --accept-bad");
    assert_eq!(line(true, "good"), "");
    // The catalogue holds too little of these to open them with the host key.
    let key = " --recovery-key-file RECOVERY_KEY_FILE";
    assert_eq!(line(false, "bad"), format!(" --accept-bad{key}"));
    assert_eq!(line(false, "good"), key);
}

/// Two projects of nobody's have no owner in common.
#[test]
fn a_deleted_projects_database_is_its_owners_alone() {
    for (tenant, whose) in [(Some("t"), Whose::Deleted), (None, Whose::Others)] {
        let r = rows_of(tenant);
        r.copy("a", NOW - 30);
        r.make_again();
        assert_eq!(r.whose(), [whose]);
        match by_record(&r.control, "p", "a", false) {
            Ok(p) => assert!(tenant.is_some() && !p.same_project),
            Err(e) => {
                assert!(tenant.is_none());
                assert!(format!("{e:#}").contains("of another owner"), "{e:#}");
            }
        }
    }
}

#[test]
fn a_dropped_database_is_never_brought_back_unasked() {
    let r = rows();
    r.copy("a", NOW - 30);
    r.control.record_db_dropped("p").unwrap();
    assert_eq!(r.whose(), [Whose::Dropped]);
    assert!(that_lost_one(&r.control).unwrap().is_empty());
    r.newest(false).unwrap_err();
    r.newest(true).unwrap_err();
    r.control.set_deployed_tier("p", "colocated").unwrap();
    r.copy("b", NOW - 40);
    assert_eq!(r.newest(false).unwrap().0, "b");
}

/// One the keeper deleted, or was about to, is passed over like a bad one, and says why.
#[test]
fn a_copy_that_may_be_gone_is_not_picked() {
    use jkbase_backup::report::CopyName;
    let r = rows();
    for (name, taken) in [("a", 30), ("b", 20), ("c", 10)] {
        r.copy(name, NOW - taken);
    }
    let name = |record: &str| CopyName {
        record: record.into(),
        version_id: "1".into(),
    };
    let mut report = crate::offsite::watch::tests::report(1, NOW);
    report.gone_copies = vec![name("c")];
    report.deleting.copies = vec![name("b")];
    r.control.record_copies_there(&report).unwrap();
    assert_eq!(
        r.newest(false).unwrap(),
        (
            "a".into(),
            vec!["c GONE from the provider".into(), "b may be GONE".into()]
        )
    );
}
