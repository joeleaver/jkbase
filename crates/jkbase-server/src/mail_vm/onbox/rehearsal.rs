//! On-box: a mail disk is copied at night while its VM runs, checked by the keeper in a VM of its own, lost,
//! and put back with the runbook's commands (docs/restore-control.md, "Mail disks"); then the steps after a
//! restore run, the server killed once among them, until a client signs in again (docs/managed-mailboxes-design.md §7).
//!
//! `tools/mail-rehearsal.sh` builds what it needs and runs it. Beside what `onbox.rs` names, in:
//! - `JKB_BIN`: the directory with `jkbase-server`, `jkbase-keeper` and `jkbase`, built to believe `SSL_CERT_FILE`
//! - `JKB_CHECK_SOCKET`: where the keeper asks for its check VM
//! - `JKB_KEEPER_UID`: whom the keeper runs as, who may ask there
//!
//! **What it could decide:** whether backups of mailboxes may be called done.
//!
//! Not covered: a provider's own bucket, the keeper as a unit of its own on another machine, a mailbox of
//! real size, a mail program that had the mail before the loss.

use super::access::{self, JO};
use super::client::{self, Imap, Mail, User};
use super::world::World;
use super::{ID, Server, input, ports, shop, vmm, wait_for};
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
pub(super) mod server;

use bucket::Bucket;

const ADMIN: &str = "made-for-the-run";
const TOKEN: &str = "JKBASE_TOKEN";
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

/// Run a shipped program; what it printed.
fn shipped(program: &str, args: &[&str]) -> String {
    let out = Command::new(input("JKB_BIN").join(program))
        .args(args)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let errors = String::from_utf8_lossy(&out.stderr);
    println!("$ {program} {}\n{said}{errors}", args.join(" "));
    assert!(out.status.success(), "{program} {args:?}: {}", out.status);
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
    // The first run of all ends with 1: it had no notes, and so deletes nothing.
    let said = of(&out.stderr) + &of(&out.stdout);
    assert_eq!(said.matches(" good=true").count(), 2, "{}", out.status);
}

/// The shop's owner, who may ask the API.
fn owners_token(data: &Path) -> String {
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
        let said = shipped("jkbase-keeper", &["new-key", "--kind", kind, "--out", out]);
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
        let image = jkbase_common::vm_paths::metadata_image(self.data, ID);
        let read = || crate::layer_plan::mail_facts_of(&image).ok().flatten();
        wait_for("the facts of the VM", || read().is_some());
        read().unwrap()
    }

    fn signs_in(&self, user: &User) -> Result<Imap<ports::Tls>, String> {
        // The port takes 60 sign-ins a minute.
        std::thread::sleep(Duration::from_secs(1));
        Imap::signs_in(
            ports::tls(self.data, &self.host, ports::dial(self.ports[0])),
            user,
        )
    }

    /// One more mailbox may want a larger disk, and so a restart: until that is over.
    fn settled(&mut self, what: &str) {
        let (begun, mut since) = (Instant::now(), Instant::now());
        let mut was = None;
        while since.elapsed() < Duration::from_secs(15) {
            assert!(begun.elapsed() < LONG, "{what}: its VM doesn't settle");
            let plane = self.server.ask("step")["plane"].clone();
            let now = (plane == "on").then(vmm).flatten();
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
        self.api("/projects/shop/backup")["mail"].clone()
    }

    fn operators(&self, command: &str) -> String {
        let api = format!("http://127.0.0.1:{}", self.api);
        let args = [
            &["mail", "admin"],
            &command.split(' ').collect::<Vec<_>>()[..],
        ]
        .concat();
        let end = ["--admin-token", ADMIN, "--api", &api];
        shipped("jkbase", &[&args[..], &end[..]].concat())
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
        return super::world::clean(&data);
    }
    let world = World::new(&data);
    // The shipped commands know the store by this name.
    std::os::unix::fs::symlink("jkbase.redb", data.join("control.redb")).unwrap();
    let ca = data.join("ca.pem");
    let copies = Bucket::open(&ca);
    // SAFETY: nothing else in this process reads or sets the environment now.
    unsafe { std::env::set_var("SSL_CERT_FILE", &ca) };
    shop(&data);
    let owner = owners_token(&data);
    // SAFETY: as above. The shipped CLI takes it from here too.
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
    for letter in ["in-1", "in-2", "in-3"] {
        assert_eq!(pass.server.ask(&format!("edge {letter}")), 250);
    }
    let all = |p: &Pass| {
        let found = [p.subjects(&jo, "INBOX"), p.subjects(&jo, "\"Junk Mail\"")];
        found.concat()
    };
    pass.until("letters arrive", LONG, |p| all(p).len() == 3);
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
    println!("STEP 1 passed: mail is in, one letter waits for the outside");

    // 2. The nightly copy, of the running VM, and its check.
    let keeper = configs(&data, &copies.endpoint);
    let runs = vmm();
    let mut pass = pass.next();
    pass.server.does("edge out off");
    assert_eq!(pass.sent("out-1"), 0, "it went before the copy");
    pass.until("copy", LONG, |p| !p.backup()["last_copy"].is_null());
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
    pass.until("the check is known", LONG, |p| {
        !p.backup()["last_checked"].is_null()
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
        p.signs_in(&old_phone).is_err() && p.signs_in(&jo).is_ok()
    });
    pass.server.does(&format!("mailbox {LATER}"));
    pass.until("a new mailbox", LONG, |p| {
        p.server.ask(&format!("row {LATER}"))["there"] == true
    });
    pass.settled("a new mailbox");
    println!("STEP 3 passed: changes after the copy");

    // 4. The disk is lost, and the machine was restarted.
    drop(pass);
    let lost = vmm().unwrap().to_string();
    let kill = Command::new("kill").args(["-KILL", &lost]).status();
    assert!(kill.unwrap().success());
    wait_for("the VM's end", || vmm().is_none());
    // A restart takes the loop devices too; `restore-disk` refuses a disk that still has one.
    let on = Command::new("losetup")
        .arg("-j")
        .arg(&disk)
        .output()
        .unwrap();
    for line in String::from_utf8(on.stdout).unwrap().lines() {
        let dev = line.split(':').next().unwrap();
        let gone = Command::new("losetup").args(["-d", dev]).status();
        assert!(gone.unwrap().success(), "{line}");
    }
    std::fs::remove_file(&disk).unwrap();
    {
        // Deleted so long ago that it is due to be purged, if anything purged now.
        let store = Store::open(&data.join("jkbase.redb")).unwrap();
        let then = jkbase_control::auth::timestamp() - 40 * 86_400;
        let gone = store.delete_mailbox("shop", access::by(), GONE, then);
        gone.unwrap().unwrap();
    }
    let (config, dir) = (data.join(CONFIG), data.to_str().unwrap());
    let restore = |more: &[&str]| {
        let config = config.to_str().unwrap();
        let first = ["restore-disk", "--data-dir", dir, "--domain"];
        let then = ["onbox.example", "--backup-config", config, "--mail"];
        shipped("jkbase-server", &[&first[..], &then[..], more].concat())
    };
    assert!(restore(&[]).contains("shop"));
    restore(&["--project", "shop"]);
    let restoring = Instant::now();
    restore(&["--project", "shop", "--newest"]);
    println!("TIME restore-disk: {:.1?}", restoring.elapsed());
    assert!(disk.exists());
    println!("STEP 4 passed: the copy is in place");

    // 5. The hold, with a server that dies in it.
    let mut pass = Pass::start(&data);
    pass.server.does("backup a day later");
    let copied = pass.backup()["last_copy"].clone();
    let closed = |p: &mut Pass, when: &str| {
        let state = p.server.ask("step")["plane"].clone();
        assert_eq!(state, "starting", "{when}: over before it was looked at");
        assert!(p.signs_in(&jo).is_err(), "{when}: IMAP is open");
        let smtp = ports::tls(p.data, &p.host, ports::dial(p.ports[1]));
        assert!(
            ports::may_submit(smtp, &jo).is_err(),
            "{when}: submission is open"
        );
        let edge = p.edge();
        assert_eq!(
            (&edge["sent"], &edge["gate"]),
            (&json!([]), &json!([])),
            "{when}"
        );
        assert_eq!(p.backup()["state"], "on-hold", "{when}");
        assert_eq!(p.backup()["last_copy"], copied, "{when}: a copy was made");
        // The server dies of it if the row is gone.
        p.server.ask(&format!("row {GONE}"));
    };
    assert_eq!(pass.server.ask("edge held"), 250);
    closed(&mut pass, "before the steps");
    assert_eq!(pass.edge()["waiting"], 1, "it went in");
    wait_for("the held start", || vmm().is_some());
    let first = vmm();
    std::thread::sleep(Duration::from_secs(1));
    // No more is asked here: the steps are short.
    let edge = pass.edge();
    assert_eq!((&edge["sent"], &edge["gate"]), (&json!([]), &json!([])));
    assert_eq!(pass.server.ask("step")["plane"], "starting", "too late");
    let mut pass = pass.next();
    println!("the server was killed in the steps");
    closed(&mut pass, "after the kill");
    println!("the VM was {first:?}, is {:?}", vmm());
    let restored = |p: &Pass| p.api("/projects/shop/mail/restore")["restore"].clone();
    let begun = Instant::now();
    loop {
        let edge = pass.edge();
        assert_eq!((&edge["sent"], &edge["gate"]), (&json!([]), &json!([])));
        let now = restored(&pass);
        if !now["through_unix"].is_null() {
            break;
        }
        assert_eq!(pass.backup()["last_copy"], copied, "a copy in the hold");
        assert!(begun.elapsed() < 3 * LONG, "the steps don't end: {now}");
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("TIME steps after the kill: {:.1?}", begun.elapsed());
    println!("STEP 5 passed: nothing in or out during the hold");

    // 6. All that was in the copy, and nothing else.
    pass.until("sign-in", LONG, |p| p.signs_in(&jo).is_ok());
    println!("TIME restore to sign-in: {:.1?}", restoring.elapsed());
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
    assert!(pass.signs_in(&old_phone).is_err(), "revoked, and in again");
    let told = restored(&pass);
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
    assert_eq!(pass.sent("out-1"), 0, "sent again");
    pass.server.does("backup a day later");
    let last = pass.backup()["last_copy"].clone();
    let mut pass = pass.next();
    pass.until("the next copy", LONG, |p| {
        let now = p.backup();
        now["state"] == "copied" && now["last_copy"] != last
    });
    std::thread::sleep(LONG);
    assert_eq!(pass.sent("out-1"), 0, "sent again");
    println!("STEP 6 passed: the mail is back");
    pass.server.does("accounts off");
    pass.server.does("delete");
    pass.server
        .until("removed", |s| s["plane"].is_null() && s["left"] == 0);
    drop(pass);
    drop(world);
}
