//! For the exports' tests: a mailbox with letters behind the mail VMs' rig, and a real object store.

use super::*;
use crate::mail_vm::export::Exporter;
use crate::objectstore_service::ObjectStoreService;
use base64::Engine;
use futures_util::TryStreamExt;
use jkbase_control::api::{ExportNotBegun, ExportRequest, MailExport};
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{ExportState, MailboxExport};
use jkbase_objectstore::ObjectStore;
use serde_json::{Value, json};
use std::sync::atomic::AtomicUsize;

pub(super) const BUCKET: &str = "backups";

/// How the mail server gives out the letter it is told to be difficult about.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Gives {
    /// Half of it, and nothing more until [`Shelf::go`].
    Half,
    /// A byte every ten seconds, without an end.
    Drips,
    /// Another length than it has.
    Short,
}

/// What `jo` has in the mailbox, as somebody signed in as `jo` is given it.
pub(super) struct Shelf {
    pub(super) letters: SyncMutex<Vec<Vec<u8>>>,
    pub(super) odd: SyncMutex<Option<(usize, Gives)>>,
    pub(super) go: tokio::sync::Semaphore,
    /// Exports that are being given a difficult letter.
    pub(super) held: AtomicUsize,
    pub(super) most_held: AtomicUsize,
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

pub(super) const EVENT: &[u8] = b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n";

pub(super) fn http(length: usize, body: &[u8]) -> Vec<u8> {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
    [head.as_bytes(), body].concat()
}

impl Shelf {
    pub(super) fn call(&self, method: &str, arguments: &Value) -> Value {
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

    pub(super) async fn give(&self, n: usize, line: &mut DuplexStream) -> std::io::Result<()> {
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
pub(super) struct Post<F> {
    pub(super) vms: Vms<F>,
    pub(super) shelf: Arc<Shelf>,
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

/// A calendar with one event, and no address book. `None` if it isn't asked for either.
fn dav(head: &str, user: &str) -> Option<Vec<u8>> {
    let mut words = head.split(' ');
    let (method, path) = (words.next()?, words.next()?);
    let home = |kind: &str| format!("/dav/{kind}/{}/", user.replace('@', "%40"));
    let one = |href: &str, what: &str| {
        format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:resourcetype>{what}\
             </D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        )
    };
    let collection = |href: &str| one(href, "<D:collection/>");
    let (calendar, event) = (home("cal") + "default/", home("cal") + "default/1.ics");
    let inside = match (method, path) {
        ("GET", path) if path == event => return Some(http(EVENT.len(), EVENT)),
        ("REPORT", path) if path == calendar => one(&event, ""),
        ("PROPFIND", path) if path == home("cal") => collection(path) + &collection(&calendar),
        ("PROPFIND", path) if path == home("card") => collection(path),
        _ => return None,
    };
    let all = format!("<D:multistatus xmlns:D=\"DAV:\">{inside}</D:multistatus>");
    let said = http(all.len(), all.as_bytes());
    Some([b"HTTP/1.1 207".as_slice(), &said[12..]].concat())
}

/// The host's own calls go to the fake; a mailbox's are answered here.
pub(super) async fn answer(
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
    if let Some(said) = dav(&text, user) {
        return line.write_all(&said).await.ok();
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

pub(super) type Plain = fn(IpAddr, u16) -> std::future::Ready<Result<()>>;

pub(super) struct Exports {
    pub(super) m: Mail,
    pub(super) shelf: Arc<Shelf>,
    pub(super) gates: Arc<ProjectWriteGates>,
    pub(super) storage: Arc<ObjectStoreService>,
    pub(super) exporter: Arc<Exporter<Post<Plain>>>,
}

/// `jo` of the shop has three letters, and the shop a bucket; the blog has one of its own.
pub(super) async fn exports() -> Exports {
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

pub(super) fn exporter(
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

pub(super) async fn eventually(what: &str, is: impl AsyncFn() -> bool) {
    for _ in 0..20_000 {
        if is().await {
            return;
        }
        sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("never: {what}");
}

impl Exports {
    pub(super) fn request(&self, project: &str, name: &str, bucket: &str) -> ExportRequest {
        let m = self.m.r.row(project, name);
        ExportRequest {
            project_id: project.into(),
            tenant_id: if project == "shop" { "t1" } else { "t2" }.into(),
            mailbox_id: m.id,
            address: m.address,
            bucket: bucket.into(),
        }
    }

    pub(super) async fn begin(&self, name: &str) -> MailboxExport {
        let what = self.request("shop", name, BUCKET);
        match self.exporter.clone().begin(what).await {
            Ok(e) => e,
            Err(ExportNotBegun::Refused(r)) => panic!("{r:?}"),
            Err(_) => panic!("not begun"),
        }
    }

    pub(super) fn odd(&self, letter: usize, how: Gives) {
        *self.shelf.odd.lock().unwrap() = Some((letter, how));
    }

    /// An export that has got half of the second letter.
    pub(super) async fn in_the_middle(&self) -> MailboxExport {
        self.odd(1, Gives::Half);
        let e = self.begin("jo").await;
        self.held().await;
        e
    }

    pub(super) async fn held(&self) {
        let held = async || self.shelf.held.load(Ordering::SeqCst) == 1;
        eventually("half a letter", held).await;
    }

    pub(super) fn row(&self, e: &MailboxExport) -> MailboxExport {
        let row = self.m.r.store.mailbox_export(&e.mbx_id, &e.mailbox_id);
        row.unwrap().unwrap()
    }

    pub(super) async fn ended(&self, e: &MailboxExport) -> MailboxExport {
        eventually("an end", async || !self.row(e).open()).await;
        self.row(e)
    }

    pub(super) async fn store(&self) -> Arc<ObjectStore> {
        self.storage.store_of("shop").await
    }

    /// Neither an object nor an upload, and no password but those that are somebody's.
    pub(super) async fn nothing_is_left(&self) {
        let store = self.store().await;
        let uploads = store.list_multipart_uploads(BUCKET).await.unwrap();
        assert!(uploads.is_empty(), "{uploads:?}");
        assert_eq!(store.usage_counts().await.unwrap().1, 0, "an object");
        self.m.r.round(&self.m.r.vms()).await;
        assert_eq!(self.tags(), Vec::<String>::new());
    }

    pub(super) async fn failed(&self, e: &MailboxExport, why: &str) {
        let row = self.ended(e).await;
        assert_eq!(row.state, ExportState::Failed);
        let is = row.why.unwrap();
        assert!(is.contains(why), "{is}");
        assert!(row.ended_unix.is_some());
        self.nothing_is_left().await;
    }

    pub(super) fn tags(&self) -> Vec<String> {
        self.m.r.shop.state.lock().unwrap().tags()
    }

    pub(super) async fn archive(&self, e: &MailboxExport) -> Vec<u8> {
        let store = self.store().await;
        let (meta, body) = store.get_object(BUCKET, &e.key).await.unwrap();
        let all: Vec<_> = body.stream(0, meta.size).try_collect().await.unwrap();
        all.concat()
    }
}
