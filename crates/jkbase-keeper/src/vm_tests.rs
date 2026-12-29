use super::*;
use jkbase_seal::ObjectId;
use std::os::unix::net::UnixListener;

/// A starter that runs no VM: `act` gets the drives' directory and says what goes back.
struct Rig {
    dir: tempfile::TempDir,
    checker: VmChecker,
}

const MAIN: &[u8] = &[7; 1024];

impl Rig {
    fn new(mut act: impl FnMut(&Path, Order) -> Vec<u8> + Send + 'static) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let listen = UnixListener::bind(&socket).unwrap();
        std::fs::write(dir.path().join("main"), MAIN).unwrap();
        let work = dir.path().to_owned();
        std::thread::spawn(move || {
            for s in listen.incoming() {
                let mut s = s.unwrap();
                let mut line = String::new();
                // Drops the descriptors.
                BufReader::new(&s).read_line(&mut line).unwrap();
                let laid = std::fs::read_dir(&work).unwrap().map(|e| e.unwrap().path());
                let laid = laid.into_iter().find(|p| p.is_dir()).unwrap();
                let _ = s.write_all(&act(&laid, serde_json::from_str(&line).unwrap()));
            }
        });
        let checker = VmChecker {
            socket,
            mem_mib: 512,
            keep_free: 0,
        };
        Self { dir, checker }
    }

    fn check(&self, kind: CopyKind, parts: &[Part], limit: u64) -> Outcome {
        let main = self.dir.path().join("main");
        let files = CopyFiles {
            kind,
            main: &main,
            parts,
            index_seq: Some(9),
            full: false,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let said = rt.block_on(self.checker.check(files, Duration::from_secs(limit)));
        // Whatever happened, nothing is left beside the copy.
        assert_eq!(std::fs::read_dir(self.dir.path()).unwrap().count(), 2);
        said
    }

    fn files(&self) -> Outcome {
        self.check(CopyKind::Item(ItemKind::Files), &[], 3600)
    }
}

fn reply(end: End) -> Vec<u8> {
    let console = "the console".into();
    let mut line = serde_json::to_vec(&Reply { end, console }).unwrap();
    line.push(b'\n');
    line
}

fn answering(bytes: Vec<u8>, end: End) -> Outcome {
    let rig = Rig::new(move |laid, _| {
        std::fs::write(laid.join("answer"), &bytes).unwrap();
        reply(end.clone())
    });
    rig.files()
}

fn unsure(o: &Outcome, why: &str) {
    assert!(
        matches!(o, Outcome::CouldNotTell(w) if w.contains(why)),
        "{o:?}, wanted {why:?}"
    );
}

#[test]
fn an_answer_is_passed_on_and_nothing_else_is_one() {
    let good = Answer::Good(Good::default()).encode().to_vec();
    assert_eq!(
        answering(good.clone(), End::Exited),
        Outcome::Good(Good::default())
    );
    let torn = Answer::Bad("torn".into()).encode().to_vec();
    assert_eq!(answering(torn, End::Exited), Outcome::Bad("torn".into()));
    let full = Answer::CouldNotTell("full".into()).encode().to_vec();
    unsure(&answering(full, End::Exited), "full");

    unsure(&answering(vec![0; 4096], End::Exited), "the console");
    unsure(&answering(vec![0xff; 4096], End::Exited), "no answer");
    unsure(&answering(b"good".to_vec(), End::Exited), "");
    // Written, and then the VM hung or fell over: that isn't how a check ends.
    let hung = answering(good.clone(), End::TimedOut);
    assert!(
        matches!(&hung, Outcome::TookTooLong(w) if w.contains("ended")),
        "{hung:?}"
    );
    unsure(&answering(good, End::Failed("no KVM".into())), "no KVM");
}

#[test]
fn a_starter_that_talks_nonsense_or_not_at_all_decides_nothing() {
    unsure(&Rig::new(|_, _| b"{}\n".to_vec()).files(), "no sense");
    unsure(&Rig::new(|_, _| vec![b'x'; 1 << 20]).files(), "");
    unsure(&Rig::new(|_, _| Vec::new()).files(), "without a word");
    let mut none = Rig::new(|_, _| Vec::new());
    none.checker.socket.set_extension("gone");
    unsure(&none.files(), "socket");
}

#[test]
fn a_busy_unit_is_asked_again() {
    let mut n = 0;
    let rig = Rig::new(move |laid, _| {
        n += 1;
        if n < 3 {
            return Vec::new();
        }
        std::fs::write(laid.join("answer"), Answer::Good(Good::default()).encode()).unwrap();
        reply(End::Exited)
    });
    assert_eq!(rig.files(), Outcome::Good(Good::default()));
}

#[test]
fn the_vm_is_told_what_the_copy_must_hold() {
    let part = |i: u8| Part {
        id: ObjectId::from_bytes([i; 16]),
        facts: [i * 10; 32],
    };
    let rig = Rig::new(|laid, order| {
        let q = std::fs::read(laid.join("question")).unwrap();
        assert_eq!(q.len(), 1024);
        let head = Question::decode(q[..512].try_into().unwrap()).unwrap();
        let want = Question {
            kind: Kind::Files,
            len: MAIN.len() as u64,
            index_seq: Some(9),
            parts: 2,
        };
        let table = &q[512..512 + 96];
        let facts = [3, 5].map(|i| jkbase_common::copy_check::part_facts(table, &[i; 16]));
        let ok = head == want && facts == [Some([30; 32]), Some([50; 32])] && order.seconds == 60;
        let ok = ok && !order.database && order.mem_mib == 512;
        std::fs::write(laid.join("answer"), Answer::Bad(ok.to_string()).encode()).unwrap();
        reply(End::Exited)
    });
    let said = rig.check(CopyKind::Item(ItemKind::Files), &[part(3), part(5)], 60);
    assert_eq!(said, Outcome::Bad("true".into()));
}

#[test]
fn what_no_vm_is_needed_for() {
    let mut rig = Rig::new(|_, _| panic!("no VM is asked for"));
    for (kind, knows) in [
        (CopyKind::ControlStore, true),
        (CopyKind::Item(ItemKind::Files), true),
        (CopyKind::Item(ItemKind::Database), true),
        (CopyKind::Item(ItemKind::Disk), true),
        (CopyKind::Item(ItemKind::Mail), true),
    ] {
        assert_eq!(rig.checker.knows(kind), knows);
    }
    rig.checker.keep_free = u64::MAX;
    unsure(&rig.files(), "no room");
    for len in [0, 1000] {
        std::fs::write(rig.dir.path().join("main"), vec![1; len]).unwrap();
        assert!(matches!(rig.files(), Outcome::Bad(_)));
    }
}

#[test]
fn a_large_index_gets_the_time_a_slow_disk_needs() {
    let hours = |kind, gib: u64| own_time(kind, gib << 30).as_secs() / 3600;
    assert_eq!(own_time(Kind::Files, 0), Duration::from_secs(600));
    assert_eq!(hours(Kind::Files, 4), 4);
    assert_eq!(hours(Kind::Database, 40), 5);
    assert_eq!(hours(Kind::Disk, 40), 5);
}

/// The guest writes to a disk's image, so the room for all of it is set aside first and what is
/// in it stays as it was. No other copy may be written.
#[test]
fn only_a_disk_is_handed_over_to_be_written() {
    for (kind, disk) in [(ItemKind::Disk, true), (ItemKind::Files, false)] {
        let rig = Rig::new(move |laid, order| {
            let main = std::fs::metadata(laid.with_file_name("main")).unwrap();
            let whole = main.blocks() * 512 >= main.len();
            let writable = main.permissions().mode() & 0o222 == 0o222;
            let ok = (order.disk, writable, whole) == (disk, disk, disk);
            let answer = Answer::Bad(format!("{ok}")).encode();
            std::fs::write(laid.join("answer"), answer).unwrap();
            reply(End::Exited)
        });
        let main = File::create(rig.dir.path().join("main")).unwrap();
        main.set_len(4 << 20).unwrap();
        (&main).write_all(b"start").unwrap();
        let said = rig.check(CopyKind::Item(kind), &[], 60);
        assert_eq!(said, Outcome::Bad("true".into()), "{kind:?}");
        let after = std::fs::read(rig.dir.path().join("main")).unwrap();
        assert!(after.starts_with(b"start\0") && after.len() == 4 << 20);
    }
}

/// Too little room for what the guest may write is no verdict, and no VM is started.
#[test]
fn a_disk_without_room_for_its_holes_is_not_judged() {
    let mut rig = Rig::new(|_, _| panic!("no VM is asked for"));
    let main = File::create(rig.dir.path().join("main")).unwrap();
    main.set_len(4 << 30).unwrap();
    let free = free_bytes(rig.dir.path()).unwrap();
    // Room for the scratch disk and 1 GiB.
    rig.checker.keep_free = free.saturating_sub(1 << 30);
    let disk = CopyKind::Item(ItemKind::Disk);
    unsure(&rig.check(disk, &[], 60), "no room");
}

/// Its starter knows it by the order, and it gets a disk's time besides the server's own.
#[test]
fn a_mail_disk_is_a_disk_and_a_server_beside_it() {
    let some = Kind::Mail { every: false };
    let every = Kind::Mail { every: true };
    let gib = 1 << 30;
    // The last is for the store, read whole.
    let more = Duration::from_secs(BASE_SECS + 128);
    assert_eq!(own_time(some, gib), own_time(Kind::Disk, gib) + more);
    assert_eq!(
        own_time(every, gib),
        own_time(some, gib) + Duration::from_secs(512)
    );
    assert_eq!(scratch_size(some, 4 * gib), 2 * gib);
    assert_eq!(
        guest_kind(CopyKind::Item(ItemKind::Mail), true),
        Some(every)
    );
}

/// The starter attaches the mail server's layers by it.
#[test]
fn the_order_of_a_mail_disk_says_that_it_is_one() {
    for (kind, mail) in [(ItemKind::Mail, true), (ItemKind::Disk, false)] {
        let (said, order) = said_good(CopyKind::Item(kind), (false, false));
        assert!(matches!(said, Outcome::Good(_)), "{kind:?}: {said:?}");
        assert_eq!((order.mail, order.disk), (mail, true), "{kind:?}");
    }
}

/// A guest its copy took over says what it likes; an older server would refuse everyone's
/// verdicts over it.
#[test]
fn only_a_mail_disks_check_can_say_what_only_it_finds() {
    let kinds = [ItemKind::Disk, ItemKind::Database, ItemKind::Files].map(CopyKind::Item);
    for facts in [(true, false), (false, true), (true, true)] {
        let (said, _) = said_good(CopyKind::Item(ItemKind::Mail), facts);
        let Outcome::Good(good) = said else {
            panic!("{said:?}");
        };
        assert_eq!((good.newest_may_be_missing, good.whole_store), facts);
        assert_eq!(good.what, "all of it");
        for kind in kinds.into_iter().chain([CopyKind::ControlStore]) {
            let (said, _) = said_good(kind, facts);
            assert!(
                matches!(said, Outcome::CouldNotTell(_)),
                "{kind:?}: {said:?}"
            );
        }
    }
    for kind in kinds.into_iter().chain([CopyKind::ControlStore]) {
        let (said, _) = said_good(kind, (false, false));
        assert!(matches!(said, Outcome::Good(_)), "{kind:?}: {said:?}");
    }
}

/// What is made of a guest that calls its copy good, with whether the newest may be missing and
/// whether it read the whole store; and what the starter was asked for.
fn said_good(
    kind: CopyKind,
    (newest_may_be_missing, whole_store): (bool, bool),
) -> (Outcome, Order) {
    let (tx, rx) = std::sync::mpsc::channel();
    let rig = Rig::new(move |laid, order| {
        tx.send(order).unwrap();
        let said = Answer::Good(Good {
            what: "all of it".into(),
            newest_may_be_missing,
            whole_store,
        });
        std::fs::write(laid.join("answer"), said.encode()).unwrap();
        reply(End::Exited)
    });
    (rig.check(kind, &[], 60), rx.recv().unwrap())
}
