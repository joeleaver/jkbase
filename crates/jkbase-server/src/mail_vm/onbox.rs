//! On-box: a mail VM's whole life with the real launcher, fence, first boot and keeper, on a
//! machine for tests. One run takes about 15 minutes.
//!
//! **Refuses** a machine with anything of a jkbase on it (its data, its service, a bridge, a TAP, a
//! rule, a cgroup) or any running Firecracker. Everything it makes is its own; it is removed at the
//! end, also after a failure. After a SIGKILL of the test itself: the same command with
//! `JKB_ONBOX_CLEAN=1`, which works only on a directory a run of this test made.
//!
//! In: root, /dev/kvm, bash, curl, iproute2, iptables, ebtables, e2fsprogs, util-linux, and
//! - `JKB_FC`: Firecracker 1.15.1, with `jailer-v1.15.1-x86_64` beside it (tools/fetch-firecracker.sh)
//! - `JKB_KERNEL`: the guest kernel; `JKB_ROOTFS`: the rootfs with the agent of THIS commit
//! - `JKB_BASELAYERS`: a layer store with the mail layer (docs/mail-layer.md, "Bake")
//! - `JKB_PROBE_ROOTFS`: any ext4 image with bash, coreutils, iproute2 and perl (bionic.rootfs.ext4)
//! - `JKB_DATA`: a directory that isn't there yet, on a real filesystem with 30 GB free
//!
//! ```text
//! cargo build -p jkbase-agent --release --target x86_64-unknown-linux-musl
//! OUT=$PWD/.firecracker/onbox-rootfs.ext4 \
//!     AGENT_BIN=$PWD/target/x86_64-unknown-linux-musl/release/jkbase-agent tools/build-runtime-rootfs.sh
//! cargo test -p jkbase-server --bin jkbase-server --no-run     # prints <test-bin>
//! F=$PWD/.firecracker; sudo tools/onbox-ns.sh env JKB_DATA=/var/tmp/mail-onbox \
//!     JKB_FC=$F/release-v1.15.1-x86_64/firecracker-v1.15.1-x86_64 JKB_KERNEL=<vmlinux> \
//!     JKB_ROOTFS=$F/onbox-rootfs.ext4 JKB_BASELAYERS=$F/baselayers \
//!     JKB_PROBE_ROOTFS=$F/bionic.rootfs.ext4 \
//!     <test-bin> --ignored --exact --nocapture mail_vm::onbox::a_mail_vms_whole_life
//! ```
//!
//! `onbox-ns.sh` keeps it away from the machine's own rules, links and `/var/jkbase`. Its cgroup is
//! directly under the root all the same, so it can't sit inside a slice.
//!
//! `access.rs` has a second, shorter one: app passwords revoked, with the host's reconciler;
//! `upgrade.rs` a third: the mail server's upgrades, forward and back; `letters.rs` letters on their way
//! meanwhile; `guesses.rs` wrong passwords at the ports; `export.rs` a mailbox read into a bucket,
//! `export_cut.rs` what cuts that short; `memory.rs` letters full of new words, which the search
//! index takes in steps; `uploads.rs` large letters at once, a full disk and a VM that dies; `off.rs`
//! mailboxes switched off and on again; `first.rs` the first mailbox of a platform; `rehearsal.rs` the
//! nightly copy of the disk, its check, its loss and the way back.
//!
//! Not covered: a client on another machine, space that comes back by
//! Stalwart's own hourly cleanup, a power cut, a Firecracker upgrade.

use super::boot::Platform;
use super::keeper::Keeper;
use crate::platform::PlatformState;
use jkbase_control::store::{MailboxPlane, PlaneStep, Store};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

mod access;
mod client;
mod edge;
mod escaped;
mod export;
mod export_cut;
mod first;
mod guesses;
mod letters;
mod memory;
mod off;
mod ports;
mod probe;
mod rehearsal;
mod upgrade;
mod uploads;
pub(crate) mod world;

use client::Mail;
use world::World;

const ID: &str = "shop.mail";
/// Set for the process that plays the server.
const SERVER: &str = "JKB_ONBOX_SERVER";
const LEAF: &str = "/sys/fs/cgroup/jkbase-mail/shop";

/// Whether this process is that server: the only one in which mailboxes are on.
pub(super) fn is_server() -> bool {
    std::env::var_os(SERVER).is_some()
}

fn input(name: &str) -> PathBuf {
    let path = std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    PathBuf::from(path)
}

fn platform(data: &Path, store: Store) -> PlatformState {
    let mut plat = PlatformState::for_test(data, store);
    plat.firecracker_bin = data.join("fc/firecracker-v1.15.1-x86_64");
    plat.kernel_path = data.join("vmlinux");
    // As at a start: a snapshot is restored only on the rootfs it ran on, found by its hash.
    let cas = data.join("base-rootfs");
    (plat.base_rootfs_path, plat.base_rootfs_hash) =
        crate::rootfs_cas::place(&data.join("rootfs.ext4"), &cas).unwrap();
    plat
}

/// The server's part: what main.rs starts for mail VMs, and commands on stdin.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: a_mail_vms_whole_life starts it"]
async fn server() {
    if !is_server() {
        return;
    }
    // Why a VM was reaped, or a plane failed, is said nowhere else.
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .init();
    let data = input("JKB_DATA");
    let store = Store::open(&data.join("control.redb")).unwrap();
    let plat = Arc::new(Mutex::new(platform(&data, store.clone())));
    let keeper = Keeper::for_test(
        plat.clone(),
        &data,
        Platform {
            domain: "onbox.example".into(),
            source: crate::layer_plan::SourceOffer {
                published: None,
                unpublished: std::env::var("JKB_ONBOX_SOURCE")
                    .ok()
                    .map(|address| format!("shop={address}")),
                on_request: None,
            },
        },
    );
    crate::tap::ensure_runtime_source_guard_chain()
        .await
        .unwrap();
    crate::disk_recovery::settle(&plat).await;
    // The website of `off.rs` runs in a VM of its own.
    let (routing, domains) = (&keeper.routing, &keeper.domains);
    crate::adoption::adopt_or_reap_runtime_vms(&plat, routing, domains).await;
    super::adopt::adopt_or_reap(&plat, &keeper.routing, &keeper.domains).await;
    let mut backups = rehearsal::server::Backups::start(&keeper, &store, &data).await;
    tokio::spawn(super::fence_loop::run(plat.clone()));
    tokio::spawn(super::keeper::run(keeper.clone()));
    let mut accounts = access::Accounts::new(&keeper, store.clone());
    let mut edge = None;
    let mut exports = None;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            tx.send(line.unwrap()).unwrap();
        }
        std::process::exit(0);
    });
    while let Some(command) = rx.recv().await {
        let plane = || store.mailbox_plane("shop").unwrap();
        let answer = match command.as_str() {
            "state" => {
                let running = plat.lock().await.vm_states.get(ID).copied();
                let slot = store.get_vm_allocation(ID).unwrap();
                let ready = match &slot {
                    Some(slot) => super::may_snapshot(ID, &slot.ip).await,
                    None => false,
                };
                let to_it = |to: &&String| slot.as_ref().is_some_and(|s| to.starts_with(&s.ip));
                let routes = keeper.routing.read().await.values().filter(to_it).count();
                json!({
                    "ready": ready, "asleep": store.get_snapshot_meta(ID).unwrap().is_some(),
                    "plane": plane().map(|p| p.state), "failure": plane().and_then(|p| p.failure),
                    "upgrade": plane().and_then(|p| p.upgrade),
                    "vm": format!("{running:?}"), "ip": slot.as_ref().map(|s| &s.ip),
                    "left": store.mail_vms_to_remove().unwrap().len(),
                    "routes": routes,
                    "reserved": plane().map(|p| p.reserved_mem_mib),
                })
            }
            // Of the record alone: `state` asks the VM too, and waits for one that is stopped.
            "step" => json!({
                "plane": plane().map(|p| p.state), "upgrade": plane().and_then(|p| p.upgrade),
            }),
            // Killed as soon as the record says so, for a step too short to be seen from outside.
            step if step.starts_with("die at ") => {
                let (store, step) = (store.clone(), step["die at ".len()..].to_string());
                std::thread::spawn(move || {
                    loop {
                        let plane = store.mailbox_plane("shop").unwrap().unwrap();
                        if json!(plane.upgrade)["step"] == *step {
                            let me = std::process::id().to_string();
                            Command::new("kill").args(["-KILL", &me]).status().unwrap();
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
                Value::Null
            }
            "hibernate" => {
                let (routing, logs) = (&keeper.routing, &keeper.shipper);
                let vm = super::unproven_tests::vm_of(&plat, ID).await;
                let why = crate::hibernate::Why::MustStop;
                crate::hibernate::hibernate_project(&vm, &plat, routing, logs, why).await;
                let state = plat.lock().await.vm_states.get(ID).copied();
                let asleep = state == Some(crate::platform::VmLifecycle::Hibernated);
                json!((!asleep).then(|| format!("{state:?}")))
            }
            "wake" => {
                let (routing, domains) = (keeper.routing.clone(), keeper.domains.clone());
                let logs = keeper.shipper.clone();
                let r = crate::wake::wake_project(ID, plat.clone(), routing, domains, logs);
                json!(r.await.map_err(|e| format!("{e:?}")).err())
            }
            "wake and leave" => {
                let (routing, domains) = (keeper.routing.clone(), keeper.domains.clone());
                let logs = keeper.shipper.clone();
                let r = crate::wake::wake_project(ID, plat.clone(), routing, domains, logs);
                let stayed = tokio::time::timeout(Duration::from_millis(50), r).await;
                json!(
                    stayed
                        .ok()
                        .map(|r| format!("over before the client left: {r:?}"))
                )
            }
            "ports" => json!(ports::open(&keeper, store.clone(), &data).await),
            // From cold, as after a change.
            "again" => {
                let step = store.step_mailbox_plane(&plane().unwrap(), PlaneStep::Starting);
                json!(step.unwrap().is_none().then_some("the plane has moved on"))
            }
            // The operator's word, which also gives up a copy that is kept.
            "upgrade" | "upgrade and die" => {
                let now = crate::platform::unix_now();
                let begun = store
                    .begin_mail_upgrade(&plane().unwrap(), true, now)
                    .unwrap();
                if command.ends_with("die") {
                    std::process::exit(0);
                }
                let begun_it = matches!(begun, jkbase_control::store::UpgradeBegin::Begun(_));
                json!((!begun_it).then(|| format!("{begun:?}")))
            }
            "grow" => {
                let free = Default::default();
                let by = jkbase_control::store::test_support::by("t1");
                let made = store.add_mailbox("shop", by, "big@shop.example", None, free, 5);
                json!(made.unwrap().err().map(|e| format!("{e:?}")))
            }
            "delete" => {
                store.delete_mailbox_plane("shop", 9).unwrap();
                Value::Null
            }
            "off" => {
                let off = store.disable_mailboxes("shop", "t1", 9).unwrap();
                let off = matches!(off, jkbase_control::store::PlaneDisable::Disabled(_));
                json!((!off).then_some("not switched off"))
            }
            "on again" => {
                let room = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
                let on = store.enable_mailboxes("shop", "t1", room, 9).unwrap();
                let on = matches!(on, jkbase_control::store::PlaneEnable::Enabled(_));
                json!((!on).then_some("not enabled"))
            }
            "site's address" => json!(store.get_vm_allocation("shop").unwrap().map(|s| s.ip)),
            "edge on" => {
                let (store, accounts) = (store.clone(), accounts.reconciler().clone());
                edge = Some(edge::Edge::new(&keeper, store, &data, accounts).await);
                Value::Null
            }
            "first on" => json!(first::serve(&keeper, &accounts, &store, &data).await),
            "exports on" => {
                let accounts = accounts.reconciler().clone();
                exports = Some(export::Exports::new(store.clone(), &data, accounts).await);
                Value::Null
            }
            "die in the steps" => {
                rehearsal::server::dies_in_the_steps(&store, edge.as_ref().unwrap());
                Value::Null
            }
            other => match (other.split_once(' '), &mut edge) {
                (Some(("site", text)), _) => off::deploys_site(&keeper, &data, text).await,
                (Some(("backup", what)), _) => backups.as_mut().unwrap().does(what).await,
                (Some(("export", what)), _) => exports.as_ref().unwrap().does(what).await,
                (Some(("edge", what)), Some(edge)) => edge.does(what).await,
                // Its address, once it is up.
                (Some(("address", project)), _) => {
                    let on = store.mailbox_plane(project).unwrap();
                    let slot = store.get_vm_allocation(&format!("{project}.mail")).unwrap();
                    match (on.map(|p| p.state), slot) {
                        (Some(jkbase_control::store::PlaneState::On), Some(slot)) => json!(slot.ip),
                        _ => Value::Null,
                    }
                }
                _ => accounts.does(other).await,
            },
        };
        println!("\n@@{answer}");
    }
}

/// That process, as the pass sees it. Dropped, it is killed the hard way, as a crash is.
struct Server {
    child: Child,
    stdin: ChildStdin,
    answers: Receiver<Value>,
    /// How its last wake went, in its log's word: `restored`, or why it was a cold boot.
    outcome: Arc<std::sync::Mutex<String>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Server {
    fn start(source: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("mail_vm::onbox::server")
            .env(SERVER, "1")
            .env("JKB_ONBOX_SOURCE", source)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, answers) = channel();
        let outcome = Arc::new(std::sync::Mutex::new(String::new()));
        let said = outcome.clone();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                match line.strip_prefix("@@") {
                    Some(json) => drop(tx.send(serde_json::from_str(json).unwrap())),
                    None => {
                        if let Some((_, how)) = line.split_once("wake_outcome=") {
                            *said.lock().unwrap() = how.trim_matches('"').to_string();
                        }
                        println!("  server: {line}");
                    }
                }
            }
        });
        let stdin = child.stdin.take().unwrap();
        Self {
            child,
            stdin,
            answers,
            outcome,
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        self.ended();
    }

    fn ended(&mut self) {
        let begun = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(begun.elapsed() < Duration::from_secs(600), "still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").unwrap();
    }

    fn ask(&mut self, command: &str) -> Value {
        self.send(command);
        let wait = Duration::from_secs(120);
        self.answers.recv_timeout(wait).expect(command)
    }

    /// `null` says it went well.
    fn does(&mut self, command: &str) {
        assert_eq!(self.ask(command), Value::Null, "{command}");
    }

    fn until(&mut self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let begun = Instant::now();
        loop {
            let state = self.ask("state");
            if ok(&state) {
                println!("{what}: after {:.1?}", begun.elapsed());
                return state;
            }
            assert!(
                begun.elapsed() < Duration::from_secs(420),
                "{what}: {state}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Asleep with a snapshot, not just stopped.
    fn sleeps(&mut self) {
        self.until("ready to sleep", |s| s["ready"] == true);
        self.does("hibernate");
        assert_eq!(self.ask("state")["asleep"], true, "no snapshot");
        assert_eq!(vmm(), None);
    }

    /// Its last wake went on from the snapshot.
    fn restored(&self) {
        assert_eq!(*self.outcome.lock().unwrap(), "restored");
    }

    /// Up as a VM other than `than`, whose mail server answers; its address.
    fn on(&mut self, what: &str, than: Option<u32>) -> String {
        let state = self.until(what, |s| {
            s["plane"] == "on"
                && s["ready"] == true
                && s["vm"] == "Some(Running)"
                && vmm() != than
                && vmm().is_some()
        });
        assert_eq!(state["routes"], 0, "in the proxy's table");
        state["ip"].as_str().unwrap().to_string()
    }
}

/// The VMM's pid, read from its jail's cgroup.
fn vmm() -> Option<u32> {
    vmm_of("shop")
}

fn vmm_of(project: &str) -> Option<u32> {
    let leaf = Path::new(LEAF).with_file_name(project);
    let procs = std::fs::read_to_string(leaf.join("cgroup.procs")).ok()?;
    procs.lines().next()?.parse().ok()
}

fn figure(name: &str) -> String {
    let read = std::fs::read_to_string(format!("{LEAF}/{name}"));
    read.unwrap_or_default().trim().to_string()
}

fn mib(name: &str) -> u64 {
    figure(name).parse::<u64>().unwrap_or(0) >> 20
}

fn wait_for(what: &str, ok: impl Fn() -> bool) {
    let begun = Instant::now();
    while !ok() {
        assert!(begun.elapsed() < Duration::from_secs(120), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn a_mail_vms_whole_life() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return world::clean(&data);
    }
    let world = World::new(&data);
    probe::what_the_guest_reaches(&world);

    let plane = shop(&data);
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let disk = data.join("mail/data-disks/shop.mail.img");
    let source = "https://onbox.example/source-1";
    let mut server = Server::start(source);
    let ip = server.on("first boot", None);

    // The jail, its place and its limits.
    assert_eq!(figure("memory.max"), (640u64 << 20).to_string());
    assert_eq!(figure("memory.swap.max"), "0");
    assert_eq!(figure("pids.max"), "32");
    assert_eq!(world.loops(&disk), 1);
    assert_eq!(world.tap_owner(&ip), world.uid(&ip));

    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    assert_eq!(
        facts.hostname,
        format!("{}.mail.onbox.example", plane.mbx_id)
    );
    let mail = Mail::new(&ip, &facts.admin_secret);
    // A mailbox has 64 IMAP sessions at most (images/stalwart/settings.json).
    let users: Vec<_> = (1..8)
        .map(|n| mail.make_mailbox(&format!("u{n}")))
        .collect();
    let user = mail.make_mailbox("jo");
    mail.append(&user, 1, 1 << 10).unwrap();
    let kept = |what: &str| assert!(mail.count(&user) >= 1, "mail is gone: {what}");

    let memory = |when: &str| {
        let (now, peak) = (mib("memory.current"), mib("memory.peak"));
        // `anon` is the guest's own; `file` is cache, which the kernel takes back at the limit.
        let part = |name: &str| {
            let stat = figure("memory.stat");
            let line = stat.lines().find_map(|l| l.strip_prefix(name));
            line.unwrap().trim().parse::<u64>().unwrap() >> 20
        };
        let (anon, file) = (part("anon "), part("file "));
        println!("memory, {when}: now {now} MiB (anon {anon}, file {file}), peak {peak} MiB");
        assert!(figure("memory.events").contains("oom_kill 0"), "{when}");
    };
    memory("booted");
    for sessions in [1, 100, 300] {
        let to = users.iter().chain([&user]).cycle();
        let open: Vec<_> = to.take(sessions).map(|u| mail.idle(u)).collect();
        memory(&format!("{sessions} IMAP sessions"));
        drop(open);
    }

    // Sleep and wake, the network behind the fence again.
    for round in 1..=3 {
        server.sleeps();
        assert_eq!(world.loops(&disk), 0, "the disk is let go");
        let begun = Instant::now();
        server.does("wake");
        println!("wake {round}: {:.1?}", begun.elapsed());
        server.restored();
        memory("woken");
        assert!(world.fenced(&ip));
        kept("sleep");
        mail.append(&user, 10 + round, 1 << 10).unwrap();
    }

    // Its VMM can't free its loop's number for another disk, nor is anything lost by its trying.
    let attacked = |server: &Server, what: &str| {
        assert_eq!(
            escaped::loop_fds(server.child.id()).len(),
            1,
            "{what}: no pin"
        );
        escaped::unbind_own_disk(vmm().unwrap());
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(world.loops(&disk), 1, "{what}: unbound");
        mail.append(&user, 50, 1 << 20).unwrap();
        kept(what);
    };
    attacked(&server, "attacked");

    // The client that wakes it leaves at once. It comes up all the same, and not from cold.
    server.sleeps();
    server.does("wake and leave");
    server.on("woken by a client that left", None);
    server.restored();
    assert_eq!(world.loops(&disk), 1);
    kept("a wake without its client");

    // Asleep, and a client comes to the host's own ports.
    server.sleeps();
    let numbers: Vec<u16> = serde_json::from_value(server.ask("ports")).unwrap();
    ports::clients(&data, &facts.hostname, &numbers, &user);
    server.restored();
    memory("after the ports");

    // The server dies, the VM doesn't.
    let before = vmm();
    drop(server);
    assert!(before.is_some() && vmm() == before);
    let mut server = Server::start(source);
    server.on("re-adopted", None);
    assert_eq!(vmm(), before, "the same VM");
    kept("re-adoption");
    attacked(&server, "attacked after re-adoption");
    server.sleeps();
    assert_eq!(world.loops(&disk), 0, "the disk is let go");
    server.does("wake");
    server.restored();
    kept("a sleep after re-adoption");

    // It dies, and the next one hangs: each time another one comes, with the mail.
    for (signal, what) in [("-KILL", "dead"), ("-STOP", "hung")] {
        let before = vmm();
        let kill = Command::new("kill")
            .args([signal, &before.unwrap().to_string()])
            .status();
        assert!(kill.unwrap().success());
        server.on(what, before);
        assert!(world.fenced(&ip));
        kept(what);
    }

    // The server dies while it starts one: at once, and later.
    for after in [0, 300, 1500, 6000] {
        let old = vmm();
        server.does("again");
        wait_for("a new VM", || vmm().is_some() && vmm() != old);
        std::thread::sleep(Duration::from_millis(after));
        drop(server);
        server = Server::start(source);
        server.on(&format!("killed {after} ms into a launch"), old);
        assert_eq!(world.loops(&disk), 1);
        kept("a launch cut short");
    }

    // And while it puts one to sleep.
    for after in [0, 50, 300] {
        server.until("ready to sleep", |s| s["ready"] == true);
        server.send("hibernate");
        let next = data.join("mail/run/shop.mail/next.mem");
        wait_for("a snapshot begun", || {
            next.metadata().is_ok_and(|m| m.len() > 0) || vmm().is_none()
        });
        std::thread::sleep(Duration::from_millis(after));
        drop(server);
        server = Server::start(source);
        server.until("a plane to wake", |s| s["plane"] == "on");
        server.does("wake");
        // From cold, if there was no snapshot to go on from: awake before its mail server is.
        server.on("woken after a hibernate cut short", None);
        kept("a hibernate cut short");
        assert_eq!(world.loops(&disk), 1);
    }

    // Full. What is there can be read, and more room is all it needs.
    let small = disk.metadata().unwrap().len();
    let filled = (0..100).find(|n| mail.append(&user, 1000 + n, 8 << 20).is_err());
    println!("full after {filled:?} messages of 8 MiB");
    memory("full disk");
    assert!(filled.is_some(), "a disk of 512 MiB took 800");
    kept("a full disk");
    let old = vmm();
    server.does("grow");
    server.on("grown", old);
    assert!(disk.metadata().unwrap().len() > small);
    kept("growth");
    mail.append(&user, 2000, 8 << 20).unwrap();

    // Other facts: same layers, same disk, another boot.
    let old = vmm();
    drop(server);
    let source = "https://onbox.example/source-2";
    let mut server = Server::start(source);
    server.on("other facts", old);
    let now = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    assert_eq!(now.source_url, source);
    kept("other facts");

    server.does("delete");
    server.until("removed", |s| s["plane"].is_null() && s["left"] == 0);
    drop(server);
    assert!(!Path::new(LEAF).exists(), "its cgroup");
    assert_eq!(world.loops(&disk), 0);
    assert_eq!(world.tap_owner(&ip), None);
    assert!(!world.fenced(&ip) && !world.mail_rules(&ip));
    let left = world.files_of_the_vm();
    assert!(left.is_empty(), "{left:?}");
}

/// The project, its domain and its mailboxes, just enabled.
fn shop(data: &Path) -> MailboxPlane {
    enabled(data, "shop", 1)
}

/// `nth`: how many projects have mailboxes then.
fn enabled(data: &Path, project: &str, nth: u64) -> MailboxPlane {
    let store = Store::open(&data.join("control.redb")).unwrap();
    jkbase_control::store::test_support::mail_sender(
        &store,
        project,
        "t1",
        &format!("{project}.example"),
        true,
        1,
    );
    let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    store
        .enable_mailboxes(project, "t1", nth * share, 1)
        .unwrap();
    store.mailbox_plane(project).unwrap().unwrap()
}
