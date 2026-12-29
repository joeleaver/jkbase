//! What is kept of a project's disks is its own, however often its id was registered: at the
//! server's start and in the command.

use super::super::owner::{self, Whose, reap_former, whose};
use super::*;

const REPLACE: [&str; 5] = ["--project", P, "--newest", "--replace", "--yes"];
const OLD: &[u8] = b"the one in use";
const THEIRS: &[u8] = b"of the project before";
const KEPT: &str = "replaced-1.img";

impl New {
    fn generation(&self) -> String {
        self.control().project_generation(P).unwrap().unwrap()
    }

    pub(super) fn whose(&self) -> Whose {
        whose(&self.places(P).own, P, &self.generation()).unwrap()
    }

    /// What a server that doesn't know `disk-restore` makes of a deletion, and then somebody else
    /// takes the id.
    pub(super) fn register_again(&self) {
        let control = self.control();
        let mut p = control.get_project(P).unwrap().unwrap();
        control.delete_project(P).unwrap();
        (p.generation, p.tenant_id) = (None, Some("somebody-else".into()));
        control.create_project(&p).unwrap();
        let _ = std::fs::remove_file(self.disk(P));
    }

    pub(super) fn start(&self) {
        let control = self.control();
        reap_former(&self.data(), |id| control.project_generation(id));
    }

    /// Something is kept, and `record` is in the file that says whose.
    fn leave(&self, record: Option<&str>) -> PathBuf {
        let own = self.places(P).own;
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join(KEPT), THEIRS).unwrap();
        if let Some(r) = record {
            std::fs::write(own.join("owner.json"), r).unwrap();
        }
        own
    }

    /// What the command says that names, or offers, a disk that is kept.
    pub(super) async fn names_kept(&self) -> bool {
        let said = self.done(&["--project", P]).await;
        said.contains("replaced-") || said.contains("is kept")
    }
}

/// One disk was replaced and is kept.
async fn replaced() -> New {
    let (l, ..) = lost().await;
    l.make_disk(P, OLD);
    l.done(&REPLACE).await;
    assert_eq!(l.whose(), Whose::Theirs);
    l
}

#[tokio::test]
async fn at_the_start() {
    let l = replaced().await;
    l.start();
    assert!(l.names_kept().await);
    assert!(l.kept(P) == [OLD]);

    l.register_again();
    l.make_disk(P, b"the new project's");
    assert_eq!(l.whose(), Whose::Formers);
    // Before the server's next start, too.
    let said = l.done(&["--project", P]).await;
    assert!(said.contains("isn't this one's"), "{said}");
    assert!(!l.names_kept().await);
    l.start();
    assert!(!l.places(P).own.exists());
    let left: Vec<_> = l.files().into_values().collect();
    assert!(left == [b"the new project's"]);
}

/// The control store says nothing of whose it is: that is no reason to delete it.
#[tokio::test]
async fn no_answer_deletes_nothing() {
    let l = replaced().await;
    l.register_again();
    let was = l.files();
    reap_former(&l.data(), |_| anyhow::bail!("unreadable"));
    reap_former(&l.data(), |_| Ok(None));
    assert!(l.files() == was);
}

/// The new project's own copy takes the place of its own disk: what was there of the former goes
/// first, and only the new one's is kept.
#[tokio::test]
async fn in_the_command() {
    let (l, p, _) = lost().await;
    l.make_disk(P, OLD);
    let own = l.leave(None);
    owner::record(&own, P, "a generation before").unwrap();
    std::fs::write(own.join("restored.json"), "{}").unwrap();
    std::fs::create_dir(own.join("dir")).unwrap();
    assert!(!l.names_kept().await);
    let said = l.done(&REPLACE).await;
    assert!(!said.contains(KEPT), "{said}");
    l.assert_placed(P, &p, &l.copies(P)[0]);
    assert!(l.kept(P) == [OLD]);
    assert_eq!(l.whose(), Whose::Theirs);
    assert!(!l.files().into_values().any(|f| f == THEIRS));
}

/// No run leaves that. It may be anybody's, so it is neither deleted nor given to anybody.
#[tokio::test]
async fn a_disk_of_nobody_knows_whom() {
    let (l, p, _) = lost().await;
    let other = format!(
        "{{\"project\":\"{OTHER}\",\"generation\":\"{}\"}}",
        l.generation()
    );
    for record in [None, Some(""), Some("{\"project\":\"sh"), Some(&other)] {
        let own = l.leave(record);
        l.start();
        assert!(own.join(KEPT).exists(), "{record:?}");
        assert!(!l.names_kept().await, "{record:?}");
        let said = l.done(&["--project", P]).await;
        assert!(said.contains("Give it to nobody"), "{said}");
        for here in [false, true] {
            if here {
                l.make_disk(P, OLD);
            }
            let e = l.refused(&REPLACE).await;
            assert!(e.contains("move it out of there"), "{record:?}: {e}");
        }
        std::fs::remove_file(l.disk(P)).unwrap();
        std::fs::remove_dir_all(own).unwrap();
    }
    // As it says.
    l.done(&REPLACE).await;
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

/// A run was cut off before the record was whole: no disk is there yet, and the next goes on.
#[tokio::test]
async fn cut_off_before_the_record() {
    for left in [None, Some("owner.tmp"), Some("owner.json")] {
        let (l, p, _) = lost().await;
        l.make_disk(P, OLD);
        let own = l.places(P).own;
        std::fs::create_dir_all(&own).unwrap();
        if let Some(f) = left {
            std::fs::write(own.join(f), "{\"proj").unwrap();
        }
        assert_eq!(l.whose(), Whose::Nobodys);
        l.start();
        l.done(&REPLACE).await;
        l.assert_placed(P, &p, &l.copies(P)[0]);
        assert!(l.kept(P) == [OLD]);
    }
}

/// Removing it stopped halfway: what is left still says whose it was, and the next start goes on.
#[tokio::test]
async fn the_record_goes_last() {
    let l = replaced().await;
    l.register_again();
    let own = l.places(P).own;
    let stuck = own.join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("f"), b"").unwrap();
    let mode = |m| std::fs::set_permissions(&stuck, PermissionsExt::from_mode(m)).unwrap();
    mode(0o500);
    l.start();
    assert_eq!(l.whose(), Whose::Formers);
    mode(0o700);
    l.start();
    assert!(!own.exists());
}
