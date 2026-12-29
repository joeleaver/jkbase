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
    hung(m, owner, fc)
}

/// It hangs, and that is written down. Whether it was news.
fn hung(m: &Moves, id: &str, fc: &FcProcess) -> bool {
    m.hung(id, fc).map(|news| m.keep(news)).is_some()
}

/// How many hangs count.
pub(crate) fn counted(m: &Moves) -> usize {
    m.state().night.iter().filter(|m| m.hung).count()
}

#[tokio::test]
async fn one_that_hung_isnt_moved_again_until_it_boots() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(2));
    let m = dirs.moves();
    m.may_move(&fcs.fc(0)).unwrap();
    assert!(hangs(&m, &fcs.fc(0), "a"));
    assert!(!hung(&m, "a", &fcs.fc(0)), "told once");
    assert_eq!(m.may_move(&fcs.fc(0)), Err(Refused::Hung));
    // Neither another's nor its own next one.
    m.may_move(&fcs.fc(1)).unwrap();
    let next = FcProcess {
        starttime: fcs.fc(0).starttime + 1,
        ..fcs.fc(0)
    };
    m.may_move(&next).unwrap();
    // Nor does a server's restart forget it.
    let m = dirs.moves();
    assert_eq!(m.may_move(&fcs.fc(0)), Err(Refused::Hung));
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
    let known = |id: &str, fc: &FcProcess| m.back(id, fc, "t".into()).known;
    assert_eq!(known("a", &fcs.fc(0)), Known::Hung);
    assert_eq!(known("b", &fcs.fc(0)), Known::Unsaid);
    assert_eq!(known("a", &fcs.fc(1)), Known::Unsaid);
}

/// A VM that woke on the copy's device was moved by nobody, and leaves it like any other. One that an
/// earlier server moved counts for nobody.
#[tokio::test]
async fn a_vm_that_woke_there_counts_from_the_way_back() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(1));
    let m = dirs.moves();
    m.back("woke", &fcs.fc(0), "t".into());
    assert!(hung(&m, "woke", &fcs.fc(0)));
    assert_eq!((counted(&m), m.state().tenants()), (1, (1, 1)));
    let pid = std::process::id();
    let starttime = m.began.unwrap() - 1;
    let adopted = FcProcess { pid, starttime };
    m.back("adopted", &adopted, "u".into());
    assert!(hung(&m, "adopted", &adopted));
    assert_eq!((counted(&m), m.state().tenants()), (1, (1, 1)));
}

#[tokio::test]
async fn one_that_came_back_untold_is_in_doubt_once() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(1));
    let (m, fc) = (dirs.moves(), fcs.fc(0));
    let is_in_doubt = || m.back("a", &fc, "t".into()).in_doubt;
    m.moved("a", &fc, Known::Well, "t".into());
    assert!(is_in_doubt() && !is_in_doubt());
    m.moved("a", &fc, Known::Well, "t".into());
    m.told("a", &fc, Way::There);
    assert!(!is_in_doubt());
    // It hung before: nothing was to be told.
    m.moved("a", &fc, Known::Hung, "t".into());
    assert!(!is_in_doubt());
}

/// Each until its own end: a way back in two tries has two, and one there says nothing of the other way.
#[tokio::test]
async fn a_look_goes_on_until_it_is_told() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(2));
    let (m, fc) = (dirs.moves(), fcs.fc(0));
    let goes_on = |id: &str| m.looked_at(id).map(|(_, way)| way);
    m.moved("a", &fc, Known::Well, "t".into());
    assert_eq!((goes_on("a"), goes_on("b")), (Some(Way::There), None));
    m.back("a", &fc, "t".into());
    m.back("a", &fc, "t".into());
    m.told("a", &fc, Way::There);
    m.told("a", &fc, Way::Back);
    assert_eq!(goes_on("a"), Some(Way::Back));
    m.told("a", &fc, Way::Back);
    assert_eq!(goes_on("a"), None);
    // No move is blamed for a hang before it.
    m.moved("a", &fc, Known::Hung, "t".into());
    m.back("a", &fc, "t".into());
    assert_eq!(goes_on("a"), None);
    // One that is gone hangs no more.
    let gone = FcProcess {
        starttime: fc.starttime + 1,
        ..fc
    };
    m.back("a", &gone, "t".into());
    assert_eq!(goes_on("a"), None);
}

/// The data directory's disk may stall: the brake is on before its file is, one thread writes that, and
/// nobody takes its absence for the operator's word. A hang meanwhile counts once he gave it.
#[tokio::test]
async fn the_brake_waits_for_no_disk_and_loses_no_hang() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(6));
    let m = dirs.moves();
    let news = |n: usize| {
        m.moved(&n.to_string(), &fcs.fc(n), Known::Well, n.to_string());
        m.hung(&n.to_string(), &fcs.fc(n)).unwrap()
    };
    let (first, second, third) = (news(0), news(1), news(2));
    assert_eq!(m.may_move(&fcs.fc(5)), Err(Refused::Held));
    m.keep(first);
    m.keep(second);
    m.keep(news(3));
    assert!(!dirs.held().exists(), "it is another's to write");
    assert_eq!(m.may_move(&fcs.fc(5)), Err(Refused::Held));
    m.keep(third);
    assert!(dirs.held().exists());
    std::fs::remove_file(dirs.held()).unwrap();
    assert_eq!(m.may_move(&fcs.fc(5)), Ok(()));
    assert_eq!(counted(&m), 1, "the one that nobody had seen");
}

/// One tenant with any number of VMs that hang, or say so, holds up nobody else's copies.
#[tokio::test]
async fn one_tenant_never_holds_the_moves() {
    let (dirs, fcs) = (Dirs::new(), Fcs::new(6));
    let m = dirs.moves();
    for n in 0..5 {
        m.moved(&n.to_string(), &fcs.fc(n), Known::Well, "one".into());
        assert!(hung(&m, &n.to_string(), &fcs.fc(n)));
    }
    m.may_move(&fcs.fc(5)).unwrap();
    // One that this server didn't move is marked, and counts for nobody.
    assert!(hung(&m, "x", &fcs.fc(5)));
    assert_eq!(counted(&m), 5);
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
    let why = m.may_move(&fcs.fc(4));
    assert_eq!(why, Err(Refused::Held), "it didn't hang itself");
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
