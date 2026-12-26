//! On-box: letters on their way when the mail server is upgraded, in both directions
//! (docs/managed-mailboxes-design.md §3.6): one from outside waits at the edge and arrives once, and one
//! that waits in the VM's queue goes out once, though both versions have it. Also when the new version
//! has tried to send it and is given up afterwards. Run as `upgrade.rs` is, by the name
//! `mail_vm::onbox::letters::letters_wait_out_an_upgrade`. About 20 minutes.

use super::access;
use super::client::{Imap, User};
use super::world::World;
use super::{ID, Server, input, ports, shop, vmm, wait_for};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The mail program's first wait after a letter that couldn't go (images/stalwart/settings.json).
const TRIES_AGAIN: Duration = Duration::from_secs(120);
/// Longer than the wait after the second try.
const LONG: Duration = Duration::from_secs(420);

struct Pass<'a> {
    server: Server,
    data: &'a Path,
    host: String,
    ports: Vec<u16>,
    jo: User,
}

impl Pass<'_> {
    /// The letters jo has. Which folder one goes to is for the mail server's own filter.
    fn count(&self) -> usize {
        let stream = ports::tls(self.data, &self.host, ports::dial(self.ports[0]));
        let mut imap = Imap::signs_in(stream, &self.jo).unwrap();
        let folders = ["INBOX", "\"Junk Mail\""].map(|f| imap.count_in(f));
        println!("inbox and junk: {folders:?}");
        folders.iter().sum()
    }

    fn edge(&mut self) -> Value {
        self.server.ask("edge state")
    }

    /// How often a letter called `subject` has reached the provider.
    fn sent(&mut self, subject: &str) -> usize {
        let line = format!("Subject: {subject}\r\n");
        let edge = self.edge();
        let all = edge["sent"].as_array().unwrap().iter();
        all.filter(|l| l.as_str().unwrap().contains(&line)).count()
    }

    fn until(&mut self, what: &str, most: Duration, ok: impl Fn(&mut Self) -> bool) {
        let begun = Instant::now();
        while !ok(self) {
            let edge = self.edge();
            assert!(begun.elapsed() < most, "{what}: {edge}");
            std::thread::sleep(Duration::from_millis(100));
        }
        println!("{what}: after {:.1?}", begun.elapsed());
    }

    fn step(&mut self) -> Value {
        self.server.ask("step")["upgrade"]["step"].clone()
    }

    /// An upgrade with `out` in the VM's queue, due while the new version is tried. `fails`: that
    /// one hangs after it tried to send the letter.
    fn upgrade(&mut self, out: &str, ins: [&str; 2], fails: bool) {
        let had = self.count();
        // The port is shut, so the letter stays in the queue.
        self.server.does("edge out off");
        ports::sends(self.data, &self.host, self.ports[1], &self.jo, out);
        // Due when the old version is stopped, after some 4 s, and the new one isn't proven yet.
        std::thread::sleep(TRIES_AGAIN - Duration::from_secs(6));
        self.server.does("edge out on");
        let old = vmm();
        self.server.does("upgrade");

        // Both are taken from their senders, and nobody has them yet.
        for letter in ins {
            assert_eq!(self.server.ask(&format!("edge {letter}")), 250);
        }
        self.until("tried", LONG, |p| p.step() == "trying");
        wait_for("the new version's VM", || vmm().is_some() && vmm() != old);
        if fails {
            // The old version, which was refused too if it tried, is gone.
            let refused = self.edge()["gate"].as_array().unwrap().len();
            self.until("the new version tries to send", LONG, |p| {
                assert_eq!(p.step(), "trying", "over before it tried");
                let edge = p.edge();
                let gate = edge["gate"].as_array().unwrap();
                gate.len() > refused && gate[refused..].iter().all(|a| a == "refused")
            });
            let stop = Command::new("kill")
                .args(["-STOP", &vmm().unwrap().to_string()])
                .status();
            assert!(stop.unwrap().success());
        }
        let edge = self.edge();
        println!("while it is tried: {edge}");
        assert_eq!(edge["waiting"], 2);
        assert_eq!(self.sent(out), 0);

        let step = if fails { "went_back" } else { "kept" };
        self.until("over", Duration::from_secs(900), |p| {
            let state = p.server.ask("state");
            let on = state["plane"] == "on" && state["ready"] == true;
            on && state["vm"] == "Some(Running)" && state["upgrade"]["step"] == step
        });
        self.until("both arrived", LONG, |p| p.edge()["waiting"] == 0);
        self.until("it is sent", LONG, |p| p.sent(out) > 0);
        // Longer than any copy of either would wait.
        std::thread::sleep(LONG);
        assert_eq!(self.sent(out), 1, "sent twice");
        assert_eq!(self.count(), had + 2, "each arrives once");
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn letters_wait_out_an_upgrade() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let newer = input("JKB_NEWER_BASELAYERS");
    let world = World::new(&data);
    shop(&data);
    super::upgrade::room_for_copies(&data, 8 << 30);
    let mut server = Server::start("https://onbox.example/source-1");
    server.on("first boot", None);
    server.does("accounts on");
    let id = access::mailbox(&mut server);
    let (_, jo) = access::password(&mut server, &id);
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    let ports = serde_json::from_value(server.ask("ports")).unwrap();
    server.does("edge on");
    let mut pass = Pass {
        server,
        data: &data,
        host: facts.hostname,
        ports,
        jo,
    };

    // Without an upgrade both ways work, so what follows says something.
    assert_eq!(pass.server.ask("edge hello"), 250);
    pass.until("the edge has no letter", LONG, |p| p.edge()["waiting"] == 0);
    // The mail server puts it there from a queue of its own, soon after it took it.
    pass.until("it is in the mailbox", Duration::from_secs(60), |p| {
        std::thread::sleep(Duration::from_secs(1)); // the port takes 60 sign-ins a minute
        p.count() == 1
    });
    ports::sends(&data, &pass.host, pass.ports[1], &pass.jo, "out-0");
    pass.until("a letter goes out", LONG, |p| p.sent("out-0") == 1);

    world.take_layers(&newer);
    pass.upgrade("out-1", ["in-1", "in-2"], true);
    pass.upgrade("out-2", ["in-3", "in-4"], false);
}
