//! On-box: wrong passwords at the host's own ports, told of by a real mail VM (docs/mail-vm.md). An address
//! that tries too many is refused, for that project alone, and everybody else still gets in. A few
//! minutes; run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::guesses::who_guesses_is_refused`.

use super::client::{Imap, Mail, User};
use super::world::World;
use super::{Server, enabled, input, ports, shop};
use std::path::Path;
use std::time::{Duration, Instant};

/// What an address may get wrong, and what it may get in before the host hears of it.
const MAY: std::ops::RangeInclusive<usize> = 20..=40;

struct Project {
    host: String,
    user: User,
}

/// Its mail VM is up; a mailbox is made there.
fn project(server: &mut Server, data: &Path, name: &str) -> Project {
    let begun = Instant::now();
    let image = jkbase_common::vm_paths::metadata_image(data, &format!("{name}.mail"));
    let ip = loop {
        if let Some(ip) = server.ask(&format!("address {name}")).as_str() {
            break ip.to_string();
        }
        assert!(begun.elapsed() < Duration::from_secs(180), "{name}");
        std::thread::sleep(Duration::from_millis(500));
    };
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    Project {
        user: Mail::new(&ip, &facts.admin_secret).make_mailbox("jo"),
        host: facts.hostname,
    }
}

struct Ports<'a> {
    data: &'a Path,
    numbers: Vec<u16>,
}

impl Ports<'_> {
    fn imap(&self, from: u8, to: &Project, user: &User) -> Result<(), String> {
        let stream = ports::dial_from(from, self.numbers[0]);
        Imap::signs_in(ports::tls(self.data, &to.host, stream), user).map(drop)
    }

    fn submission(&self, from: u8, to: &Project, user: &User) -> Result<(), String> {
        let stream = ports::dial_from(from, self.numbers[1]);
        ports::may_submit(ports::tls(self.data, &to.host, stream), user)
    }

    fn gets_in(&self, from: u8, to: &Project) {
        assert_eq!(self.imap(from, to, &to.user), Ok(()), "{from}");
        assert_eq!(self.submission(from, to, &to.user), Ok(()), "{from}");
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the header of onbox.rs"]
fn who_guesses_is_refused() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    enabled(&data, "blog", 2);
    let mut server = Server::start("https://onbox.example/source-1");
    server.on("first boot", None);
    let shop = project(&mut server, &data, "shop");
    let blog = project(&mut server, &data, "blog");
    let ports = Ports {
        data: &data,
        numbers: serde_json::from_value(server.ask("ports")).unwrap(),
    };
    for from in [2, 3, 4] {
        ports.gets_in(from, &shop);
        ports.gets_in(from, &blog);
    }
    // The host has asked each VM once, which is when it begins to count.
    std::thread::sleep(Duration::from_secs(5));

    let wrong = User {
        address: shop.user.address.clone(),
        password: "not-this-one".into(),
    };
    type Tries<'a> = &'a dyn Fn(u8) -> Result<(), String>;
    let imap: Tries = &|from| ports.imap(from, &shop, &wrong);
    let submission: Tries = &|from| ports.submission(from, &shop, &wrong);
    for (from, tries, refusal, name) in [
        (2, imap, "a NO", "IMAP"),
        (3, submission, "535", "submission"),
    ] {
        let begun = Instant::now();
        let mut wrongs = 0;
        let told = loop {
            let told = tries(from).expect_err("a wrong password");
            let answered = told.starts_with(refusal);
            // The mail server takes its time to refuse one: shut out meanwhile, the session is cut.
            let cut = told.starts_with("the connection ended");
            wrongs += usize::from(answered || cut);
            if !answered {
                break told;
            }
            assert!(wrongs <= *MAY.end(), "{name}: still asked");
        };
        println!(
            "{name}: shut out after {wrongs} wrong passwords in {:.1?}: {}",
            begun.elapsed(),
            told.trim()
        );
        assert!(MAY.contains(&wrongs), "{name}: {wrongs}");
        // Its right password doesn't help it, at either port.
        for told in [
            ports.imap(from, &shop, &shop.user),
            ports.submission(from, &shop, &shop.user),
        ] {
            println!("{name}: with the right one: {told:?}");
            assert!(told.is_err());
        }
        ports.gets_in(from, &blog);
        ports.gets_in(4, &shop);
    }

    server.does("delete");
    let gone = |s: &serde_json::Value| s["plane"].is_null() && s["left"] == 0;
    server.until("removed", gone);
}
