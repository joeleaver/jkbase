//! Exports from the mail VMs' rig into a real object store: what ends one, and that only a whole one
//! leaves an object. Time is the test's: it goes on only when nothing else does.

use super::*;
use crate::mail_vm::export::Exporter;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::host_upload::{HostUpload, Target};
use base64::Engine;
use futures_util::TryStreamExt;
use jkbase_control::api::{ExportNotBegun, ExportRequest, MailExport};
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{ExportRefusal, ExportState, MailboxExport, PlaneState};
use jkbase_objectstore::ObjectStore;
use serde_json::{Value, json};
use std::sync::atomic::AtomicUsize;

const BUCKET: &str = "backups";

/// How the mail server gives out the letter it is told to be difficult about.
#[derive(Clone, Copy, PartialEq)]
enum Gives {
    /// Half of it, and nothing more until [`Shelf::go`].
    Half,
    /// A byte every ten seconds, without an end.
    Drips,
    /// Another length than it has.
    Short,
}

/// What `jo` has in the mailbox, as somebody signed in as `jo` is given it.
struct Shelf {
    letters: SyncMutex<Vec<Vec<u8>>>,
    odd: SyncMutex<Option<(usize, Gives)>>,
    go: tokio::sync::Semaphore,
    /// Exports that are being given a difficult letter.
    held: AtomicUsize,
    most_held: AtomicUsize,
}

impl Default for Shelf {
    fn default() -> Self {
        Self {
            letters: Default::default(),
            odd: Default::default(),
            go: tokio::sync::Semaphore::new(0),
            held: Default::default(),
            most_held: Default::default(),
        }
    }
}

fn http(length: usize, body: &[u8]) -> Vec<u8> {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
    [head.as_bytes(), body].concat()
}

impl Shelf {
    fn call(&self, method: &str, arguments: &Value) -> Value {
        let letters = self.letters.lock().unwrap();
        let ids = || arguments["ids"].as_array().unwrap().iter();
        match method {
            "Mailbox/query" => match arguments["position"].as_u64() {
                Some(1..) => json!({"ids": []}),
                _ => json!({"ids": ["in"]}),
            },
            "Mailbox/get" => json!({"list": [
                {"id": "in", "name": "Inbox", "parentId": null, "role": "inbox"}]}),
            "Email/query" => {
                let from = arguments["anchor"].as_str();
                let from = from.map_or(0, |a| a[1..].parse::<usize>().unwrap() + 1);
                let all: Vec<_> = (from..letters.len()).map(|n| format!("e{n}")).collect();
                json!({ "ids": all })
            }
            "Email/get" => {
                let one = |id: &Value| {
                    let n: usize = id.as_str().unwrap()[1..].parse().unwrap();
                    json!({"id": id, "blobId": format!("b{n}"), "size": letters[n].len(),
                        "mailboxIds": {"in": true}, "keywords": {},
                        "receivedAt": "2026-12-26T10:00:00Z"})
                };
                json!({"list": ids().map(one).collect::<Vec<_>>()})
            }
            other => panic!("an export asked for {other}"),
        }
    }

    async fn give(&self, n: usize, line: &mut DuplexStream) -> std::io::Result<()> {
        let letter = self.letters.lock().unwrap()[n].clone();
        let odd = *self.odd.lock().unwrap();
        let Some((_, how)) = odd.filter(|(at, _)| *at == n) else {
            return line.write_all(&http(letter.len(), &letter)).await;
        };
        let (half, rest) = letter.split_at(letter.len() / 2);
        if how == Gives::Short {
            return line.write_all(&http(letter.len(), half)).await;
        }
        let held = self.held.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_held.fetch_max(held, Ordering::SeqCst);
        line.write_all(&http(letter.len(), half)).await?;
        let mut end = [0];
        if how == Gives::Drips {
            loop {
                sleep(std::time::Duration::from_secs(10)).await;
                line.write_all(b"x").await?;
            }
        }
        tokio::select! {
            _ = self.go.acquire() => line.write_all(rest).await?,
            _ = line.read(&mut end) => {}
        }
        self.held.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Both VMs, and behind `jo`'s and `bo`'s passwords their letters.
#[derive(Clone)]
struct Post<F> {
    vms: Vms<F>,
    shelf: Arc<Shelf>,
}

impl<F, R> Connect for Post<F>
where
    F: Fn(IpAddr, u16) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<()>> + Send,
{
    type Stream = DuplexStream;
    async fn connect(&self, ip: IpAddr, port: u16) -> Result<DuplexStream> {
        let through = self.vms.connect(ip, port).await?;
        if port == LMTP_PORT {
            return Ok(through);
        }
        let vm = match ip.to_string() == SHOP {
            true => self.vms.shop,
            false => self.vms.blog,
        };
        let (ours, theirs) = tokio::io::duplex(4096);
        tokio::spawn(answer(vm, self.shelf.clone(), theirs, through));
        Ok(ours)
    }
}

/// The host's own calls go to the fake; a mailbox's are answered here.
async fn answer(
    vm: &'static Vm,
    shelf: Arc<Shelf>,
    mut line: DuplexStream,
    mut through: DuplexStream,
) -> Option<()> {
    let mut head = vec![0; 28];
    line.read_exact(&mut head).await.ok()?;
    while !head.ends_with(b"\r\n\r\n") {
        head.push(line.read_u8().await.ok()?);
    }
    let text = String::from_utf8_lossy(&head[28..]).into_owned();
    let length = text.split("content-length: ").nth(1);
    let length = length.map_or(0, |l| l.lines().next().unwrap().parse().unwrap());
    let mut body = vec![0; length];
    line.read_exact(&mut body).await.ok()?;
    let login = text.split("Basic ").nth(1).unwrap().lines().next().unwrap();
    let login = base64::engine::general_purpose::STANDARD.decode(login);
    let login = String::from_utf8(login.unwrap()).unwrap();
    let (user, secret) = login.split_once(':').unwrap();
    if !["jo@shop.example", "al@shop.example", "bo@blog.example"].contains(&user) {
        through.write_all(&[head, body].concat()).await.ok()?;
        let _ = tokio::io::copy_bidirectional(&mut line, &mut through).await;
        return None;
    }
    if !vm.state.lock().unwrap().lets_in(secret) {
        let no = b"HTTP/1.1 401 No\r\ncontent-length: 0\r\n\r\n";
        return line.write_all(no).await.ok();
    }
    if let Some(rest) = text.strip_prefix("GET /jmap/download/") {
        let blob = rest.split('/').nth(1).unwrap();
        return shelf.give(blob[1..].parse().unwrap(), &mut line).await.ok();
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    let call = &body["methodCalls"][0];
    let method = call[0].as_str().unwrap();
    let said = shelf.call(method, &call[1]);
    let said = json!({"methodResponses": [[method, said, "0"]]}).to_string();
    line.write_all(&http(said.len(), said.as_bytes()))
        .await
        .ok()
}

type Plain = fn(IpAddr, u16) -> std::future::Ready<Result<()>>;

struct Exports {
    m: Mail,
    shelf: Arc<Shelf>,
    gates: Arc<ProjectWriteGates>,
    storage: Arc<ObjectStoreService>,
    exporter: Arc<Exporter<Post<Plain>>>,
}

/// `jo` of the shop has three letters, and the shop a bucket; the blog has one of its own.
async fn exports() -> Exports {
    let m = mail().await;
    let shelf = Arc::new(Shelf::default());
    for n in 0..3 {
        let text = format!("Subject: letter {n}\r\n\r\n{}\r\n", "text ".repeat(200));
        shelf.letters.lock().unwrap().push(text.into_bytes());
    }
    let gates = Arc::<ProjectWriteGates>::default();
    let dir = m.r.dir.path().to_path_buf();
    let storage = ObjectStoreService::new(dir, m.r.store.clone(), "s".into(), gates.clone());
    let storage = Arc::new(storage);
    for (project, bucket) in [("shop", BUCKET), ("blog", "blogs-own")] {
        let store = storage.store_of(project).await;
        store.create_bucket(bucket).await.unwrap();
    }
    let exporter = exporter(&m, &shelf, &storage, plain);
    Exports {
        m,
        shelf,
        gates,
        storage,
        exporter,
    }
}

fn exporter(
    m: &Mail,
    shelf: &Arc<Shelf>,
    storage: &Arc<ObjectStoreService>,
    on: Plain,
) -> Arc<Exporter<Post<Plain>>> {
    let by = m.by(WELL, on);
    let host = Deliverer {
        reconciler: by.reconciler,
        activity: by.activity,
        connect: Post {
            vms: by.connect,
            shelf: shelf.clone(),
        },
    };
    Exporter::new(Arc::new(host), storage.clone())
}

async fn eventually(what: &str, is: impl AsyncFn() -> bool) {
    for _ in 0..20_000 {
        if is().await {
            return;
        }
        sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("never: {what}");
}

impl Exports {
    fn request(&self, project: &str, name: &str, bucket: &str) -> ExportRequest {
        let m = self.m.r.row(project, name);
        ExportRequest {
            project_id: project.into(),
            tenant_id: if project == "shop" { "t1" } else { "t2" }.into(),
            mailbox_id: m.id,
            address: m.address,
            bucket: bucket.into(),
        }
    }

    async fn begin(&self, name: &str) -> MailboxExport {
        let what = self.request("shop", name, BUCKET);
        match self.exporter.clone().begin(what).await {
            Ok(e) => e,
            Err(ExportNotBegun::Refused(r)) => panic!("{r:?}"),
            Err(_) => panic!("not begun"),
        }
    }

    fn odd(&self, letter: usize, how: Gives) {
        *self.shelf.odd.lock().unwrap() = Some((letter, how));
    }

    /// An export that has got half of the second letter.
    async fn in_the_middle(&self) -> MailboxExport {
        self.odd(1, Gives::Half);
        let e = self.begin("jo").await;
        self.held().await;
        e
    }

    async fn held(&self) {
        let held = async || self.shelf.held.load(Ordering::SeqCst) == 1;
        eventually("half a letter", held).await;
    }

    fn row(&self, e: &MailboxExport) -> MailboxExport {
        let row = self.m.r.store.mailbox_export(&e.mbx_id, &e.mailbox_id);
        row.unwrap().unwrap()
    }

    async fn ended(&self, e: &MailboxExport) -> MailboxExport {
        eventually("an end", async || !self.row(e).open()).await;
        self.row(e)
    }

    async fn store(&self) -> Arc<ObjectStore> {
        self.storage.store_of("shop").await
    }

    /// Neither an object nor an upload, and no password but those that are somebody's.
    async fn nothing_is_left(&self) {
        let store = self.store().await;
        let uploads = store.list_multipart_uploads(BUCKET).await.unwrap();
        assert!(uploads.is_empty(), "{uploads:?}");
        assert_eq!(store.usage_counts().await.unwrap().1, 0, "an object");
        self.m.r.round(&self.m.r.vms()).await;
        assert_eq!(self.tags(), Vec::<String>::new());
    }

    async fn failed(&self, e: &MailboxExport, why: &str) {
        let row = self.ended(e).await;
        assert_eq!(row.state, ExportState::Failed);
        let is = row.why.unwrap();
        assert!(is.contains(why), "{is}");
        assert!(row.ended_unix.is_some());
        self.nothing_is_left().await;
    }

    fn tags(&self) -> Vec<String> {
        self.m.r.shop.state.lock().unwrap().tags()
    }

    async fn archive(&self, e: &MailboxExport) -> Vec<u8> {
        let store = self.store().await;
        let (meta, body) = store.get_object(BUCKET, &e.key).await.unwrap();
        let all: Vec<_> = body.stream(0, meta.size).try_collect().await.unwrap();
        all.concat()
    }
}

fn has(archive: &[u8], text: &[u8]) -> bool {
    archive.windows(text.len()).any(|w| w == text)
}

#[tokio::test(start_paused = true)]
async fn a_whole_mailbox_becomes_an_object_and_the_mailbox_is_told() {
    let x = exports().await;
    let e = x.begin("jo").await;
    assert_eq!(e.state, ExportState::Waiting);
    assert!(e.key.starts_with("mailbox-exports/jo@shop.example/20"));
    let row = x.ended(&e).await;
    assert_eq!(
        (row.state, row.why, row.letters),
        (ExportState::Done, None, 3)
    );
    let archive = x.archive(&e).await;
    assert_eq!(row.archive_bytes, archive.len() as u64);
    for letter in x.shelf.letters.lock().unwrap().iter() {
        assert!(has(&archive, letter));
    }
    assert!(tar::Archive::new(&archive[..]).entries().unwrap().count() >= 3);
    eventually("a notice", async || x.row(&e).noticed == Some(true)).await;
    let letters = x.m.letters();
    let [notice] = &letters[..] else { panic!() };
    assert!(notice.contains("RCPT TO:<jo@shop.example>"), "{notice}");
    assert!(notice.contains("copied into an archive"), "{notice}");
    // Its password is gone, and nothing else is left.
    x.m.r.round(&x.m.r.vms()).await;
    assert_eq!(x.tags(), Vec::<String>::new());
    let uploads = x.store().await.list_multipart_uploads(BUCKET).await;
    assert!(uploads.unwrap().is_empty());
    // Again, into another object.
    let again = x.begin("jo").await;
    assert_eq!(x.ended(&again).await.state, ExportState::Done);
    assert_eq!(x.store().await.usage_counts().await.unwrap().1, 2);
}

#[tokio::test(start_paused = true)]
async fn an_empty_mailbox_is_an_archive_too() {
    let x = exports().await;
    x.shelf.letters.lock().unwrap().clear();
    let e = x.begin("jo").await;
    let row = x.ended(&e).await;
    assert_eq!(
        (row.state, row.letters),
        (ExportState::Done, 0),
        "{:?}",
        row.why
    );
    assert!(
        tar::Archive::new(&x.archive(&e).await[..])
            .entries()
            .is_ok()
    );
}

/// The reconciler goes on meanwhile, and doesn't take the export's password for a stray one.
#[tokio::test(start_paused = true)]
async fn the_reconciler_leaves_the_password_of_a_live_export() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    let tags = x.tags();
    assert_eq!(tags.len(), 1);
    assert_eq!(x.m.r.round(&x.m.r.vms()).await, 0, "nothing is due");
    x.m.r.reconciler.ask(&e.mbx_id);
    assert_eq!(x.m.r.round(&x.m.r.vms()).await, 1, "and the turn is free");
    assert_eq!(x.tags(), tags);
    assert_eq!(x.row(&e).state, ExportState::Running);
    let store = x.store().await;
    assert_eq!(store.usage_counts().await.unwrap().1, 0, "no object yet");
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    x.m.r.round(&x.m.r.vms()).await;
    assert_eq!(x.tags(), Vec::<String>::new());
}

/// In the middle of a letter, and within seconds.
#[tokio::test(start_paused = true)]
async fn it_is_cut_when_what_it_goes_by_changes() {
    type Change = fn(&Exports);
    let suspended: Change = |x| x.m.r.change("jo", suspend(true));
    let deleted: Change = |x| {
        let s = &x.m.r.store;
        let gone = s.delete_mailbox("shop", by("t1"), "jo@shop.example", unix_now());
        gone.unwrap().unwrap();
    };
    let upgraded: Change = |x| {
        let plane = x.m.r.plane("shop");
        x.m.r.store.begin_mail_upgrade(&plane, false, 1).unwrap();
    };
    let revoked: Change = |x| assert!(x.m.r.store.delete_mail_approval("shop").unwrap());
    let slept: Change = |x| {
        let mut plat = x.m.r.platform.try_lock().unwrap();
        plat.vm_states.insert(ID.into(), VmLifecycle::Hibernated);
    };
    let restarted: Change = |x| {
        let mut plat = x.m.r.platform.try_lock().unwrap();
        plat.vm_incarnations.commit(ID);
    };
    for (change, why) in [
        (suspended, "the mailbox was suspended"),
        (deleted, "the mailbox was deleted"),
        (upgraded, "is being upgraded"),
        (revoked, "stopped by an operator"),
        (slept, "restarted meanwhile"),
        (restarted, "restarted meanwhile"),
    ] {
        let x = exports().await;
        let e = x.in_the_middle().await;
        let began = Instant::now();
        change(&x);
        let row = x.ended(&e).await;
        assert!(began.elapsed().as_secs() < 5, "{why}");
        assert_eq!(row.state, ExportState::Failed);
        assert!(row.why.as_ref().unwrap().contains(why), "{row:?}");
        assert_eq!(x.shelf.held.load(Ordering::SeqCst), 0, "still connected");
        let store = x.store().await;
        assert_eq!(store.usage_counts().await.unwrap().1, 0);
        assert!(
            store
                .list_multipart_uploads(BUCKET)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(x.m.letters().is_empty(), "nothing was exported to tell of");
        // For the reconciler, which gets to it once the plane is on and its VM up.
        assert!(x.m.r.reconciler.notes.lock().unwrap().exports.is_empty());
    }
    let x = exports().await;
    let e = x.in_the_middle().await;
    x.m.r.change("jo", suspend(true));
    x.failed(&e, "suspended").await;
}

/// It is given letters all the time, and still ends.
#[tokio::test(start_paused = true)]
async fn an_export_ends_after_an_hour() {
    let x = exports().await;
    x.shelf.letters.lock().unwrap()[1] = vec![b'x'; 1 << 20];
    x.odd(1, Gives::Drips);
    let began = Instant::now();
    let e = x.begin("jo").await;
    x.failed(&e, "over an hour").await;
    let took = began.elapsed().as_secs();
    assert!((3000..=3600).contains(&took), "{took}");
}

#[tokio::test(start_paused = true)]
async fn whatever_goes_wrong_leaves_nothing_and_says_why() {
    let x = exports().await;
    x.odd(2, Gives::Short);
    let e = x.begin("jo").await;
    x.failed(&e, "broke off").await;

    // From before there were exports.
    *x.shelf.odd.lock().unwrap() = None;
    x.m.r.shop.state.lock().unwrap().refuses = Some("add-password");
    let e = x.begin("jo").await;
    x.failed(&e, "too old").await;
    x.m.r.shop.state.lock().unwrap().refuses = None;

    let mut quota = x.m.r.store.get_quota("shop").unwrap();
    let max = std::mem::replace(&mut quota.storage_bytes_max, 1);
    x.m.r.store.set_quota("shop", &quota).unwrap();
    let e = x.begin("jo").await;
    x.failed(&e, "storage quota").await;
    (quota.storage_bytes_max, quota.max_objects) = (max, 0);
    x.m.r.store.set_quota("shop", &quota).unwrap();
    let e = x.begin("jo").await;
    x.failed(&e, "as many objects").await;
    assert!(x.m.letters().is_empty());
}

/// A panic is an end like any other.
#[tokio::test(start_paused = true)]
async fn an_export_that_breaks_the_job_fails() {
    let mut x = exports().await;
    x.exporter = exporter(&x.m, &x.shelf, &x.storage, |_, _| panic!("on purpose"));
    let e = x.begin("jo").await;
    x.failed(&e, "our side").await;
}

#[tokio::test(start_paused = true)]
async fn only_into_a_bucket_of_the_project() {
    let x = exports().await;
    for bucket in ["blogs-own", "none", "", "../../blog", "a/b"] {
        let begun = x.exporter.clone().begin(x.request("shop", "jo", bucket));
        assert!(
            matches!(begun.await, Err(ExportNotBegun::NoBucket)),
            "{bucket}"
        );
    }
    let mut theirs = x.request("shop", "jo", BUCKET);
    theirs.tenant_id = "t2".into();
    assert!(x.exporter.clone().begin(theirs).await.is_err());
    assert!(x.m.r.store.unsettled_mailbox_exports().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_at_a_time_and_a_waiting_one_ends_by_itself() {
    let x = exports().await;
    let running = x.in_the_middle().await;
    let blog = x.request("blog", "bo", "blogs-own");
    let blog = x.exporter.clone().begin(blog).await;
    let blog = blog.unwrap_or_else(|_| panic!("not begun"));
    x.m.r.add("shop", "al");
    x.m.r.round(&x.m.r.vms()).await;
    let al = x.begin("al").await;
    // Less than what a mail server may be silent for.
    sleep(std::time::Duration::from_secs(20)).await;
    for waits in [&blog, &al] {
        let row = x.row(waits);
        assert_eq!(row.state, ExportState::Waiting, "{:?}", row.why);
    }
    // It isn't its turn, and it is told at once.
    let address = "al@shop.example";
    let store = &x.m.r.store;
    store
        .change_mailbox("shop", by("t1"), address, &suspend(true), FREE, 1)
        .unwrap()
        .unwrap();
    let row = x.ended(&al).await;
    assert_eq!(row.why.as_deref(), Some("the mailbox was suspended"));
    assert_eq!(x.row(&running).state, ExportState::Running);
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&running).await.state, ExportState::Done);
    assert_eq!(x.ended(&blog).await.state, ExportState::Done);
    assert_eq!(x.shelf.most_held.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn it_wakes_the_vm() {
    let x = exports().await;
    let sleeping = VmLifecycle::Hibernated;
    (x.m.r.platform.lock().await.vm_states).insert(ID.into(), sleeping);
    let e = x.begin("jo").await;
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    assert_eq!(*x.m.r.woken.lock().unwrap(), [ID]);
}

/// A delete waits for whoever writes: not for the mail VM.
#[tokio::test(start_paused = true)]
async fn it_does_not_hold_up_the_projects_delete() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    let began = Instant::now();
    let within = std::time::Duration::from_secs(60);
    let drained = x.gates.drain("shop", within).await;
    assert!(drained.is_ok() && began.elapsed().as_secs() == 0);
    x.m.r.store.delete_mailbox_plane("shop", 1).unwrap();
    x.m.r.store.delete_project("shop").unwrap();
    drop(drained);
    let held = async || x.shelf.held.load(Ordering::SeqCst) == 0;
    eventually("the end of it", held).await;
    let row = x.m.r.store.mailbox_export(&e.mbx_id, &e.mailbox_id);
    assert_eq!(row.unwrap(), None);
}

/// What a killed server leaves: a row that isn't over, and an upload.
#[tokio::test(start_paused = true)]
async fn a_restart_ends_what_was_under_way() {
    let x = exports().await;
    let m = x.m.r.row("shop", "jo");
    let write = async |id: &str, completing: bool, make: bool| {
        let new = jkbase_control::store::NewExport {
            project_id: "shop",
            tenant_id: "t1",
            mailbox_id: &m.id,
            id,
            bucket: BUCKET,
            key: id,
        };
        let row = x.m.r.store.begin_mailbox_export(new, 1).unwrap().unwrap();
        let to = Target {
            project_id: "shop".into(),
            tenant_id: "t1".into(),
            bucket: BUCKET.into(),
            key: id.into(),
        };
        let up = HostUpload::begin(x.storage.clone(), to, "application/x-tar").await;
        let mut up = up.unwrap();
        up.write(b"archive").await.unwrap();
        up.flush().await.unwrap();
        if make {
            up.complete().await.unwrap();
        }
        let step = |r: &mut MailboxExport| {
            r.state = ExportState::Running;
            (r.completing, r.archive_bytes) = (completing, 7);
        };
        x.m.r.store.step_mailbox_export(&row, step).unwrap();
        x.exporter.end_old();
        x.ended(&row).await
    };
    for completing in [false, true] {
        let row = write(&format!("cut-{completing}"), completing, false).await;
        assert_eq!(row.state, ExportState::Failed);
        assert!(row.why.unwrap().contains("restarted"));
        x.nothing_is_left().await;
    }
    // Something of its name, but not from its last step.
    let row = write("others", false, true).await;
    assert_eq!(row.state, ExportState::Failed);
    let row = write("whole", true, true).await;
    assert_eq!((row.state, row.why.clone()), (ExportState::Done, None));
    eventually("a notice", async || x.row(&row).noticed == Some(true)).await;
    // Done, and the server ended before the mailbox was told.
    let untold = |r: &mut MailboxExport| r.noticed = None;
    x.m.r.store.step_mailbox_export(&row, untold).unwrap();
    x.exporter.end_old();
    eventually("the notice", async || x.row(&row).noticed == Some(true)).await;
    assert_eq!(x.m.letters().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_cannot_be_told_is_no_failure() {
    let x = exports().await;
    let e = x.in_the_middle().await;
    x.m.edit(|a| a["usedDiskQuota"] = u64::MAX.into());
    x.shelf.go.add_permits(1);
    assert_eq!(x.ended(&e).await.state, ExportState::Done);
    eventually("a try", async || x.row(&e).noticed.is_some()).await;
    assert_eq!(x.row(&e).noticed, Some(false));
}

#[tokio::test(start_paused = true)]
async fn the_stores_refusals_come_through() {
    let x = exports().await;
    x.in_the_middle().await;
    let again = x.exporter.clone().begin(x.request("shop", "jo", BUCKET));
    let Err(ExportNotBegun::Refused(why)) = again.await else {
        panic!("begun, or refused in another way")
    };
    assert_eq!(why, ExportRefusal::Open(ExportState::Running));
    let plane = x.m.r.plane("shop");
    x.m.r.store.begin_mail_upgrade(&plane, false, 1).unwrap();
    let again = x.exporter.clone().begin(x.request("shop", "jo", BUCKET));
    let Err(ExportNotBegun::Refused(why)) = again.await else {
        panic!("begun, or refused in another way")
    };
    assert_eq!(why, ExportRefusal::MailServer(PlaneState::Upgrading));
}
