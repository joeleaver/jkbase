//! On-box: the first mailbox of a platform (docs/mail-vm.md, "The first mailbox"), by the control API as the
//! server's own flags set it up, the real mail edge and CLI, and a real mail VM: who may do what before it,
//! a letter from another machine's address to port 25, a sign-in at the host's ports, and which builds may
//! start afterwards. About a minute; run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::first::from_no_mailbox_to_a_letter_read`, and with
//! - `JKB_BIN`: `jkbase-server`, `jkbase-mail` and `jkbase` of this commit
//! - `JKB_OLDER_BIN`: `jkbase-server` and `jkbase-mail` of a build from before mailboxes, such as 6d6c004a
//!
//! Not covered: main.rs itself, STARTTLS with a certificate on port 25, systemd's sockets, real DNS.

use super::access::{self, Accounts, JO};
use super::client::Imap;
use super::rehearsal::{ADMIN, TOKEN, owners_token, ran};
use super::world::World;
use super::{ID, Keeper, Server, input, ports, vmm, wait_for};
use crate::boot::{self, tls::Tls};
use crate::cli::Args;
use clap::Parser;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use serde_json::{Value, json};
use std::net::{TcpStream, UdpSocket};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NONE: &str = "jkbase-needs v1\nend 0\n";
const NEEDED: &str = "jkbase-needs v1\nmailboxes server,edge\nend 1\n";
const EDGE_HTTP: &str = "127.0.0.1:8025";
/// This side of the wire to [`super::world`]'s outside.
const MX: &str = "10.99.77.1:25";
/// The edge's user: nobody.
const UID: u32 = 65534;

/// The server's part: the control API and the edge's sockets as main.rs makes them. The API's port.
pub(super) async fn serve(
    keeper: &Arc<Keeper>,
    accounts: &Accounts,
    store: &Store,
    data: &Path,
) -> u16 {
    let budget = jkbase_common::mailbox::MAIL_VM_SHARE_MIB.to_string();
    let (dir, sock) = (data.display().to_string(), data.join("edge-sock/policy"));
    let args = Args::parse_from([
        "jkbase-server",
        "--fc-dir=/none",
        "--agent-bin=/none",
        &format!("--data-dir={dir}"),
        &format!("--domain={}", keeper.about.domain),
        &format!("--mail-vm-budget-mib={budget}"),
        &format!("--mail-edge-addr={EDGE_HTTP}"),
        &format!("--mail-socket={}", sock.display()),
        &format!("--mail-edge-uid={UID}"),
        &format!("--admin-token={ADMIN}"),
    ]);
    boot::needs::enforce(store, data).unwrap();
    let tls = Tls {
        acme_delegation_zone: String::new(),
        acme_budget: Default::default(),
        cert_manager: None,
    };
    let (routing, domains) = (&keeper.routing, &keeper.domains);
    let logs = LogStore::new(data.join("logs"));
    let hosting = data.join("hosting");
    let state = boot::control::app_state(&args, store, &logs, hosting, routing, domains, &tls);
    let mut state = state.unwrap();
    let mail = boot::mail::prepare(&args).unwrap();
    state.mail = mail.settings.clone();
    let _ = state.mail_access.set(accounts.reconciler().clone());
    let state = Arc::new(state);
    let host = keeper.platform.lock().await.host_id.clone();
    let accounts_of = accounts.reconciler().clone();
    let deliverer = crate::mail_vm::deliver::Deliverer::new(accounts_of, Default::default());
    let planes = accounts.planes();
    boot::mail::spawn(mail, &state, planes, data, None, &host, deliverer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = jkbase_control::api::router(state, args.domain.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

/// The real mail edge, as a user of its own.
struct Edge(Child);

impl Edge {
    fn start(bin: &Path, data: &Path) -> Self {
        let own = |name: &str| {
            let dir = data.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::chown(&dir, Some(UID), Some(UID)).unwrap();
            dir
        };
        // Its unit's limit of open files.
        let mut child = Command::new("prlimit");
        child
            .arg("--nofile=16384")
            .arg(bin.join("jkbase-mail"))
            .args(["--listen", EDGE_HTTP, "--backend", "capture"])
            .arg("--policy-socket")
            .arg(data.join("edge-sock/policy"))
            .arg("--spool-dir")
            .arg(own("edge-spool"))
            .arg("--capture-dir")
            .arg(own("edge-sent"))
            .args(["--smtp-hostname", "mx.onbox.example", "--smtp-listen", MX])
            .args(["--dns-server", "127.0.0.1"])
            .args(["--submission-hostname", "mail.onbox.example"])
            .args(["--submission-listen", "172.16.0.1:587"])
            .uid(UID)
            .gid(UID);
        // SAFETY: one system call. It runs after the change of user, which would undo it.
        unsafe {
            child.pre_exec(|| {
                // Gone with the test, also after a SIGKILL.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = child.spawn().unwrap();
        let up = || TcpStream::connect(EDGE_HTTP).is_ok() && TcpStream::connect(MX).is_ok();
        wait_for("the mail edge", up);
        Self(child)
    }
}

impl Drop for Edge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every name is unknown to it: without an answer the edge would put the letter off.
fn no_such_name() {
    let socket = UdpSocket::bind("127.0.0.1:53").unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 1500];
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            // The question alone: its name ends with a zero, then type and class.
            let Some(end) = buf[12..n].iter().position(|b| *b == 0) else {
                continue;
            };
            let mut said = buf[..12 + end + 5].to_vec();
            said[2..12].copy_from_slice(&[0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0]);
            let _ = socket.send_to(&said, from);
        }
    });
}

/// `jkbase mail …` on the project: whether it went well, and what it said.
fn cli(api: u16, command: &str) -> (bool, String) {
    let api = format!("--api=http://127.0.0.1:{api}");
    let args = format!("mail {command} --project=shop {api}");
    ran("jkbase", &args.split(' ').collect::<Vec<_>>())
}

/// A letter for jo by SMTP from the machine outside.
fn letter(data: &Path) -> bool {
    let file = data.join("letter.eml");
    let text = "From: Ann <ann@else.example>\r\nTo: jo@shop.example\r\nSubject: the first\r\n\
                Date: Mon, 28 Dec 2026 10:00:00 +0000\r\nMessage-ID: <1@else.example>\r\n\r\nHello.\r\n";
    std::fs::write(&file, text).unwrap();
    let sent = Command::new("ip")
        .args(["netns", "exec", "jkonbox", "curl", "-sSv", "-m", "60"])
        .arg(format!("smtp://{MX}/mail.else.example"))
        .args(["--mail-from", "ann@else.example", "--mail-rcpt", JO, "-T"])
        .arg(&file)
        .status();
    sent.unwrap().success()
}

/// Whether the check before each start lets the build at `bin` start on this data.
fn may_start(data: &Path, service: &str, bin: &Path) -> bool {
    let script = data.join("start-check.sh");
    std::fs::write(&script, include_str!("../../../../../tools/start-check.sh")).unwrap();
    let out = Command::new("bash")
        .arg(&script)
        .args(["judge", service, "--needs"])
        .arg(data.join("needs"))
        .arg("--bin")
        .arg(bin)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    println!("{service} {}: {} {said}", bin.display(), out.status);
    assert!(out.status.success() || said.contains("can't do: mailboxes"));
    out.status.success()
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the header of onbox.rs"]
fn from_no_mailbox_to_a_letter_read() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let (new, old) = (input("JKB_BIN"), input("JKB_OLDER_BIN"));
    let _world = World::new(&data);
    // Of this network namespace alone. In production systemd opens the ports.
    std::fs::write("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0").unwrap();
    no_such_name();
    let store = Store::open(&data.join("control.redb")).unwrap();
    let sender = jkbase_control::store::test_support::mail_sender;
    sender(&store, "shop", "t1", "shop.example", true, 1);
    drop(store);
    let owner = owners_token(&data);
    // SAFETY: nothing else in this process reads or sets the environment now.
    unsafe {
        std::env::set_var(TOKEN, owner);
        std::env::set_var("JKBASE_ADMIN_TOKEN", ADMIN);
    }
    let needs = || std::fs::read_to_string(data.join("needs")).unwrap();
    let refused = |api, command: &str, why: &str| {
        let (ok, said) = cli(api, command);
        assert!(!ok && said.contains(why), "{command}: {said}");
        assert_eq!(needs(), NONE, "{command}");
    };
    let add = format!("mailbox add {JO}");
    let operator_adds = format!("{add} --as-operator");

    let mut server = Server::start("https://onbox.example/source-1");
    server.does("accounts on");
    let api = u16::try_from(server.ask("first on").as_u64().unwrap()).unwrap();
    let edge = Edge::start(&old, &data);
    refused(api, "mailboxes enable", "operator switches them on");
    assert_eq!(server.ask("state")["plane"], Value::Null);
    for service in ["server", "edge"] {
        let bin = old.join(["jkbase-server", "jkbase-mail"][usize::from(service == "edge")]);
        assert!(may_start(&data, service, &bin), "nothing is needed yet");
    }
    println!("STEP 1 passed: a customer can't switch mailboxes on, and older builds may start");

    let (ok, _) = cli(api, "mailboxes enable --as-operator");
    assert!(ok);
    let ip = server.on("the VM's first boot", None);
    assert_eq!(needs(), NONE);
    println!("STEP 2 passed: the operator switched them on, and the mail VM runs at {ip}");

    refused(api, &add, "operator's to make");
    refused(api, &operator_adds, "the first mailbox can't be made");
    drop(edge);
    refused(api, &operator_adds, "the first mailbox can't be made");
    let _edge = Edge::start(&new, &data);
    refused(api, &add, "operator's to make");
    println!("STEP 3 passed: no first mailbox by a customer, nor with an older edge or none");

    let (ok, _) = cli(api, &operator_adds);
    assert!(ok);
    assert_eq!(needs(), NEEDED);
    println!("STEP 4 passed: the operator made it, and the need is on disk");

    let bins = [("server", "jkbase-server"), ("edge", "jkbase-mail")];
    for (service, name) in bins {
        assert!(!may_start(&data, service, &old.join(name)), "older {name}");
        assert!(may_start(&data, service, &new.join(name)), "this {name}");
    }
    println!("STEP 5 passed: older builds are refused at the start, these aren't");

    // Until the VM has the mailbox the edge puts its mail off (451), and the sender tries again.
    let id = access::known(&mut server);
    assert!(letter(&data), "the edge took no letter");
    let (_, jo) = access::password(&mut server, &id);
    let numbers: Vec<u16> = serde_json::from_value(server.ask("ports")).unwrap();
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let host = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    let host = host.hostname;
    let signs_in = || Imap::signs_in(ports::tls(&data, &host, ports::dial(numbers[0])), &jo);
    let letters = || {
        let mut imap = signs_in().ok()?;
        Some(imap.count_in("INBOX") + imap.count_in("\"Junk Mail\""))
    };
    wait_for("the letter", || letters() == Some(1));
    let mut imap = signs_in().unwrap();
    let inbox = imap.count_in("INBOX") == 1;
    imap.select_in(if inbox { "INBOX" } else { "\"Junk Mail\"" });
    let text = imap.read(1).unwrap();
    assert!(
        text.contains("Subject: the first\r\n") && text.trim_end().ends_with("Hello."),
        "{text}"
    );
    drop(imap);
    println!("STEP 6 passed: a letter came in by port 25, and jo signed in and read it");

    // A client comes while the VM is being put to sleep. Whichever is first, it gets in, and at
    // its first attempt: a second one would only find the VM asleep and wake it as usual.
    server.until("ready to sleep", |s| s["ready"] == true);
    let old = vmm();
    let begun = Instant::now();
    server.send("hibernate");
    std::thread::sleep(Duration::from_millis(50));
    let first = signs_in().map(drop);
    println!(
        "a sign-in during the stop: {first:?}, {:.1?}",
        begun.elapsed()
    );
    let wait = Duration::from_secs(120);
    let stopped = server.answers.recv_timeout(wait).unwrap();
    println!("the stop: {stopped}, {:.1?}", begun.elapsed());
    assert_eq!(first, Ok(()), "a sign-in during the stop");
    let another = || letters() == Some(1) && vmm().is_some() && vmm() != old;
    wait_for("a VM after the stop", another);
    println!("STEP 7 passed: a stop and a wake at once");

    let (ok, _) = cli(api, "mailbox add ann@shop.example");
    assert!(ok, "from here on a customer makes them");
    server.does("delete");
    let gone = |s: &Value| s["plane"].is_null() && s["left"] == json!(0);
    server.until("removed", gone);
    // Written again from the store, as the next start does it.
    server.kill();
    let store = Store::open(&data.join("control.redb")).unwrap();
    store.write_needs_file(&data.join("needs")).unwrap();
    assert_eq!(needs(), NEEDED, "for good");
    println!("STEP 8 passed: the VM is gone, and the need stays");
}
