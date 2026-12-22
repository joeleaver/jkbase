//! Which copy is taken unasked, from rows alone.

use super::super::choose::{Whose, copies, lost_one, newest, that_lost_one};
use super::*;
use jkbase_control::store::{Project, ProjectState, SentObject};

const NOW: u64 = 1_800_000_000;

struct Rows {
    _dir: tempfile::TempDir,
    control: Store,
}

fn rows() -> Rows {
    let dir = tempfile::tempdir().unwrap();
    let control = Store::open(&dir.path().join("c.redb")).unwrap();
    let project = Project {
        id: "p".into(),
        name: "p".into(),
        tenant_id: Some("t".into()),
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

    fn newest(&self, lost: bool) -> Result<(String, usize), String> {
        newest(&self.control, "p", lost, NOW)
            .map(|n| (n.picked.copy.record.name, n.passed_over))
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
    assert_eq!(r.newest(false).unwrap(), ("c".into(), 0));
    r.bad("c");
    r.copy("ahead", NOW + 100_000);
    assert_eq!(r.newest(false).unwrap(), ("b".into(), 2));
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
    // And if that one is lost too.
    r.lose();
    let e = r.newest(true).unwrap_err();
    assert!(
        e.contains("copies of 2 databases") && e.contains("--record"),
        "{e}"
    );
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
