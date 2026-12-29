//! On-box: mailboxes switched off by their owner and on again (docs/managed-mailboxes-design.md
//! §8.7), beside the project's website in a VM of its own, which has to answer all the time. A letter
//! the mail server has said it took must still be there after the stop, which kills the VM. Run as
//! `access.rs` is, by the name `mail_vm::onbox::off::off_and_on`. About 2 minutes.
//!
//! The site is asked at its VM's address: the proxy, and a site the edge serves from files, aren't here.

use super::client::{Mail, dial};
use super::world::World;
use super::{ID, Keeper, Server, input, shop, vmm};
use jkbase_common::mailbox::IMAP_PORT;
use jkbase_common::storage::data_disk_image;
use jkbase_common::vm_role::VmRole;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The server's part: the website whose page says `text`, deployed as a customer's is.
pub(super) async fn deploys_site(keeper: &Keeper, data: &Path, text: &str) -> Value {
    let hosting = data.join("hosting/shop");
    let tree = hosting.join(text);
    std::fs::create_dir_all(tree.join("_site_www")).unwrap();
    std::fs::write(tree.join("_site_www/index.html"), text).unwrap();
    let sites = json!([{"name": "www", "public": ".", "spa": false, "prefix": "/"}]);
    std::fs::write(tree.join("_sites.json"), sites.to_string()).unwrap();
    let next = hosting.join("next");
    std::os::unix::fs::symlink(&tree, &next).unwrap();
    std::fs::rename(&next, hosting.join("live")).unwrap();
    let commit = jkbase_control::api::DeployCommit::unobserved();
    let done = crate::vm_ops::deploy(keeper.planes(), "shop".into(), commit).await;
    json!(done.err().map(|e| format!("{e:#}")))
}

/// What the website at `ip` answers.
fn page(ip: &str) -> Result<String, String> {
    let ask = || -> std::io::Result<String> {
        let to = format!("{ip}:80").parse().unwrap();
        let mut c = TcpStream::connect_timeout(&to, Duration::from_secs(5))?;
        c.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(c, "GET / HTTP/1.0\r\nHost: shop.example\r\n\r\n")?;
        let mut all = String::new();
        c.read_to_string(&mut all)?;
        Ok(all)
    };
    let all = ask().map_err(|e| e.to_string())?;
    match all.split_once("\r\n\r\n") {
        Some((head, body)) if head.contains(" 200 ") => Ok(body.trim().into()),
        _ => Err(all),
    }
}

/// The website, asked several times a second from its deploy to the end.
struct Site {
    /// How often it has answered, and each time it didn't, or said something else.
    seen: Arc<Mutex<(u64, Vec<String>)>>,
}

impl Site {
    fn deployed(server: &mut Server) -> Self {
        server.does(&format!("site {TEXT}"));
        let ip = server.ask("site's address").as_str().unwrap().to_string();
        let seen = Arc::<Mutex<(u64, Vec<String>)>>::default();
        let said = Arc::downgrade(&seen);
        std::thread::spawn(move || {
            while let Some(said) = said.upgrade() {
                match page(&ip) {
                    Ok(got) if got == TEXT => said.lock().unwrap().0 += 1,
                    other => said.lock().unwrap().1.push(format!("{other:?}")),
                }
                drop(said);
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Self { seen }
    }

    /// It has answered every time so far, and does so now.
    fn answers(&self, when: &str) {
        let before = self.seen.lock().unwrap().0;
        let begun = Instant::now();
        loop {
            let seen = self.seen.lock().unwrap();
            assert!(seen.1.is_empty(), "the website, {when}: {:?}", seen.1);
            if seen.0 >= before + 3 {
                return println!("the website, {when}: {} answers, none missed", seen.0);
            }
            drop(seen);
            assert!(begun.elapsed() < Duration::from_secs(30), "{when}: silent");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

const TEXT: &str = "the-site";

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn off_and_on() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let world = World::new(&data);
    shop(&data);
    let disk = data_disk_image(&data, "shop", VmRole::Mail);
    let mut server = Server::start("https://onbox.example/source-1");
    let ip = server.on("first boot", None);
    let site = Site::deployed(&mut server);
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let secret = || {
        let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
        facts.admin_secret
    };
    let mail = listens(&ip, &secret());
    let jo = mail.make_mailbox("jo");
    // Right before the stop: nothing has had time to write it out but the mail server itself.
    mail.append(&jo, 1, 1 << 10).unwrap();

    server.does("off");
    // Its memory is given back only once the VM is proven dead.
    server.until("off", |s| s["plane"] == "off" && s["reserved"] == 0);
    assert_eq!(vmm(), None);
    assert!(greets(&ip).is_err(), "it still takes mail programs");
    assert!(disk.exists());
    assert_eq!(world.loops(&disk), 0, "the disk is let go");
    site.answers("mailboxes switched off");

    server.does("on again");
    let mail = listens(&server.on("on again", None), &secret());
    assert_eq!(mail.count(&jo), 1, "the letter is gone");
    site.answers("mailboxes on again");
}

fn greets(ip: &str) -> std::io::Result<bool> {
    let mut greeting = [0; 4];
    dial(ip, IMAP_PORT, [198, 51, 100, 7])?.read_exact(&mut greeting)?;
    Ok(&greeting == b"* OK")
}

/// The mail server at `ip`, once it lets clients in: its VM is up before it listens.
fn listens(ip: &str, secret: &str) -> Mail {
    let begun = Instant::now();
    loop {
        match greets(ip) {
            Ok(true) => return Mail::new(ip, secret),
            other => assert!(begun.elapsed() < Duration::from_secs(90), "IMAP: {other:?}"),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
