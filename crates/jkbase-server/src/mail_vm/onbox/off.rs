//! On-box: mailboxes switched off by their owner, switched on again, and their mail deleted
//! (docs/managed-mailboxes-design.md §8.7), beside the project's website in a VM of its own, which is
//! deployed anew meanwhile and has to answer all the time. The server is killed in the middle of a
//! step, too. A letter the mail server has said it took must still be there after the stop, which
//! kills the VM. Run as `access.rs` is, by the name `mail_vm::onbox::off::off_and_on_and_deleted`.
//! About 5 minutes.
//!
//! The site is asked at its VM's address: the proxy, and a site the edge serves from files, aren't here.

use super::client::{Mail, dial};
use super::world::{World, run};
use super::{ID, Keeper, LEAF, Server, input, shop, vmm};
use jkbase_common::mailbox::IMAP_PORT;
use jkbase_common::storage::data_disk_image;
use jkbase_common::vm_role::VmRole;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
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

/// The website, asked several times a second from its first deploy to the end.
struct Site {
    /// Its address and what its page has to say; `None` while it is deployed.
    now: Arc<Mutex<Option<(String, String)>>>,
    /// How often it has answered, and each time it didn't, or said something else.
    seen: Arc<Mutex<(u64, Vec<String>)>>,
    deploys: u32,
}

impl Site {
    fn new() -> Self {
        let now = Arc::<Mutex<Option<(String, String)>>>::default();
        let seen = Arc::<Mutex<(u64, Vec<String>)>>::default();
        let (watched, said) = (Arc::downgrade(&now), seen.clone());
        std::thread::spawn(move || {
            while let Some(now) = watched.upgrade() {
                // Held over the question, so that a deploy begins only after the answer.
                let site = now.lock().unwrap();
                if let Some((ip, text)) = &*site {
                    let got = page(ip);
                    let mut said = said.lock().unwrap();
                    match got {
                        Ok(got) if got == *text => said.0 += 1,
                        other => said.1.push(format!("{:?}: {other:?}", Instant::now())),
                    }
                }
                drop(site);
                drop(now);
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Self {
            now,
            seen,
            deploys: 0,
        }
    }

    /// Deployed anew, which must leave the mail VM alone, whether it runs or not.
    fn deploy(&mut self, server: &mut Server, when: &str) {
        let (mail, plane) = (vmm(), server.ask("step")["plane"].clone());
        *self.now.lock().unwrap() = None;
        self.deploys += 1;
        let text = format!("site-{}", self.deploys);
        server.does(&format!("site {text}"));
        let ip = server.ask("site's address");
        *self.now.lock().unwrap() = Some((ip.as_str().unwrap().into(), text));
        assert_eq!(vmm(), mail, "the mail VM, by a deploy {when}");
        assert_eq!(server.ask("step")["plane"], plane, "by a deploy {when}");
        self.answers(when);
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

/// The app's data disk, with a file of the app's on it.
struct AppDisk {
    image: PathBuf,
    inode: u64,
}

const OF_THE_APP: &str = "the app's own";

impl AppDisk {
    fn new(data: &Path) -> Self {
        let image = data_disk_image(data, "shop", VmRole::App);
        let from = data.join("of-the-app");
        std::fs::create_dir_all(from.join("volumes")).unwrap();
        std::fs::write(from.join("volumes/file"), OF_THE_APP).unwrap();
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        let (from, to) = (from.display(), image.display());
        run(&format!("truncate -s 1G {to}"));
        run(&format!("mkfs.ext4 -q -F -d {from} {to}"));
        let inode = image.metadata().unwrap().ino();
        Self { image, inode }
    }

    /// The same file, still the app VM's, with what was on it.
    fn is_untouched(&self, world: &World) {
        assert_eq!(self.image.metadata().unwrap().ino(), self.inode);
        assert_eq!(world.loops(&self.image), 1, "the app VM has it");
        let read = std::process::Command::new("debugfs")
            .args(["-R", "cat /volumes/file"])
            .arg(&self.image)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&read.stdout), OF_THE_APP);
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn off_and_on_and_deleted() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let world = World::new(&data);
    let plane = shop(&data);
    let disk = data_disk_image(&data, "shop", VmRole::Mail);
    let app = AppDisk::new(&data);

    let source = "https://onbox.example/source-1";
    let mut server = Server::start(source);
    let mut site = Site::new();
    site.deploy(&mut server, "while the mail VM starts for the first time");
    let ip = server.on("first boot", None);
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let secret = || {
        let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
        facts.admin_secret
    };
    let mut mail = listens(&ip, &secret());
    let jo = mail.make_mailbox("jo");

    // The second time the server is killed as soon as the store has the word.
    for (n, killed) in [(1, false), (2, true)] {
        // Right before the stop: nothing has had time to write it out but the mail server itself.
        mail.append(&jo, n, 1 << 10).unwrap();
        site.deploy(&mut server, "while mailboxes are on");
        assert_eq!(mail.count(&jo), n as usize, "gone by a deploy");
        server.does("off");
        if killed {
            drop(server);
            server = Server::start(source);
        }
        is_off(&mut server);
        site.answers("mailboxes switched off");
        assert_eq!(world.loops(&disk), 0, "the disk is let go");
        assert!(disk.exists());
        site.deploy(&mut server, "while mailboxes are off");
        is_off(&mut server);
        app.is_untouched(&world);
        server.does("on again");
        mail = listens(&server.on("on again", None), &secret());
        assert_eq!(mail.count(&jo), n as usize, "a letter is gone");
    }

    // A mail VM that can't start: its disk is not where it was.
    server.does("off");
    is_off(&mut server);
    let aside = data.join("aside.img");
    std::fs::rename(&disk, &aside).unwrap();
    server.does("on again");
    server.until("failed", |s| s["plane"] == "failed");
    site.answers("the mail VM can't start");
    site.deploy(&mut server, "while the mail VM can't start");
    server.does("off");
    is_off(&mut server);
    std::fs::rename(&aside, &disk).unwrap();
    server.does("on again");
    let mail = listens(&server.on("on after a failure", None), &secret());
    assert_eq!(mail.count(&jo), 2, "a letter is gone");

    server.does("off");
    is_off(&mut server);
    server.does("delete mail");
    drop(server);
    let mut server = Server::start(source);
    server.until("deleted", |s| s["plane"].is_null() && s["left"] == 0);
    assert!(!Path::new(LEAF).exists(), "its cgroup");
    assert_eq!(world.loops(&disk), 0);
    let left = world.files_of_the_vm();
    assert!(left.is_empty(), "{left:?}");
    site.answers("the mail is deleted");
    app.is_untouched(&world);

    // Afresh, and nothing of before.
    server.does("on again");
    let ip = server.on("enabled afresh", None);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    assert!(!facts.hostname.starts_with(&plane.mbx_id));
    let mail = listens(&ip, &secret());
    assert!(mail.signs_in(&jo).is_err(), "an old password opens it");
    let jo = mail.make_mailbox("jo");
    assert_eq!(mail.count(&jo), 0);
    site.answers("mailboxes enabled afresh");
    app.is_untouched(&world);
}

/// The mail server at `ip`, once it lets clients in: its VM is up before it listens.
fn listens(ip: &str, secret: &str) -> Mail {
    let greets = || -> std::io::Result<bool> {
        let mut greeting = [0; 4];
        dial(ip, IMAP_PORT, [198, 51, 100, 7])?.read_exact(&mut greeting)?;
        Ok(&greeting == b"* OK")
    };
    let begun = Instant::now();
    loop {
        match greets() {
            Ok(true) => return Mail::new(ip, secret),
            other => assert!(begun.elapsed() < Duration::from_secs(90), "IMAP: {other:?}"),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Its memory is given back, which happens only once the VM is proven dead.
fn is_off(server: &mut Server) {
    server.until("off", |s| s["plane"] == "off" && s["reserved"] == 0);
    assert_eq!(vmm(), None);
}
