//! On-box: a mailbox with its letters, calendar and contacts from a real mail VM into a bucket, whole
//! and byte for byte. A minute; run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::export::a_mailbox_becomes_an_archive`.
//!
//! `export_cut.rs` has those that are cut in the middle, and how long a large one takes.

use super::access::{self, JO};
use super::client::{Mail, User, letter};
use super::world::World;
use super::{ID, Server, input, shop};
use crate::mail_vm::deliver::Deliverer;
use crate::mail_vm::export::Exporter;
use crate::mail_vm::reconcile::Reconciler;
use crate::objectstore_service::ObjectStoreService;
use futures_util::TryStreamExt;
use jkbase_control::api::{ExportRequest, MailExport};
use jkbase_control::store::{MailboxExport, Store};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUCKET: &str = "backups";
const SOURCE: &str = "https://onbox.example/source-1";
pub(super) const SOON: Duration = Duration::from_secs(60);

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
        // The server before this one may have made it.
        let shop = storage.store_of("shop").await;
        if !shop.bucket_exists(BUCKET).await.unwrap() {
            shop.create_bucket(BUCKET).await.unwrap();
        }
        let exporter = Exporter::new(
            Deliverer::new(accounts, Default::default()),
            storage.clone(),
        );
        // As main.rs does.
        exporter.end_old();
        Self {
            store,
            exporter,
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

/// Jo's mailbox in a VM that is up, and what a test does to it.
pub(super) struct Pass {
    pub(super) server: Server,
    pub(super) mail: Mail,
    pub(super) jo: User,
    /// Of the app password `jo` signs in with.
    tag: String,
    account: String,
    data: PathBuf,
}

impl Pass {
    pub(super) fn new(data: &Path) -> Self {
        // Before there is a VM: its disk grows with the first mailbox, and that restarts it.
        let store = Store::open(&data.join("control.redb")).unwrap();
        let free = Default::default();
        let made = store.add_mailbox("shop", access::by(), JO, None, free, 5);
        made.unwrap().unwrap();
        drop(store);
        let mut server = Server::start(SOURCE);
        let ip = server.on("first boot", None);
        server.does("accounts on");
        let id = access::known(&mut server);
        let (tag, jo) = access::password(&mut server, &id);
        let row = server.ask(&format!("row {JO}"));
        server.does("exports on");
        Self {
            server,
            mail: mail(data, &ip),
            jo,
            tag,
            account: row["account"].as_str().unwrap().into(),
            data: data.into(),
        }
    }

    /// Another server, after the last one was killed.
    pub(super) fn next_server(&mut self) {
        self.server = Server::start(SOURCE);
        self.server.on("the next server", None);
        self.server.does("accounts on");
        self.server.does("exports on");
    }

    /// Up as a VM other than `than`.
    pub(super) fn on(&mut self, what: &str, than: Option<u32>) {
        let ip = self.server.on(what, than);
        self.mail = mail(&self.data, &ip);
    }

    pub(super) fn begin(&mut self) {
        assert_eq!(self.server.ask("export begin"), true);
    }

    pub(super) fn until(
        &mut self,
        what: &str,
        most: Duration,
        is: impl Fn(&Value) -> bool,
    ) -> Value {
        let begun = Instant::now();
        loop {
            let state = self.server.ask("export state");
            if is(&state) {
                println!("{what} after {:.1?}: {state}", begun.elapsed());
                return state;
            }
            assert!(begun.elapsed() < most, "{what}: {state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Until the only app password is the one of jo's own.
    pub(super) fn password_goes(&self) {
        self.passwords("its password is gone", |there| there == [&*self.tag]);
    }

    /// Until its own password is in the VM, beside jo's.
    pub(super) fn password_comes(&self) {
        self.passwords("its password is there", |there| {
            there.len() == 2 && there.contains(&self.tag)
        });
    }

    fn passwords(&self, what: &str, are: impl Fn(&[String]) -> bool) {
        let begun = Instant::now();
        loop {
            let there = self.mail.passwords(&self.account);
            if are(&there) {
                return println!("{what} after {:.1?}", begun.elapsed());
            }
            assert!(begun.elapsed() < SOON, "{what}: {there:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The last archive, which must be whole and have these letters as they were put there, each once.
    /// What else is in it: `.ics` and `.vcf`, and how many other letters.
    pub(super) fn archive(
        &mut self,
        letters: impl Iterator<Item = (u64, usize)>,
    ) -> (Vec<String>, usize) {
        self.server.does("export fetch");
        let file = std::fs::File::open(self.data.join("export.tar")).unwrap();
        let mut archive = tar::Archive::new(std::io::BufReader::new(file));
        let mut want: HashMap<u64, usize> = letters.collect();
        let (mut things, mut others, mut last) = (Vec::new(), 0, String::new());
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            last = entry.path().unwrap().to_str().unwrap().into();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            if last.ends_with(".eml") {
                let subject = text.lines().find_map(|l| l.strip_prefix("Subject: "));
                let n = subject.and_then(|s| s.parse().ok());
                match n.and_then(|n| Some((n, want.remove(&n)?))) {
                    Some((n, size)) => assert!(text == letter(n, size), "{n} is another"),
                    None => others += 1,
                }
            } else if last.ends_with(".ics") || last.ends_with(".vcf") {
                things.push(text);
            }
        }
        assert_eq!(last, "complete.json");
        assert!(want.is_empty(), "not in it: {want:?}");
        (things, others)
    }
}

fn mail(data: &Path, ip: &str) -> Mail {
    let image = jkbase_common::vm_paths::metadata_image(data, ID);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    Mail::new(ip, &facts.admin_secret)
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
    let mut pass = Pass::new(&data);
    // One of them larger than a part of the upload.
    let sizes = [300, 12 << 20, 70_000];
    for (n, size) in (1..).zip(sizes) {
        pass.mail.append(&pass.jo, n, size).unwrap();
    }

    let home = |kind: &str| format!("/dav/{kind}/{}/default/", JO.replace('@', "%40"));
    let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:one\r\n\
                 DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nSUMMARY:an event\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n";
    let contact = "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:one\r\nFN:a contact\r\nEND:VCARD\r\n";
    let put = |to: &str, kind, text| pass.mail.put(&pass.jo, to, kind, text);
    put(&(home("cal") + "one.ics"), "text/calendar", event);
    put(&(home("card") + "one.vcf"), "text/vcard", contact);

    // From a VM that sleeps.
    pass.server.sleeps();
    pass.begin();
    let done = pass.until("told", 5 * SOON, |s| !s["told"].is_null());
    assert_eq!(
        (&done["state"], &done["told"]),
        (&json!("done"), &json!(true))
    );
    assert_eq!(done["letters"], sizes.len());
    assert_eq!((&done["events"], &done["contacts"]), (&json!(1), &json!(1)));
    assert_eq!((&done["objects"], &done["uploads"]), (&json!(1), &json!(0)));
    let (things, others) = pass.archive((1..).zip(sizes));
    assert_eq!((things, others), (vec![event.into(), contact.into()], 0));
    pass.password_goes();
    // The notice is there too.
    let begun = Instant::now();
    while pass.mail.count(&pass.jo) != sizes.len() + 1 {
        assert!(begun.elapsed() < SOON, "no notice");
        std::thread::sleep(Duration::from_secs(1));
    }
    pass.server.does("accounts off");
    pass.server.does("delete");
}
