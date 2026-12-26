//! On-box: a mailbox with its letters, calendar and contacts from a real mail VM into a bucket, whole; and one cut in the middle by
//! the VM's end, of which nothing is left. A few minutes; run as the whole life is (the header of
//! `onbox.rs`), by the name `mail_vm::onbox::export::a_mailbox_becomes_an_archive`.

use super::access::{self, JO};
use super::client::Mail;
use super::world::World;
use super::{ID, Server, input, shop, vmm};
use crate::mail_vm::deliver::Deliverer;
use crate::mail_vm::export::Exporter;
use crate::mail_vm::reconcile::Reconciler;
use crate::objectstore_service::ObjectStoreService;
use futures_util::TryStreamExt;
use jkbase_control::api::{ExportRequest, MailExport};
use jkbase_control::store::{MailboxExport, Store};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUCKET: &str = "backups";

/// The server's part: what main.rs starts for exports, and what the API does.
pub(super) struct Exports {
    store: Store,
    storage: Arc<ObjectStoreService>,
    exporter: Arc<dyn MailExport>,
    data: PathBuf,
}

impl Exports {
    pub(super) async fn new(store: Store, data: &Path, accounts: Arc<Reconciler>) -> Self {
        let dir = data.join("objects");
        std::fs::create_dir_all(&dir).unwrap();
        let host = "storage.onbox.example".to_string();
        let storage = ObjectStoreService::new(dir, store.clone(), host, Default::default());
        let storage = Arc::new(storage);
        let bucket = storage.store_of("shop").await.create_bucket(BUCKET).await;
        bucket.unwrap();
        let deliverer = Deliverer::new(accounts, Default::default());
        Self {
            store,
            exporter: Exporter::new(deliverer, storage.clone()),
            storage,
            data: data.into(),
        }
    }

    fn last(&self) -> Option<MailboxExport> {
        let plane = self.store.mailbox_plane("shop").unwrap().unwrap();
        let jo = self.jo();
        self.store.mailbox_export(&plane.mbx_id, &jo).unwrap()
    }

    fn jo(&self) -> String {
        let rows = self.store.list_mailboxes("shop").unwrap().unwrap();
        rows.into_iter().find(|m| m.address == JO).unwrap().id
    }

    pub(super) async fn does(&self, command: &str) -> Value {
        match command {
            "begin" => {
                let what = ExportRequest {
                    project_id: "shop".into(),
                    tenant_id: "t1".into(),
                    mailbox_id: self.jo(),
                    address: JO.into(),
                    bucket: BUCKET.into(),
                };
                json!(self.exporter.clone().begin(what).await.is_ok())
            }
            // Of the last one, and how many objects and unfinished uploads there are.
            "state" => {
                let e = self.last().unwrap();
                let store = self.storage.store_of("shop").await;
                let uploads = store.list_multipart_uploads(BUCKET).await.unwrap();
                json!({
                    "state": e.state, "why": e.why, "letters": e.letters,
                    "events": e.events, "contacts": e.contacts, "told": e.noticed,
                    "objects": store.usage_counts().await.unwrap().1, "uploads": uploads.len(),
                })
            }
            // Where the test can read it.
            "fetch" => {
                let store = self.storage.store_of("shop").await;
                let key = self.last().unwrap().key;
                let (meta, body) = store.get_object(BUCKET, &key).await.unwrap();
                let all: Vec<_> = body.stream(0, meta.size).try_collect().await.unwrap();
                std::fs::write(self.data.join("export.tar"), all.concat()).unwrap();
                Value::Null
            }
            other => panic!("{other}"),
        }
    }
}

fn until(server: &mut Server, what: &str, is: impl Fn(&Value) -> bool) -> Value {
    let begun = Instant::now();
    loop {
        let state = server.ask("export state");
        if is(&state) {
            println!("{what} after {:.1?}: {state}", begun.elapsed());
            return state;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(300),
            "{what}: {state}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the header of onbox.rs"]
fn a_mailbox_becomes_an_archive() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    let mut server = Server::start("https://onbox.example/source-1");
    let ip = server.on("first boot", None);
    server.does("accounts on");
    let id = access::mailbox(&mut server);
    let (_, jo) = access::password(&mut server, &id);
    let image = jkbase_common::vm_paths::metadata_image(&data, ID);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    let mail = Mail::new(&ip, &facts.admin_secret);
    // One of them larger than a part of the upload.
    let sizes = [300, 12 << 20, 70_000];
    for (n, size) in (1..).zip(sizes) {
        mail.append(&jo, n, size).unwrap();
    }

    let home = |kind: &str| format!("/dav/{kind}/{}/default/", JO.replace('@', "%40"));
    let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:one\r\n\
                 DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nSUMMARY:an event\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n";
    let contact = "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:one\r\nFN:a contact\r\nEND:VCARD\r\n";
    mail.put(&jo, &(home("cal") + "one.ics"), "text/calendar", event);
    mail.put(&jo, &(home("card") + "one.vcf"), "text/vcard", contact);

    server.does("exports on");
    // From a VM that sleeps.
    server.sleeps();
    assert_eq!(server.ask("export begin"), true);
    let done = until(&mut server, "told", |s| !s["told"].is_null());
    assert_eq!(
        (&done["state"], &done["told"]),
        (&json!("done"), &json!(true))
    );
    assert_eq!(done["letters"], sizes.len());
    assert_eq!((&done["events"], &done["contacts"]), (&json!(1), &json!(1)));
    assert_eq!((&done["objects"], &done["uploads"]), (&json!(1), &json!(0)));
    server.does("export fetch");
    let file = std::fs::File::open(data.join("export.tar")).unwrap();
    let mut archive = tar::Archive::new(file);
    let (mut letters, mut others, mut last) = (Vec::new(), Vec::new(), String::new());
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        last = entry.path().unwrap().to_str().unwrap().into();
        if last.ends_with(".eml") {
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            letters.push(text);
        } else if last.ends_with(".ics") || last.ends_with(".vcf") {
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            others.push(text);
        }
    }
    assert_eq!(last, "complete.json");
    assert_eq!(others.len(), 2);
    assert!(others[0].contains("SUMMARY:an event") && others[1].contains("FN:a contact"));
    for (n, size) in (1..=3).zip(sizes) {
        let is = |l: &&String| l.contains(&format!("Subject: {n}\r\n"));
        let letter = letters.iter().find(is).unwrap();
        assert!(letter.len() >= size, "{n}: {}", letter.len());
    }
    // The notice is there too.
    let begun = Instant::now();
    while mail.count(&jo) != sizes.len() + 1 {
        assert!(begun.elapsed() < Duration::from_secs(60), "no notice");
        std::thread::sleep(Duration::from_secs(1));
    }

    // Enough that the VM's end comes in the middle.
    for n in 10..30 {
        mail.append(&jo, n, 12 << 20).unwrap();
    }
    assert_eq!(server.ask("export begin"), true);
    until(&mut server, "it reads", |s| s["uploads"] == 1);
    let kill = Command::new("kill")
        .args(["-KILL", &vmm().unwrap().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let cut = until(&mut server, "cut", |s| s["state"] == "failed");
    assert_eq!((&cut["objects"], &cut["uploads"]), (&json!(1), &json!(0)));
    server.does("accounts off");
    server.does("delete");
}
