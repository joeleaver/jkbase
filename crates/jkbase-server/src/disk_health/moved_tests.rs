use super::*;
use crate::adoption::proc_starttime;
use std::process::{Child, Command};

/// Processes that live as long as this, for Firecrackers.
struct Fcs(Vec<Child>);

impl Fcs {
    fn new(n: usize) -> Self {
        let sleeps = || Command::new("sleep").arg("600").spawn().unwrap();
        Self((0..n).map(|_| sleeps()).collect())
    }

    fn fc(&self, n: usize) -> FcProcess {
        let pid = self.0[n].id();
        let starttime = proc_starttime(pid).unwrap();
        FcProcess { pid, starttime }
    }
}

impl Drop for Fcs {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct Dirs(tempfile::TempDir);

impl Dirs {
    fn new() -> Self {
        let dirs = Self(tempfile::tempdir().unwrap());
        for d in ["data", "marks"] {
            std::fs::create_dir(dirs.0.path().join(d)).unwrap();
        }
        dirs
    }

    /// As a server that starts has it.
    fn moves(&self) -> Moves {
        Moves::new(&self.0.path().join("data"), &self.0.path().join("marks"))
    }

    fn held(&self) -> PathBuf {
        self.0.path().join("data").join(HELD_FILE)
    }
}

/// The VM of `owner` is moved, and hangs.
fn hangs(m: &Moves, fc: &FcProcess, owner: &str) -> bool {
    m.moved(owner, fc, Known::Well, owner.into());
    m.hung(owner, fc)
}

#[tokio::test]
async fn one_that_hung_isnt_moved_again_until_it_boots() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(2));
    let m = dirs.moves();
    m.may_move(&fcs.fc(0)).unwrap();
    assert!(hangs(&m, &fcs.fc(0), "a"));
    assert!(!m.hung("a", &fcs.fc(0)), "told once");
    assert!(m.may_move(&fcs.fc(0)).unwrap_err().is::<NoAnswer>());
    // Neither another's nor its own next one.
    m.may_move(&fcs.fc(1)).unwrap();
    let next = FcProcess {
        starttime: fcs.fc(0).starttime + 1,
        ..fcs.fc(0)
    };
    m.may_move(&next).unwrap();
    // Nor does a server's restart forget it.
    let m = dirs.moves();
    assert!(m.may_move(&fcs.fc(0)).unwrap_err().is::<NoAnswer>());
    // A move that goes on meanwhile doesn't either.
    m.moved("b", &fcs.fc(1), Known::Well, "b".into());
    assert!(m.is_marked(&fcs.fc(0)));
}

#[tokio::test]
async fn a_mark_that_cant_be_written_or_read_counts_as_one() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(2));
    let marks = dirs.0.path().join("marks");
    std::fs::remove_dir(&marks).unwrap();
    let m = dirs.moves();
    assert!(hangs(&m, &fcs.fc(0), "a"));
    assert!(m.is_marked(&fcs.fc(0)) && !m.is_marked(&fcs.fc(1)));
    std::fs::write(&marks, "no directory").unwrap();
    assert!(dirs.moves().may_move(&fcs.fc(1)).is_err());
}

#[tokio::test]
async fn what_was_known_is_of_the_vm_that_was_moved() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(2));
    let m = dirs.moves();
    m.moved("a", &fcs.fc(0), Known::Hung, "t".into());
    assert_eq!(m.known("a", &fcs.fc(0)), Some(Known::Hung));
    assert_eq!(m.known("a", &fcs.fc(1)), None);
    assert_eq!(m.known("b", &fcs.fc(0)), None);
    assert_eq!(dirs.moves().known("a", &fcs.fc(0)), None);
}

/// One tenant with any number of VMs that hang, or say so, holds up nobody else's copies.
#[tokio::test]
async fn one_tenant_never_holds_the_moves() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(6));
    let m = dirs.moves();
    for n in 0..5 {
        m.moved(&n.to_string(), &fcs.fc(n), Known::Well, "one".into());
        assert!(m.hung(&n.to_string(), &fcs.fc(n)));
    }
    m.may_move(&fcs.fc(5)).unwrap();
    // One that this server didn't move is marked, and counts for nobody.
    assert!(m.hung("x", &fcs.fc(5)));
    assert_eq!(m.state().night.iter().filter(|m| m.hung).count(), 5);
}

#[tokio::test(start_paused = true)]
async fn three_tenants_hold_the_moves_until_the_operator_goes_on() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(5));
    let m = dirs.moves();
    for n in 0..2 {
        hangs(&m, &fcs.fc(n), &n.to_string());
    }
    m.may_move(&fcs.fc(4)).unwrap();
    hangs(&m, &fcs.fc(2), "2");
    let e = m.may_move(&fcs.fc(4)).unwrap_err();
    assert!(!e.is::<NoAnswer>(), "it didn't hang itself");
    let says = std::fs::read_to_string(dirs.held()).unwrap();
    assert!(says.contains("Remove this file"));
    // Not by itself, nor with the server.
    tokio::time::advance(NIGHT * 2).await;
    assert!(m.may_move(&fcs.fc(4)).is_err());
    let m = dirs.moves();
    assert!(m.may_move(&fcs.fc(4)).is_err());
    std::fs::remove_file(dirs.held()).unwrap();
    m.may_move(&fcs.fc(4)).unwrap();
    // What was looked at doesn't count again.
    let m = dirs.moves();
    for n in 0..3 {
        hangs(&m, &fcs.fc(n), &n.to_string());
    }
    std::fs::remove_file(dirs.held()).unwrap();
    hangs(&m, &fcs.fc(3), "3");
    m.may_move(&fcs.fc(4)).unwrap();
}

#[tokio::test(start_paused = true)]
async fn few_among_many_or_long_apart_hold_nothing() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(4));
    let m = dirs.moves();
    // Of 16 tenants three are less than a fifth, of 15 they aren't.
    for n in 0..13 {
        m.moved("x", &fcs.fc(3), Known::Well, format!("well {n}"));
    }
    for n in 0..3 {
        hangs(&m, &fcs.fc(n), &n.to_string());
    }
    m.may_move(&fcs.fc(3)).unwrap();

    let dirs = Dirs::new();
    let m = dirs.moves();
    for n in 0..3 {
        hangs(&m, &fcs.fc(n), &n.to_string());
        tokio::time::advance(NIGHT / 2 + Duration::from_secs(1)).await;
    }
    m.may_move(&fcs.fc(3)).unwrap();
}

#[tokio::test]
async fn a_brake_whose_file_cant_be_is_on() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(4));
    let data = dirs.0.path().join("data");
    std::fs::remove_dir(&data).unwrap();
    let m = dirs.moves();
    for n in 0..3 {
        hangs(&m, &fcs.fc(n), &n.to_string());
    }
    assert!(m.may_move(&fcs.fc(3)).is_err());
    std::fs::write(&data, "no directory").unwrap();
    assert!(dirs.moves().may_move(&fcs.fc(3)).is_err());
}
