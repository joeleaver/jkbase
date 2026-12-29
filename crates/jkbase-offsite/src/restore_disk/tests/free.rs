//! A disk in use, with `--replace`: its own VM is ended, and only when nothing else can refuse; its
//! loops go after that. Who is whose is in `holders.rs`.

use super::crash::crash;
use super::mail::{self, machine as mail_machine};
use super::*;
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use std::rc::Rc;

const REPLACE: [&str; 5] = ["--project", P, "--newest", "--replace", "--yes"];
const OLD: &[u8] = b"the one in use";
const ON: &str = "/dev/loop7";

/// Who has the disk whose loops are [`LOOPS`].
pub(super) struct Host {
    /// Somebody but its VM does, or that can't be told.
    stranger: bool,
    /// Somebody else has it open for so many looks more.
    passing: usize,
    runs: bool,
    wont_die: bool,
    /// Its loops can't be released.
    wont_let_go: bool,
    /// They are said to be, and are there.
    lies: bool,
    /// All that was asked of it.
    asked: Vec<String>,
}

impl Host {
    pub(super) const STRANGERS: Self = Self::new(true, false);
    const VM: Self = Self::new(false, true);

    const fn new(stranger: bool, runs: bool) -> Self {
        Self {
            stranger,
            passing: 0,
            runs,
            wont_die: false,
            wont_let_go: false,
            lies: false,
            asked: Vec::new(),
        }
    }
}

pub(super) struct Fake;

fn ask(what: &str, of: &str, image: Option<&Path>) {
    let image = image.map_or(String::new(), |i| {
        format!(" {}", i.file_name().unwrap().to_str().unwrap())
    });
    HOST.with_borrow_mut(|h| h.asked.push(format!("{what}{of}{image}")));
}

#[async_trait(?Send)]
impl Holders for Fake {
    fn look(&self, vm: &str, image: &Path) -> Result<bool> {
        ask("look ", vm, Some(image));
        HOST.with_borrow_mut(|h| {
            ensure!(!h.stranger, "somebody else has it");
            if h.passing > 0 {
                h.passing -= 1;
                return Err(OpenElsewhere("open in process 5".into()).into());
            }
            Ok(h.runs)
        })
    }

    async fn end(&self, vm: &str) -> Result<()> {
        ask("end ", vm, None);
        HOST.with_borrow_mut(|h| {
            ensure!(!h.wont_die, "it survived");
            h.runs = false;
            Ok(())
        })
    }

    async fn release(&self, image: &Path) -> Result<()> {
        ask("release", "", Some(image));
        HOST.with_borrow(|h| {
            ensure!(!h.runs, "released under a running VM");
            ensure!(!h.wont_let_go, "still in use");
            if !h.lies {
                LOOPS.take();
            }
            Ok(())
        })
    }
}

fn asked() -> Vec<String> {
    HOST.with_borrow_mut(|h| std::mem::take(&mut h.asked))
}

/// Nothing but looks.
fn unharmed(what: &str) {
    let asked = asked();
    assert!(
        asked.iter().all(|a| a.starts_with("look ")),
        "{what}: {asked:?}"
    );
    assert!(LOOPS.with_borrow(|l| *l == [ON]), "{what}");
}

fn busy(host: Host) {
    HOST.set(host);
    LOOPS.set(vec![ON.into()]);
}

/// `shop` has a disk that its VM runs on.
async fn running() -> (New, Vec<u8>) {
    let (l, p, _) = lost().await;
    l.make_disk(P, OLD);
    busy(Host::VM);
    (l, p)
}

#[tokio::test]
async fn its_vm_ends_then_its_loops_go_then_the_copy_is_placed() {
    let (l, p) = running().await;
    let steps = Rc::new(RefCell::new(Vec::new()));
    let (to, disk) = (steps.clone(), l.disk(P));
    let each = Box::new(move |s| {
        if s == Step::Fetched {
            unharmed("fetched");
        }
        if matches!(s, Step::Stopped | Step::Freed) {
            assert_eq!(std::fs::read(&disk)?, OLD);
        }
        to.borrow_mut().push(s);
        Ok(())
    });
    let r = l.run_after(&REPLACE, &Interrupt::default(), each).await;
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(
        asked(),
        ["look shop shop.img", "end shop", "release shop.img"]
    );
    use Step::*;
    let want = [Fetched, Stopped, Freed, Forgot, Owned, Kept, Noted, Placed];
    assert_eq!(*steps.borrow(), want);
    l.assert_placed(P, &p, &l.copies(P)[0]);
    assert!(l.kept(P) == [OLD]);
}

/// The mail server's VM, and not the app's.
#[tokio::test]
async fn a_mail_disk() {
    let m = mail_machine(true).await;
    busy(Host::VM);
    m.l.done(&mail::REPLACE).await;
    let look = "look shop.mail shop.mail.img";
    assert_eq!(
        asked(),
        [look, look, "end shop.mail", "release shop.mail.img"]
    );
    m.assert_placed(true, "in use");
}

/// What is on record of a mail disk is asked for once more when the copy is there, and can't be read:
/// before its VM ends, not after.
#[tokio::test]
async fn a_mail_disk_nothing_can_be_told_of() {
    let m = mail_machine(true).await;
    busy(Host::VM);
    std::fs::create_dir(m.at("data-disks/shop.mail.restored")).unwrap();
    let r = m.l.run(&mail::REPLACE).await;
    assert!(
        r.code == 1 && !r.err.contains("was stopped"),
        "{}{}",
        r.out,
        r.err
    );
    unharmed("its record can't be read");
    assert_eq!(m.live().unwrap(), mail::OLD);
}

/// Nobody has it: no VM is looked for, nor ended.
#[tokio::test]
async fn a_disk_nobody_has() {
    let (l, p) = running().await;
    LOOPS.take();
    l.done(&REPLACE).await;
    assert!(asked().is_empty());
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

#[tokio::test]
async fn whatever_can_refuse_does_so_while_the_vm_runs() {
    let (l, _) = running().await;
    let e = l.refused(&["--project", P, "--newest"]).await;
    assert!(e.contains("add --replace") && e.contains("its VM"), "{e}");
    unharmed("without --replace");

    let e = l.refused(&["--project", P, "--newest", "--replace"]).await;
    assert!(e.contains("Add --yes"), "{e}");
    unharmed("nobody to ask");
    let asks = ["--project", P, "--newest", "--replace"];
    let r = l.typed(&asks, Some("other\n"), &Interrupt::default()).await;
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("The app's VM is stopped for this"),
        "{}",
        r.err
    );
    unharmed("the wrong id");

    FREE.set(Some(1));
    l.refused(&REPLACE).await;
    FREE.set(None);
    unharmed("no room");

    // The copy can't be had, or isn't what was sent.
    let all = l.s3.state().objects.clone();
    l.s3.state().objects.clear();
    let e = l.refused(&REPLACE).await;
    assert!(!e.contains("was stopped"), "{e}");
    unharmed("no copy");
    l.s3.state().objects = all;

    let stranger = || HOST.with_borrow_mut(|h| h.stranger = true);
    let came = Box::new(move |_| {
        stranger();
        Ok(())
    });
    let r = l.run_after(&REPLACE, &Interrupt::default(), came).await;
    assert!(r.err.contains("somebody else has it"), "{}", r.err);
    assert!(r.code == 1 && std::fs::read(l.disk(P)).unwrap() == OLD);
    unharmed("somebody else came while it was fetched");
    let e = l.refused(&REPLACE).await;
    for says in [
        "in use (/dev/loop7)",
        "somebody else has it",
        "Nothing was stopped",
        "restart the machine",
    ] {
        assert!(e.contains(says), "{e}");
    }
    assert_eq!(asked(), ["look shop shop.img"], "before the fetch");
}

/// Who only looks in while the copy is there already costs nothing; who stays does, and so does one at
/// the start, when nothing was fetched.
#[tokio::test]
async fn a_passing_opener_is_waited_for() {
    let comes = |looks: usize| -> Box<dyn Fn(Step) -> Result<()>> {
        Box::new(move |s| {
            if s == Step::Fetched {
                HOST.with_borrow_mut(|h| h.passing = looks);
            }
            Ok(())
        })
    };
    let (l, _) = running().await;
    let r = l
        .run_after(&REPLACE, &Interrupt::default(), comes(usize::MAX))
        .await;
    assert!(r.code == 1 && r.err.contains("process 5"), "{}", r.err);
    assert!(r.err.contains("Nothing was stopped"), "{}", r.err);
    unharmed("it stays");
    let e = l.refused(&REPLACE).await;
    assert!(e.contains("process 5"), "{e}");
    assert_eq!(asked(), ["look shop shop.img"], "at the start");

    let (l, p) = running().await;
    let r = l.run_after(&REPLACE, &Interrupt::default(), comes(2)).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let look = "look shop shop.img";
    let want = [look, look, look, look, "end shop", "release shop.img"];
    assert_eq!(asked(), want);
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

/// `--all` puts back lost disks only: what is in use then is a disk that was deleted, and stays so.
#[tokio::test]
async fn all_ends_nothing() {
    let (l, ..) = lost().await;
    busy(Host::VM);
    let r = l.run(&["--all"]).await;
    assert!(
        r.code == 1 && r.err.contains("in use (/dev/loop7)"),
        "{}",
        r.err
    );
    assert!(asked().is_empty());
    let e = l.refused(&REPLACE).await;
    // The device is the last way to what is on it.
    for says in [
        "in use (/dev/loop7)",
        "disk that was deleted",
        "copy the device",
    ] {
        assert!(e.contains(says), "{e}");
    }
    assert!(asked().is_empty());
}

#[tokio::test]
async fn a_vm_that_survives_keeps_its_loops_and_disk() {
    let (l, p) = running().await;
    HOST.with_borrow_mut(|h| h.wont_die = true);
    let was = l.files();
    let r = l.run(&REPLACE).await;
    assert!(r.code == 1 && l.files() == was, "{}", r.err);
    for says in [
        "it survived",
        "restart the machine",
        "was stopped for this",
        "No disk was placed",
    ] {
        assert!(r.err.contains(says), "{}", r.err);
    }
    let look = "look shop shop.img";
    assert_eq!(asked(), [look, look, "end shop"]);

    // It is gone, and its loops are not.
    for lies in [false, true] {
        HOST.set(Host {
            wont_let_go: !lies,
            lies,
            ..Host::VM
        });
        let r = l.run(&REPLACE).await;
        assert!(r.code == 1 && l.files() == was, "{}", r.err);
        assert!(
            r.err.contains("still in use") || r.err.contains("in use (/dev/loop7)"),
            "{}",
            r.err
        );
        assert_eq!(asked(), [look, look, "end shop", "release shop.img"]);
    }
    HOST.with_borrow_mut(|h| h.lies = false);
    l.done(&REPLACE).await;
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

#[tokio::test]
async fn cut_off_anywhere_a_rerun_finishes() {
    use Step::*;
    for at in [Fetched, Stopped, Freed, Forgot, Owned, Kept, Noted] {
        let (l, p) = running().await;
        crash(&l, &REPLACE, at).await;
        assert_eq!(std::fs::read(l.disk(P)).unwrap(), OLD, "{at:?}");
        let runs = HOST.with_borrow(|h| h.runs);
        assert_eq!(runs, at == Fetched, "{at:?}");
        let on = LOOPS.with_borrow(|l| !l.is_empty());
        assert_eq!(on, matches!(at, Fetched | Stopped), "{at:?}");
        l.done(&REPLACE).await;
        l.assert_placed(P, &p, &l.copies(P)[0]);
        assert!(l.kept(P) == [OLD], "{at:?}");

        let m = mail_machine(true).await;
        busy(Host::VM);
        crash(&m.l, &mail::REPLACE, at).await;
        m.l.done(&mail::REPLACE).await;
        m.assert_placed(true, &format!("{at:?}"));
    }
}

/// From the VM's end on, a signal waits, and an error says that the VM was stopped.
#[tokio::test]
async fn a_signal_once_the_vm_is_stopped() {
    let (l, p) = running().await;
    let stop = Rc::new(Interrupt::default());
    let s = stop.clone();
    let stopped = Box::new(move |at| {
        if at == Step::Stopped {
            assert_eq!(s.hit(&mut Vec::new(), || 7), None);
        }
        Ok(())
    });
    let r = l.run_after(&REPLACE, &stop, stopped).await;
    assert_eq!(r.code, 0, "{}", r.err);
    l.assert_placed(P, &p, &l.copies(P)[0]);

    let (l, _) = running().await;
    let fails = Box::new(|at| match at {
        Step::Freed => bail!("failed"),
        _ => Ok(()),
    });
    let r = l.run_after(&REPLACE, &Interrupt::default(), fails).await;
    assert!(r.err.contains("was stopped for this"), "{}", r.err);
    assert_eq!(std::fs::read(l.disk(P)).unwrap(), OLD);
}
