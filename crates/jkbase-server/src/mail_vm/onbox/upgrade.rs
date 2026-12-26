//! On-box: upgrades of a real mail server, forward and back (docs/managed-mailboxes-design.md §3.6).
//! Run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::upgrade::an_upgrade_goes_forward_or_back`, and with
//! - `JKB_NEWER_BASELAYERS`: a second layer store, whose mail layer is another build with the same
//!   schema of its store: the pass goes from one to the other and back again
//! - `JKB_FILL_MIB`: how much mail there is, 64 if not set. The disk is made big enough for it.
//!
//! About 20 minutes, of which a version that never answers takes five.
//!
//! `mail_vm::onbox::upgrade::how_long_a_copy_takes` is one good upgrade of as much mail, with its times.
//!
//! Letters on their way meanwhile: `letters.rs`. Not covered: a power cut.

use super::client::{Imap, Mail, User};
use super::world::World;
use super::{ID, Server, input, ports, shop, vmm, wait_for};
use jkbase_common::vm_paths;
use jkbase_control::store::{By, QuotaLimits, Store};
use serde_json::Value;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const SOURCE: &str = "https://onbox.example/source-1";
/// A version that hangs has five minutes to answer, and the copy comes on top.
const OVER_MOST: Duration = Duration::from_secs(900);

struct Pass<'a> {
    world: &'a World,
    data: &'a Path,
    server: Server,
    user: User,
    /// Of the host's own ports.
    imap: u16,
    /// Letters it must have.
    letters: usize,
}

impl Pass<'_> {
    fn image(&self) -> PathBuf {
        vm_paths::metadata_image(self.data, ID)
    }

    /// The layers its VM boots with.
    fn layers(&self) -> Vec<PathBuf> {
        crate::layer_plan::try_read_layer_paths(&self.image()).unwrap()
    }

    /// A client at the host's port; `Err` with what it is told instead of a welcome.
    fn client(&self) -> Result<Imap<ports::Tls>, String> {
        let facts = crate::layer_plan::mail_facts_of(&self.image());
        let name = facts.unwrap().unwrap().hostname;
        let stream = ports::tls(self.data, &name, ports::dial(self.imap));
        Imap::signs_in(stream, &self.user)
    }

    /// The server is killed where it is, and another one comes.
    fn killed(&mut self) {
        self.server.kill();
        self.next_server();
    }

    fn next_server(&mut self) {
        self.server = Server::start(SOURCE);
        self.imap = imap_port(&mut self.server);
    }

    fn begin(&mut self) {
        self.server.does("upgrade");
        let told = self.client().err().expect("the gate is closed");
        assert!(told.contains("BYE"), "{told}");
    }

    /// Until the record says `step`, or is past it.
    fn until_step(&mut self, step: &str) {
        let begun = Instant::now();
        loop {
            let state = self.server.ask("step");
            if state["upgrade"]["step"] == step {
                return;
            }
            assert_eq!(state["plane"], "upgrading", "{step} was missed: {state}");
            assert!(begun.elapsed() < OVER_MOST, "{step}: {state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The upgrade is over at `step` and the plane serves, with all its mail. Why it went back.
    fn ends(&mut self, what: &str, step: &str) -> Value {
        let begun = Instant::now();
        let state = loop {
            let state = self.server.ask("state");
            let up = state["ready"] == true && state["vm"] == "Some(Running)" && vmm().is_some();
            if state["plane"] == "on" && up {
                break state;
            }
            assert!(begun.elapsed() < OVER_MOST, "{what}: {state}");
            std::thread::sleep(Duration::from_millis(200));
        };
        println!("{what}: serves after {:.1?}", begun.elapsed());
        assert_eq!(state["upgrade"]["step"], step, "{what}: {state}");

        // The old password, by the port and in the VM itself, and the secret this version was given.
        assert_eq!(self.client().unwrap().count(), self.letters, "{what}");
        let ip = state["ip"].as_str().unwrap();
        let facts = crate::layer_plan::mail_facts_of(&self.image());
        let mail = Mail::new(ip, &facts.unwrap().unwrap().admin_secret);
        assert!(mail.is_the_hosts(), "{what}: its management secret");
        mail.append(&self.user, 100_000 + self.letters as u64, 1 << 10)
            .unwrap();
        self.letters += 1;

        let disk = self.data.join("mail/data-disks/shop.mail.img");
        assert_eq!(self.world.loops(&disk), 1, "{what}");
        let kept = step == "kept";
        for file in [&disk, &self.image()] {
            assert_eq!(vm_paths::kept(file).exists(), kept, "{what}: {file:?}");
        }
        assert!(!vm_paths::kept_part(&disk).exists(), "{what}");
        state["upgrade"]["why"].clone()
    }
}

fn imap_port(server: &mut Server) -> u16 {
    let numbers: Vec<u16> = serde_json::from_value(server.ask("ports")).unwrap();
    numbers[0]
}

/// Room in the project's quota for a disk, its copy and their images.
pub(super) fn room_for_copies(data: &Path, bytes: u64) {
    let store = Store::open(&data.join("control.redb")).unwrap();
    let limits = QuotaLimits {
        storage_bytes_max: bytes,
        ..store.get_quota("shop").unwrap()
    };
    store.set_quota("shop", &limits).unwrap();
}

/// A project with as much mail as `JKB_FILL_MIB` says, in letters of 8 MiB.
fn filled(world: &World) -> Pass<'_> {
    let data = &world.data;
    let fill: usize = match std::env::var("JKB_FILL_MIB") {
        Ok(mib) => mib.parse().expect("JKB_FILL_MIB"),
        Err(_) => 64,
    };
    shop(data);
    let bytes = (fill as u64) << 20;
    room_for_copies(data, (8 << 30) + 4 * bytes);
    if fill > 256 {
        // The disk goes by what is promised to the mailboxes. Nobody makes this one in the VM.
        let store = Store::open(&data.join("control.redb")).unwrap();
        let by = By {
            tenant_id: "t1",
            platform_domain: "onbox.example",
            operator: false,
        };
        let free = Default::default();
        let made = store.add_mailbox("shop", by, "big@shop.example", Some(bytes), free, 5);
        made.unwrap().unwrap();
    }
    let mut server = Server::start(SOURCE);
    let ip = server.on("first boot", None);
    let facts = crate::layer_plan::mail_facts_of(&vm_paths::metadata_image(data, ID));
    let mail = Mail::new(&ip, &facts.unwrap().unwrap().admin_secret);
    let user = mail.make_mailbox("jo");
    let letters = (fill / 8).max(1);
    for n in 0..letters {
        mail.append(&user, n as u64, 8 << 20).unwrap();
    }
    let imap = imap_port(&mut server);
    Pass {
        world,
        data,
        server,
        user,
        imap,
        letters,
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn how_long_a_copy_takes() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let newer = input("JKB_NEWER_BASELAYERS");
    let world = World::new(&data);
    let mut pass = filled(&world);
    world.take_layers(&newer);
    let begun = Instant::now();
    pass.begin();
    for step in ["copying", "trying"] {
        pass.until_step(step);
        println!("{step}: {:.1?} after the start", begun.elapsed());
    }
    pass.ends("upgraded", "kept");
    println!("away for {:.1?} in all", begun.elapsed());
    let disk = std::fs::metadata(data.join("mail/data-disks/shop.mail.img")).unwrap();
    let on_disk = std::os::unix::fs::MetadataExt::blocks(&disk) >> 11;
    println!(
        "the disk: {} MiB, {on_disk} of them written",
        disk.len() >> 20
    );
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn an_upgrade_goes_forward_or_back() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let newer = input("JKB_NEWER_BASELAYERS");
    let world = World::new(&data);
    let mut pass = filled(&world);
    let first = pass.layers();

    // Nothing newer: its VM isn't even restarted.
    let vm = vmm();
    pass.server.does("upgrade");
    let why = pass.ends("refused", "went_back");
    assert!(why.as_str().unwrap().contains("newest"), "{why}");
    assert_eq!(vmm(), vm, "the same VM");

    world.take_layers(&newer);
    // Killed in every step that changes something: back on the old version.
    for (step, after) in [
        ("copying", 0),
        ("trying", 0),
        ("trying", 1000),
        ("trying", 3000),
    ] {
        pass.begin();
        pass.until_step(step);
        std::thread::sleep(Duration::from_millis(after));
        pass.killed();
        pass.ends(&format!("killed {after} ms into {step}"), "went_back");
        assert_eq!(pass.layers(), first);
    }

    // The new version hangs. Then the server is killed on its way back, too.
    for killed in [false, true] {
        let old = vmm();
        pass.begin();
        pass.until_step("trying");
        if killed {
            pass.server.does("die at back");
        }
        // Up, with its mail program still to start.
        wait_for("the new version's VM", || {
            let there = SocketAddr::from(([172, 16, 0, 2], crate::agent_client::AGENT_PORT));
            let soon = Duration::from_millis(500);
            vmm().is_some() && vmm() != old && TcpStream::connect_timeout(&there, soon).is_ok()
        });
        let stop = Command::new("kill")
            .args(["-STOP", &vmm().unwrap().to_string()])
            .status();
        assert!(stop.unwrap().success());
        if killed {
            pass.server.ended();
            pass.next_server();
        }
        pass.ends("a version that never answers", "went_back");
        assert_eq!(pass.layers(), first);
    }

    // A good one.
    pass.begin();
    pass.ends("upgraded", "kept");
    let second = pass.layers();
    assert_ne!(second, first);

    // Killed before anything was changed, the next server does it all. To the first layers, which are
    // the newer ones now; the copy of before is given up.
    world.take_layers(&input("JKB_BASELAYERS"));
    pass.server.send("upgrade and die");
    pass.server.ended();
    pass.next_server();
    pass.ends("begun by one server, done by the next", "kept");
    assert_eq!(pass.layers(), first);

    // Deleted while it is copied: all of it goes, soon.
    world.take_layers(&newer);
    pass.begin();
    pass.until_step("copying");
    pass.server.does("delete");
    let gone = |s: &Value| s["plane"].is_null() && s["left"] == 0;
    pass.server.until("removed", gone);
    let left = world.files_of_the_vm();
    assert!(left.is_empty(), "{left:?}");
}
