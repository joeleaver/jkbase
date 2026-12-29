//! On-box: a mail disk is copied at night while its VM runs, checked by the keeper in a VM of its own, lost,
//! and put back with the runbook's commands (docs/restore-control.md, "Mail disks"); then the steps after a
//! restore run, the server killed once among them, until a client signs in again (docs/managed-mailboxes-design.md §7).
//! Then the disk of a second project is ruined while its VM runs, and replaced ([`replace`]); and one is met in a
//! state in which the runbook says stop ([`stop`]).
//!
//! `tools/mail-rehearsal.sh` builds what it needs and runs it. Beside what `onbox.rs` names, in:
//! - `JKB_BIN`: the directory with `jkbase-server`, `jkbase-keeper` and `jkbase`, built to believe `SSL_CERT_FILE`
//! - `JKB_CHECK_SOCKET`: where the keeper asks for its check VM
//! - `JKB_KEEPER_UID`: whom the keeper runs as, who may ask there
//!
//! **What it could decide:** whether backups of mailboxes may be called done.
//!
//! Not covered: `main.rs`, as the server is `onbox.rs`'s own process around the product's code (`restore-disk`, the
//! keeper and the CLI are the real programs, as debug builds); a provider's own bucket, the keeper as a unit of its
//! own on another machine, a mailbox of real size, a mail program that had the mail before the loss.

use super::access::{self, JO};
use super::client::{self, Imap, Mail, User};
use super::world::{self, World};
use super::{ID, LEAF, Server, enabled, input, ports, shop, vmm, vmm_of, wait_for};
use base64::Engine;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_control::store::Store;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod bucket;
mod hold;
mod replace;
pub(super) mod server;
mod stop;

use bucket::Bucket;
use replace::BLOG;

pub(super) const ADMIN: &str = "made-for-the-run";
pub(super) const TOKEN: &str = "JKBASE_TOKEN";
const CONFIG: &str = "backup.toml";
const SOURCE: &str = "https://onbox.example/source-1";
/// Longer than the mail server waits after its second try.
const LONG: Duration = Duration::from_secs(420);
const GONE: &str = "gone@shop.example";
const LATER: &str = "later@shop.example";

struct Pass<'a> {
    server: Server,
    data: &'a Path,
    host: String,
    ports: Vec<u16>,
    api: u16,
}

/// Run one of the real programs: whether it went well, and all it printed.
pub(super) fn ran(program: &str, args: &[impl AsRef<str>]) -> (bool, String) {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let out = Command::new(input("JKB_BIN").join(program))
        .args(&args)
        .output()
        .unwrap();
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said).into_owned();
    println!("$ {program} {}\n{said}", args.join(" "));
    (out.status.success(), said)
}

/// What one printed that must go well.
fn real(program: &str, args: &[impl AsRef<str>]) -> String {
    let (ok, said) = ran(program, args);
    assert!(ok, "{program} failed");
    said
}

/// Never as root, so as the user whose files [`configs`] made its own.
fn keeper_runs(config: &Path) {
    let uid = std::env::var("JKB_KEEPER_UID").unwrap();
    let out = Command::new("setpriv")
        .args([&format!("--reuid={uid}"), &format!("--regid={uid}")])
        .arg("--clear-groups")
        .arg(input("JKB_BIN").join("jkbase-keeper"))
        .args(["run", "--config"])
        .arg(config)
        .output()
        .unwrap();
    let of = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    println!(
        "$ jkbase-keeper run\n{}{}",
        of(&out.stdout),
        of(&out.stderr)
    );
    let said = of(&out.stderr) + &of(&out.stdout);
    // The control store's and two mail disks'.
    assert_eq!(said.matches(" good=true").count(), 3, "{}", out.status);
    // The first run of all ends with 1: it had no notes, and so deletes nothing. Nothing else is wrong.
    assert_eq!(out.status.code(), Some(1));
    let wrong: Vec<_> = said.lines().filter(|l| l.contains(" ERROR ")).collect();
    let first = [
        "the keeper's notes are lost (there are none yet)",
        "nothing was deleted: every item has been checked again only now",
    ];
    assert_eq!(wrong.len(), first.len(), "{wrong:?}");
    for (said, why) in wrong.iter().zip(first) {
        assert!(said.contains(why), "{said}");
    }
}

/// The shop's owner, who may ask the API.
pub(super) fn owners_token(data: &Path) -> String {
    use jkbase_control::auth;
    let store = Store::open(&data.join("control.redb")).unwrap();
    let tenant = auth::Tenant {
        id: "t1".into(),
        email: "owner@else.example".into(),
        password_hash: None,
        created_at: 1,
    };
    store.create_tenant(&tenant).unwrap();
    let token = auth::generate_token();
    let row = auth::ApiToken {
        id: auth::generate_id(),
        tenant_id: tenant.id,
        name: "phone".into(),
        token_hash: auth::hash_token(&token).unwrap(),
        created_at: 1,
    };
    store.save_api_token(&row).unwrap();
    token
}

fn private(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// The configs of the job and of the keeper, as an operator writes them, with keys made by the keeper's own command.
fn configs(data: &Path, endpoint: &str) -> PathBuf {
    // It prints the public half as a line for the config.
    let key = |kind: &str| {
        let out = data.join(format!("{kind}.key"));
        let out = out.to_str().unwrap();
        let said = real("jkbase-keeper", &["new-key", "--kind", kind, "--out", out]);
        said.trim().to_string()
    };
    key("host");
    let (keeper, recovery, signing) = (key("keeper"), key("recovery"), key("signing"));
    let d = data.display();
    private(
        &data.join("s3.env"),
        "AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY=SK\n",
    );
    let both = format!(
        "endpoint = \"{endpoint}\"\nregion = \"r\"\nbucket = \"{}\"\ncredentials_file = \"{d}/s3.env\"\n",
        bucket::NAME
    );
    let reports = data.join("reports");
    std::fs::create_dir(&reports).unwrap();
    private(
        &data.join(CONFIG),
        &format!(
            "{both}host_key_file = \"{d}/host.key\"\n{keeper}\n\
             {recovery}\nwork_dir = \"{d}/offsite\"\n\
             {signing}\nkeeper_report_dir = \"{d}/reports\"\n"
        ),
    );
    let state = data.join("keeper");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = data.join("keeper.toml");
    let login = data.join("keeper-s3.env");
    std::fs::copy(data.join("s3.env"), &login).unwrap();
    let theirs = both.replace("/s3.env", "/keeper-s3.env");
    private(
        &config,
        &format!(
            "{theirs}identity_file = \"{d}/keeper.key\"\nsigning_key_file = \"{d}/signing.key\"\n\
             state_dir = \"{d}/keeper\"\nreport_dir = \"{d}/reports\"\ncheck_socket = \"{}\"\n",
            input("JKB_CHECK_SOCKET").display()
        ),
    );
    let uid: u32 = std::env::var("JKB_KEEPER_UID").unwrap().parse().unwrap();
    let keys = ["keeper.key", "signing.key"].map(|k| data.join(k));
    for own in [&config, &login, &state, &reports].into_iter().chain(&keys) {
        std::os::unix::fs::chown(own, Some(uid), Some(uid)).unwrap();
    }
    config
}

impl<'a> Pass<'a> {
    /// A server and all it has for mail: its first start, or the one after a crash.
    fn start(data: &'a Path) -> Self {
        let mut server = Server::start(SOURCE);
        server.does("accounts on");
        let ports = serde_json::from_value(server.ask("ports")).unwrap();
        server.does("edge on");
        let backups = data.join(CONFIG).exists();
        let api = backups.then(|| server.ask("backup api").as_u64().unwrap() as u16);
        let api = api.unwrap_or_default();
        let host = String::new();
        let mut pass = Self {
            server,
            data,
            host,
            ports,
            api,
        };
        pass.host = pass.facts().hostname;
        pass
    }

    fn facts(&self) -> jkbase_common::mailbox::MailboxFacts {
        self.facts_of("shop")
    }

    /// The name by which `user`'s mail program finds its server.
    fn host_of(&self, user: &User) -> String {
        match user.address.ends_with("@shop.example") {
            true => self.host.clone(),
            false => self.facts_of(BLOG).hostname,
        }
    }

    fn facts_of(&self, project: &str) -> jkbase_common::mailbox::MailboxFacts {
        let image = jkbase_common::vm_paths::metadata_image(self.data, &format!("{project}.mail"));
        let read = || crate::layer_plan::mail_facts_of(&image).ok().flatten();
        wait_for("the facts of the VM", || read().is_some());
        read().unwrap()
    }

    fn signs_in(&self, user: &User) -> Result<Imap<ports::Tls>, String> {
        // The port takes 60 sign-ins a minute.
        std::thread::sleep(Duration::from_secs(1));
        Imap::signs_in(
            ports::tls(self.data, &self.host_of(user), ports::dial(self.ports[0])),
            user,
        )
    }

    /// One more mailbox may want a larger disk, and so a restart: until that is over.
    fn settled(&mut self, what: &str) {
        self.settles("shop", what);
    }

    fn settles(&mut self, project: &str, what: &str) {
        let (begun, mut since) = (Instant::now(), Instant::now());
        let mut was = None;
        while since.elapsed() < Duration::from_secs(15) {
            assert!(begun.elapsed() < LONG, "{what}: its VM doesn't settle");
            let on = self.server.ask(&format!("address {project}")).is_string();
            let now = on.then(|| vmm_of(project)).flatten();
            if now.is_none() || now != was {
                (was, since) = (now, Instant::now());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The subjects in `folder`, in order of arrival.
    fn subjects(&self, user: &User, folder: &str) -> Vec<String> {
        let mut imap = self.signs_in(user).unwrap();
        imap.select_in(folder);
        let said = imap.say("FETCH 1:* BODY.PEEK[HEADER.FIELDS (SUBJECT)]");
        let said = said.unwrap_or_default();
        let subjects = said.lines().filter_map(|l| l.strip_prefix("Subject: "));
        subjects.map(|s| s.trim().to_string()).collect()
    }

    /// A new app password for the mailbox at `address`, once its VM can give it one.
    fn way_in(&mut self, address: &str) -> User {
        let begun = Instant::now();
        loop {
            let id = self.server.ask(&format!("row {address}"))["id"].clone();
            let project = match address.ends_with("@shop.example") {
                true => "shop",
                false => BLOG,
            };
            let ask = format!("password {} {project}", id.as_str().unwrap());
            let made = self.server.ask(&ask);
            if let Some(secret) = made["secret"].as_str() {
                assert_eq!(made["address"], address);
                return User {
                    address: address.into(),
                    password: secret.into(),
                };
            }
            assert!(begun.elapsed() < LONG, "{address}: {made}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The mail server's own no: a port that is shut says something else.
    fn refuses(&self, user: &User) -> bool {
        let said = self.signs_in(user).err();
        said.is_some_and(|said| said.starts_with("a NO"))
    }

    /// What the owner is told of the last restore.
    fn restored(&self) -> Value {
        self.restored_of("shop")
    }

    fn restored_of(&self, project: &str) -> Value {
        self.api(&format!("/projects/{project}/mail/restore"))["restore"].clone()
    }

    fn edge(&mut self) -> Value {
        self.server.ask("edge state")
    }

    fn sent(&mut self, subject: &str) -> usize {
        let line = format!("Subject: {subject}\r\n");
        let edge = self.edge();
        let all = edge["sent"].as_array().unwrap().iter();
        all.filter(|l| l.as_str().unwrap().contains(&line)).count()
    }

    fn until(&mut self, what: &str, most: Duration, ok: impl Fn(&mut Self) -> bool) -> Duration {
        let begun = Instant::now();
        while !ok(self) {
            assert!(begun.elapsed() < most, "{what}: {}", self.edge());
            std::thread::sleep(Duration::from_millis(500));
        }
        println!("TIME {what}: {:.1?}", begun.elapsed());
        begun.elapsed()
    }

    /// What the API answers the owner.
    fn api(&self, path: &str) -> Value {
        let url = format!("http://127.0.0.1:{}{path}", self.api);
        let auth = format!("authorization: Bearer {}", std::env::var(TOKEN).unwrap());
        let out = Command::new("curl")
            .args(["-sS", "--fail-with-body", "-H", &auth, &url])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    }

    /// How its copies stand, for the owner; the operator is told the same of the plane.
    fn backup(&self) -> Value {
        self.backup_of("shop")
    }

    fn backup_of(&self, project: &str) -> Value {
        self.api(&format!("/projects/{project}/backup"))["mail"].clone()
    }

    fn operators(&self, command: &str) -> String {
        let api = format!("http://127.0.0.1:{}", self.api);
        let args = [
            &["mail", "admin"],
            &command.split(' ').collect::<Vec<_>>()[..],
        ]
        .concat();
        let end = ["--admin-token", ADMIN, "--api", &api];
        real("jkbase", &[&args[..], &end[..]].concat())
    }

    /// A contact or an event as its owner's phone reads it.
    fn dav(&self, ip: &str, user: &User, path: &str) -> String {
        let login = format!("{}:{}", user.address, user.password);
        let login = base64::engine::general_purpose::STANDARD.encode(login);
        let mut s = client::dial(ip, HTTP_PORT, [198, 51, 100, 7]).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.0\r\nhost: onbox.example\r\nauthorization: Basic {login}\r\n\r\n"
        )
        .unwrap();
        let mut said = String::new();
        s.read_to_string(&mut said).unwrap();
        said
    }

    /// Its next one, as after a crash.
    fn next(self) -> Self {
        let data = self.data;
        drop(self);
        Self::start(data)
    }
}

fn home(kind: &str) -> String {
    format!("/dav/{kind}/{}/default/", JO.replace('@', "%40"))
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn mail_comes_back_from_its_nightly_copy() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return world::clean(&data);
    }
    let machine = World::new(&data);
    // The real commands know the store by this name.
    std::os::unix::fs::symlink("jkbase.redb", data.join("control.redb")).unwrap();
    let ca = data.join("ca.pem");
    let copies = Bucket::open(&ca);
    // SAFETY: nothing else in this process reads or sets the environment now.
    unsafe { std::env::set_var("SSL_CERT_FILE", &ca) };
    shop(&data);
    enabled(&data, BLOG, 2);
    let owner = owners_token(&data);
    // SAFETY: as above. The real CLI takes it from here too.
    unsafe { std::env::set_var(TOKEN, owner) };
    let disk = data.join("mail/data-disks/shop.mail.img");

    // 1. Mail in, by the real way.
    let mut pass = Pass::start(&data);
    let ip = pass.server.on("first boot", None);
    let id = access::mailbox(&mut pass.server);
    let (_, jo) = access::password(&mut pass.server, &id);
    let (old_tag, old_phone) = access::password(&mut pass.server, &id);
    pass.server.does(&format!("mailbox {GONE}"));
    pass.settled("a second mailbox");
    let gone = pass.way_in(GONE);
    pass.until("the second mailbox opens", LONG, |p| {
        p.signs_in(&gone).is_ok()
    });
    pass.signs_in(&gone).unwrap().append(1, 1 << 10).unwrap();
    for letter in ["in-1", "in-2", "in-3"] {
        assert_eq!(pass.server.ask(&format!("edge {letter}")), 250);
    }
    let all = |p: &Pass| {
        let found = [p.subjects(&jo, "INBOX"), p.subjects(&jo, "\"Junk Mail\"")];
        found.concat()
    };
    pass.until("letters arrive", LONG, |p| all(p).len() == 3);
    // It is revoked later, and refused then: here it is let in.
    pass.until("the other phone signs in", LONG, |p| {
        p.signs_in(&old_phone).is_ok()
    });
    let from = match pass.subjects(&jo, "INBOX").is_empty() {
        true => "\"Junk Mail\"",
        false => "INBOX",
    };
    let mut imap = pass.signs_in(&jo).unwrap();
    imap.say("CREATE Work").unwrap();
    imap.select_in(from);
    imap.say("MOVE 1 Work").unwrap();
    drop(imap);
    let work = pass.subjects(&jo, "Work");
    assert_eq!((work.len(), all(&pass).len()), (1, 2));
    let mail = Mail::new(&ip, &pass.facts().admin_secret);
    let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:one\r\n\
                 DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nSUMMARY:an event\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n";
    let contact = "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:one\r\nFN:a contact\r\nEND:VCARD\r\n";
    mail.put(&jo, &(home("cal") + "one.ics"), "text/calendar", event);
    mail.put(&jo, &(home("card") + "one.vcf"), "text/vcard", contact);
    ports::sends(&data, &pass.host, pass.ports[1], &jo, "out-0");
    pass.until("a letter goes out", LONG, |p| p.sent("out-0") == 1);
    pass.server.does("edge out off");
    ports::sends(&data, &pass.host, pass.ports[1], &jo, "out-1");
    let bo = replace::mail_in(&mut pass);
    println!("STEP 1 passed: mail is in, one letter waits for the outside");

    // 2. The nightly copy, of the running VM, and its check.
    let keeper = configs(&data, &copies.endpoint);
    let runs = vmm();
    let mut pass = pass.next();
    pass.server.does("edge out off");
    assert_eq!(pass.sent("out-1"), 0, "it went before the copy");
    for project in ["shop", BLOG] {
        pass.until(&format!("copy of {project}"), LONG, |p| {
            !p.backup_of(project)["last_copy"].is_null()
        });
    }
    assert_eq!(vmm(), runs, "copied without a restart");
    assert_eq!(pass.server.ask("state")["vm"], "Some(Running)");
    assert_eq!(pass.sent("out-1"), 0, "it is in the copy's queue");
    println!("in the store: {} bytes; {}", copies.bytes(), pass.backup());
    let begun = Instant::now();
    keeper_runs(&keeper);
    println!("TIME check: {:.1?}", begun.elapsed());
    // It looks for reports soon after a start, and then each quarter of an hour. The port to the outside
    // is open again from here on.
    let mut pass = pass.next();
    pass.until("the checks are known", LONG, |p| {
        let known = |project| !p.backup_of(project)["last_checked"].is_null();
        known("shop") && known(BLOG)
    });
    let known = pass.backup();
    println!("owner: {known}");
    assert_eq!(known["state"], "copied");
    let read = json!(["mail", "calendars", "contacts", "files"]);
    assert_eq!(known["last_checked"]["read"], read);
    assert_eq!(known["last_checked"]["copy"], known["last_copy"]);
    assert!(pass.operators("planes").contains("shop"));
    println!("STEP 2 passed: copied and found good");

    // 3. What the copy doesn't know of.
    pass.until("the letter outside goes out", LONG, |p| {
        p.sent("out-1") == 1
    });
    assert_eq!(pass.server.ask("edge late"), 250);
    pass.until("one more letter arrives", LONG, |p| all(p).len() == 3);
    pass.server.does(&format!("revoke {old_tag}"));
    pass.until("the revoked one is out", LONG, |p| {
        p.refuses(&old_phone) && p.signs_in(&jo).is_ok()
    });
    pass.server.does(&format!("mailbox {LATER}"));
    pass.until("a new mailbox", LONG, |p| {
        p.server.ask(&format!("row {LATER}"))["there"] == true
    });
    pass.settled("a new mailbox");
    let later = pass.way_in(LATER);
    pass.until("the new mailbox opens", LONG, |p| {
        p.signs_in(&later).is_ok()
    });
    pass.signs_in(&later).unwrap().append(1, 1 << 10).unwrap();
    assert_eq!(pass.signs_in(&later).unwrap().count(), 1);
    println!("STEP 3 passed: changes after the copy");

    // 4. The disk is lost, with the server and the VM.
    drop(pass);
    let lost = vmm().unwrap().to_string();
    let kill = Command::new("kill").args(["-KILL", &lost]).status();
    assert!(kill.unwrap().success());
    wait_for("the VM's end", || vmm().is_none());
    let own = world::loops_on(&disk);
    assert_eq!(own.len(), 1, "{own:?}");
    std::fs::remove_file(&disk).unwrap();
    {
        // Deleted so long ago that it is due to be purged, if anything purged now.
        let store = Store::open(&data.join("jkbase.redb")).unwrap();
        let then = jkbase_control::auth::timestamp() - 40 * 86_400;
        let gone = store.delete_mailbox("shop", access::by(), GONE, then);
        gone.unwrap().unwrap();
    }
    let (config, dir) = (data.join(CONFIG), data.to_str().unwrap());
    let args = |more: &[&str]| -> Vec<String> {
        let config = config.to_str().unwrap();
        let first = ["restore-disk", "--data-dir", dir, "--domain"];
        let then = ["onbox.example", "--backup-config", config, "--mail"];
        let all = [&first[..], &then[..], more].concat();
        all.into_iter().map(String::from).collect()
    };
    let restore = |more: &[&str]| real("jkbase-server", &args(more));
    let refused = |more: &[&str]| {
        let (ok, said) = ran("jkbase-server", &args(more));
        assert!(!ok, "not refused: {said}");
        said
    };
    assert!(restore(&[]).contains("shop"));
    restore(&["--project", "shop"]);
    // The dead VM's loop device still has the lost disk: refused, and nothing is changed.
    let marker = disk.with_extension("mbx");
    let whose = std::fs::read_to_string(&marker).unwrap();
    let no = refused(&["--project", "shop", "--newest"]);
    assert!(
        no.contains("the disk is in use") && no.contains(&own[0]),
        "{no}"
    );
    assert!(no.contains("No mail disk was placed"), "{no}");
    assert!(!disk.exists(), "placed all the same");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), whose);
    // The machine can't restart in the middle of a test: what holds the disk is let go by hand.
    world::run(&format!("losetup -d {}", own[0]));
    wait_for("its loop device's end", || {
        world::loops_on(&disk).is_empty()
    });
    println!(
        "{} freed by hand with losetup -d, the machine was not restarted; the runbook asks for a restart",
        own[0]
    );
    let restoring = Instant::now();
    restore(&["--project", "shop", "--newest"]);
    println!("TIME restore-disk: {:.1?}", restoring.elapsed());
    assert!(disk.exists());
    println!("STEP 4 passed: the copy is in place");

    // 5. The hold, with a server that dies in it.
    let (mut pass, copied) = hold::until_through(Pass::start(&data), &jo);
    println!("STEP 5 passed: nothing in or out during the hold");

    // 6. All that was in the copy, and nothing else.
    pass.until("sign-in", LONG, |p| p.signs_in(&jo).is_ok());
    println!("TIME restore to sign-in: {:.1?}", restoring.elapsed());
    // Its VM starts once more, now without the hold on its queue.
    pass.until("the queue is let go", LONG, |p| !p.facts().hold_queue);
    pass.settled("the start after the hold");
    let ip = pass.server.on("on again", None);
    pass.until("what waited arrives", LONG, |p| {
        all(p).iter().any(|s| s == "held")
    });
    let mut has = all(&pass);
    has.extend(pass.subjects(&jo, "Work"));
    has.sort();
    assert_eq!(has, ["held", "in-1", "in-2", "in-3"]);
    assert_eq!(pass.subjects(&jo, "Work"), work);
    let mut imap = pass.signs_in(&jo).unwrap();
    imap.select_in("Work");
    assert!(imap.read(1).unwrap().contains("hi"));
    drop(imap);
    let event = pass.dav(&ip, &jo, &(home("cal") + "one.ics"));
    assert!(event.contains("SUMMARY:an event"), "{event}");
    let contact = pass.dav(&ip, &jo, &(home("card") + "one.vcf"));
    assert!(contact.contains("FN:a contact"), "{contact}");
    assert!(pass.refuses(&old_phone), "revoked, and in again");
    assert!(pass.signs_in(&jo).is_ok());
    // Made after the copy, and there again: not only on the list.
    let later = pass.way_in(LATER);
    pass.until("the later one signs in", LONG, |p| {
        p.signs_in(&later).is_ok()
    });
    // Its letter came after the copy too.
    let mut imap = pass.signs_in(&later).unwrap();
    let has = ["INBOX", "\"Junk Mail\""].map(|folder| imap.count_in(folder));
    assert_eq!(has, [0, 0], "not empty");
    drop(imap);
    // Its deletion was due to be carried out all through the hold.
    pass.server.does(&format!("undelete {GONE}"));
    pass.settled("a mailbox undeleted");
    let gone = pass.way_in(GONE);
    pass.until("the undeleted one signs in", LONG, |p| {
        p.signs_in(&gone).is_ok()
    });
    assert_eq!(pass.subjects(&gone, "INBOX"), ["1"], "purged");
    let told = pass.restored();
    println!("owner: {told}");
    assert_eq!(told["cancelled"].as_array().unwrap().len(), 1);
    assert_eq!(told["cancelled"][0]["to"], json!(["ann@else.example"]));
    assert_eq!(told["remade"], json!([LATER]));
    assert!(pass.operators("restored shop").contains("Open again since"));
    assert_eq!(pass.server.ask("edge new-in"), 250);
    pass.until("new mail comes in", LONG, |p| {
        all(p).iter().any(|s| s == "new-in")
    });
    ports::sends(&data, &pass.host, pass.ports[1], &jo, "new-out");
    pass.until("new mail goes out", LONG, |p| p.sent("new-out") == 1);
    // The next server knows nothing of what this one sent.
    assert_eq!(pass.sent("out-1"), 0, "sent again");
    let mut pass = pass.next();
    // Due since before the hold.
    pass.until("the next copy", LONG, |p| {
        let now = p.backup();
        now["state"] == "copied" && now["last_copy"] != copied
    });
    std::thread::sleep(LONG);
    assert_eq!(pass.sent("out-1"), 0, "sent again");
    println!("STEP 6 passed: the mail is back");

    // 7. The other project's disk is ruined, and replaced while its VM runs.
    let mut pass = replace::under_its_vm(pass, &machine, &jo, &bo, &restore);
    println!("STEP 7 passed: a ruined disk was replaced, and nobody else noticed");
    pass.server.does("accounts off");
    pass.server.does("delete");
    pass.server
        .until("removed", |s| s["plane"].is_null() && s["left"] == 0);
    drop(pass);

    // 8. Last, as nothing goes on from there: the runbook says to leave all as it is.
    stop::a_copy_was_cut_short(&data, &bo, &refused);
    println!("STEP 8 passed: the look says stop, and the command changed nothing");
    drop(machine);
    stop::nothing_left(&data);
}
