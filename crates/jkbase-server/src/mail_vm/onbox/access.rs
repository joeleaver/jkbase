//! On-box: who loses a way in is out, with a real mail VM, the host's own ports and its reconciler
//! (docs/mail-vm.md): also when the VM slept, and when it was killed right after it confirmed. Its
//! page cache is gone then, and a password it had destroyed may be back. A few minutes; run as the
//! whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::access::who_loses_a_way_in_is_out`.

use super::client::{Imap, Mail, User};
use super::world::World;
use super::{ID, Keeper, Server, input, ports, shop, vmm, wait_for};
use crate::boot::Planes;
use crate::mail_vm::reconcile::{self, Reconciler};
use jkbase_control::api::{MailAccess, PasswordError, PasswordRequest};
use jkbase_control::store::{By, Store};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

pub(super) const JO: &str = "jo@shop.example";

pub(super) fn by() -> By<'static> {
    By {
        platform_domain: "onbox.example",
        ..jkbase_control::store::test_support::by("t1")
    }
}

/// Every project's domain is its name and `.example`.
fn project_at(address: &str) -> &str {
    let (_, domain) = address.split_once('@').expect(address);
    domain.strip_suffix(".example").expect(address)
}

/// The server's part: the loop that main.rs starts for the accounts, and what the API does.
pub(super) struct Accounts {
    store: Store,
    planes: Planes,
    sessions: Arc<jkbase_proxy::mail_ports::sessions::MailSessions>,
    running: Option<(Arc<Reconciler>, JoinHandle<()>)>,
}

impl Accounts {
    pub(super) fn new(keeper: &Keeper, store: Store) -> Self {
        let planes = Planes {
            platform: keeper.platform.clone(),
            routing: keeper.routing.clone(),
            domains: keeper.domains.clone(),
            shipper: keeper.shipper.clone(),
        };
        Self {
            store,
            planes,
            sessions: keeper.sessions.clone(),
            running: None,
        }
    }

    pub(super) fn reconciler(&self) -> &Arc<Reconciler> {
        &self.running.as_ref().expect("accounts on").0
    }

    pub(super) fn planes(&self) -> &Planes {
        &self.planes
    }

    pub(super) async fn does(&mut self, command: &str) -> Value {
        let now = jkbase_control::auth::timestamp();
        match command.split_once(' ').expect(command) {
            ("accounts", "on") => {
                let (store, sessions) = (self.store.clone(), self.sessions.clone());
                let r = Reconciler::new(&self.planes, store, sessions);
                self.running = Some((r.clone(), tokio::spawn(reconcile::run(r))));
                Value::Null
            }
            ("accounts", "off") => {
                let (r, running) = self.running.take().expect("accounts on");
                running.abort();
                let _ = running.await;
                // A round that is under way goes on by itself, and has the plane's turn.
                if let Some(plane) = self.store.mailbox_plane("shop").unwrap() {
                    drop(r.turns.of(&plane.mbx_id).lock().await);
                }
                Value::Null
            }
            ("mailbox", address) => {
                let free = Default::default();
                let made =
                    self.store
                        .add_mailbox(project_at(address), by(), address, None, free, now);
                json!(made.unwrap().err().map(|e| format!("{e:?}")))
            }
            // Its row, and whether the ports are shut.
            ("row", address) => {
                let project = project_at(address);
                let plane = self.store.mailbox_plane(project).unwrap().unwrap();
                let rows = self.store.list_mailboxes(project).unwrap().unwrap();
                let m = rows.iter().find(|m| m.address == address).unwrap();
                json!({
                    "id": m.id, "there": m.vm_account_id.is_some(), "revision": m.revision,
                    "account": m.vm_account_id,
                    "shut": self.store.mail_sign_in_shut(&plane.mbx_id).unwrap(),
                })
            }
            ("undelete", address) => {
                let back = self.store.restore_mailbox("shop", by(), address, now);
                json!(back.unwrap().err().map(|e| format!("{e:?}")))
            }
            // Of the shop's, unless a project is named after it.
            ("password", of) => {
                let (mailbox_id, project) = of.split_once(' ').unwrap_or((of, "shop"));
                let what = PasswordRequest {
                    project_id: project.into(),
                    tenant_id: "t1".into(),
                    operator: false,
                    mailbox_id: mailbox_id.into(),
                    name: "phone".into(),
                };
                match self.reconciler().add_password(what).await {
                    Ok(made) => json!({
                        "tag": made.tag, "address": made.address, "secret": made.secret,
                    }),
                    Err(PasswordError::Refused(r)) => json!(format!("{r:?}")),
                    Err(PasswordError::Unavailable) => json!("unavailable"),
                }
            }
            // As the API's `change` does it.
            ("revoke", tag) => {
                let s = &self.store;
                let row = s.revoke_app_password("shop", by(), JO, tag, now);
                let row = row.unwrap().unwrap();
                assert!(row.closing.is_some());
                self.reconciler().close("shop");
                Value::Null
            }
            other => panic!("{other:?}"),
        }
    }
}

/// Jo's mailbox, once the VM has it: its id.
pub(super) fn mailbox(server: &mut Server) -> String {
    server.does(&format!("mailbox {JO}"));
    known(server)
}

/// Its id, once the VM has jo's mailbox, which is in the store.
pub(super) fn known(server: &mut Server) -> String {
    let begun = Instant::now();
    loop {
        let row = server.ask(&format!("row {JO}"));
        if row["there"] == true {
            return row["id"].as_str().unwrap().into();
        }
        assert!(begun.elapsed() < Duration::from_secs(120), "{row}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A new app password for jo's mailbox, and its tag.
pub(super) fn password(server: &mut Server, mailbox: &str) -> (String, User) {
    let made = server.ask(&format!("password {mailbox}"));
    let of = |key: &str| made[key].as_str().unwrap_or_else(|| panic!("{made}"));
    assert_eq!(of("address"), JO);
    let user = User {
        address: JO.into(),
        password: of("secret").into(),
    };
    (of("tag").into(), user)
}

struct Password {
    tag: String,
    user: User,
}

/// What a client gets that names `user`.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Gets {
    In,
    /// The mail server's own no.
    Refused,
    /// No mail server: the ports are shut.
    Away,
}

fn gets(answer: Result<(), String>) -> Gets {
    match answer {
        Ok(()) => Gets::In,
        Err(said) if said.starts_with("a NO") => Gets::Refused,
        Err(said) => {
            assert!(said.contains("BYE"), "{said}");
            Gets::Away
        }
    }
}

struct Pass<'a> {
    server: Server,
    data: &'a Path,
    host: String,
    imap: u16,
    jo: String,
}

impl Pass<'_> {
    fn password(&mut self) -> Password {
        let (tag, user) = password(&mut self.server, &self.jo);
        Password { tag, user }
    }

    fn at_the_ports(&self, p: &Password) -> Gets {
        let stream = ports::tls(self.data, &self.host, ports::dial(self.imap));
        gets(Imap::signs_in(stream, &p.user).map(drop))
    }

    fn row(&mut self) -> Value {
        self.server.ask(&format!("row {JO}"))
    }

    /// Until the VM has all that was taken away. The mailbox's revision then.
    fn until_open(&mut self, what: &str) -> u64 {
        let begun = Instant::now();
        let row = loop {
            let row = self.row();
            if row["shut"] == false {
                break row;
            }
            assert!(begun.elapsed() < Duration::from_secs(180), "{what}: shut");
            std::thread::sleep(Duration::from_millis(20));
        };
        println!("{what}: the ports open after {:.1?}", begun.elapsed());
        row["revision"].as_u64().unwrap()
    }

    fn only(&self, what: &str, kept: &Password, gone: &Password) {
        assert_eq!(self.at_the_ports(gone), Gets::Refused, "{what}: revoked");
        assert_eq!(self.at_the_ports(kept), Gets::In, "{what}: kept");
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the header of onbox.rs"]
fn who_loses_a_way_in_is_out() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    let mut server = Server::start("https://onbox.example/source-1");
    let ip = server.on("first boot", None);
    server.does("accounts on");
    // While the VM runs.
    let jo = mailbox(&mut server);
    let numbers: Vec<u16> = serde_json::from_value(server.ask("ports")).unwrap();
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    let mut pass = Pass {
        server,
        data: &data,
        host: facts.hostname.clone(),
        imap: numbers[0],
        jo,
    };

    let (kept, one) = (pass.password(), pass.password());
    for p in [&kept, &one] {
        assert_eq!(pass.at_the_ports(p), Gets::In);
    }

    // Its open session ends too.
    let stream = ports::tls(&data, &pass.host, ports::dial(pass.imap));
    let mut open = Imap::signs_in(stream, &one.user).unwrap();
    pass.server.does(&format!("revoke {}", one.tag));
    let begun = Instant::now();
    open.ends();
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(20), "cut after {took:.1?}");
    pass.until_open("revoked while awake");
    pass.only("awake", &kept, &one);

    // Made on one that sleeps, which wakes for it.
    pass.server.sleeps();
    let begun = Instant::now();
    let two = pass.password();
    println!("a password of a VM that slept: {:.1?}", begun.elapsed());
    pass.server.restored();
    assert_eq!(pass.at_the_ports(&two), Gets::In);

    // Revoked while it sleeps: no client could wake it, so the host does.
    pass.server.sleeps();
    pass.server.does(&format!("revoke {}", two.tag));
    assert_eq!(pass.at_the_ports(&two), Gets::Away);
    pass.until_open("revoked while asleep");
    pass.server.restored();
    pass.only("asleep", &kept, &two);

    // Killed as soon as it has confirmed a revocation. Nobody sees to the accounts of the next one
    // for now, to look at it as it comes up.
    let three = pass.password();
    assert_eq!(pass.at_the_ports(&three), Gets::In);
    pass.server.does(&format!("revoke {}", three.tag));
    let before = pass.until_open("revoked, to be killed");
    let old = vmm();
    let kill = Command::new("kill")
        .args(["-KILL", &old.unwrap().to_string()])
        .status();
    assert!(kill.unwrap().success());
    pass.server.does("accounts off");
    wait_for("the VMM's end", || vmm() != old);
    pass.server.on("killed", old);
    // The cold start itself shut them: nothing else has changed the row.
    let row = pass.row();
    assert_eq!(row["shut"], true, "open after a cold start");
    assert_eq!(row["revision"].as_u64(), Some(before + 1), "{row}");
    for p in [&kept, &three] {
        assert_eq!(pass.at_the_ports(p), Gets::Away);
    }
    // Past the ports, as nobody else can be: whether the danger is real on this disk.
    let mail = Mail::new(&ip, &facts.admin_secret);
    println!(
        "the revoked password in the VM after a cold start: {:?}",
        gets(mail.signs_in(&three.user))
    );
    pass.server.does("accounts on");
    pass.until_open("after the cold start");
    pass.only("after the cold start", &kept, &three);
    assert_eq!(gets(mail.signs_in(&three.user)), Gets::Refused);

    pass.server.does("accounts off");
    pass.server.does("delete");
    let gone = |s: &Value| s["plane"].is_null() && s["left"] == 0;
    pass.server.until("removed", gone);
}
