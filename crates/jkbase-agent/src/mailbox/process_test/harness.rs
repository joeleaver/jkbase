//! Starts the real program as the agent does, and talks to it as the host, a customer's program or
//! another tenant's VM would.

use crate::container_supervisor::ServerManifest;
use crate::mailbox::first_boot;
use crate::mailbox::jmap::Client;
use crate::mailbox::{Paths, Run, manifest};
use anyhow::Result;
use base64::Engine;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{HeaderMap, Request, StatusCode};
use hyper_util::rt::TokioIo;
use jkbase_common::mailbox::*;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpSocket, TcpStream};
use tokio::process::{Child, Command};

/// The host's end of the bridge, the mail VM, and somebody else's VM.
pub const HOST: &str = "172.16.0.1";
pub const VM: &str = "172.16.0.2";
pub const STRANGER: &str = "172.16.0.3";
/// Where a mail program connects from: the host passes its connection on and says so.
pub const CLIENT: &str = "198.51.100.7";

/// A letter may have to wait until those before it are stored.
pub const WAIT: Duration = Duration::from_secs(45);

/// The CPU this thread is on, alone. The mail VM has one, and how many threads the program starts and
/// how much memory it keeps for them follow from that.
fn one_cpu() -> std::io::Result<libc::cpu_set_t> {
    // SAFETY: a plain syscall, and a set for which zeros are valid.
    unsafe {
        let cpu = libc::sched_getcpu();
        if cpu < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut one: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu as usize, &mut one);
        Ok(one)
    }
}

pub struct Mail {
    dir: tempfile::TempDir,
    pub(super) paths: Paths,
    pub facts: MailboxFacts,
    child: Option<Child>,
    /// How often the program was started.
    pub launches: Cell<usize>,
}

#[derive(Clone)]
pub struct Mailbox {
    pub address: String,
    pub account_id: String,
    /// An app password, as the customer's API makes them.
    pub password: String,
}

impl Mailbox {
    pub fn login(&self) -> (&str, &str) {
        (&self.address, &self.password)
    }
}

/// Every kind whose objects say how the server behaves. The rest is customers' data.
const KINDS: &[&str] = &[
    "x:AcmeProvider",
    "x:AllowedIp",
    "x:Application",
    "x:Asn",
    "x:Authentication",
    "x:BlobStore",
    "x:BlockedIp",
    "x:Cache",
    "x:CalendarAlarm",
    "x:CalendarScheduling",
    "x:Certificate",
    "x:DataRetention",
    "x:Directory",
    "x:DkimReportSettings",
    "x:DmarcReportSettings",
    "x:DnsResolver",
    "x:DnsServer",
    "x:Email",
    "x:EventTracingLevel",
    "x:FileStorage",
    "x:Http",
    "x:HttpForm",
    "x:HttpLookup",
    "x:Imap",
    "x:Jmap",
    "x:MtaConnectionStrategy",
    "x:MtaDeliverySchedule",
    "x:MtaExtensions",
    "x:MtaHook",
    "x:MtaInboundSession",
    "x:MtaInboundThrottle",
    "x:MtaMilter",
    "x:MtaOutboundStrategy",
    "x:MtaOutboundThrottle",
    "x:MtaQueueQuota",
    "x:MtaRoute",
    "x:MtaStageAuth",
    "x:MtaStageConnect",
    "x:MtaStageData",
    "x:MtaStageEhlo",
    "x:MtaStageMail",
    "x:MtaStageRcpt",
    "x:MtaTlsStrategy",
    "x:MtaVirtualQueue",
    "x:NetworkListener",
    "x:OAuthClient",
    "x:ReportSettings",
    "x:Role",
    "x:Search",
    "x:Security",
    "x:SenderAuth",
    "x:Sharing",
    "x:SieveSystemInterpreter",
    "x:SieveSystemScript",
    "x:SieveUserInterpreter",
    "x:SpamDnsblServer",
    "x:SpamDnsblSettings",
    "x:SpamSettings",
    "x:SpfReportSettings",
    "x:SystemSettings",
    "x:TlsReportSettings",
    "x:Tracer",
    "x:WebDav",
    "x:WebHook",
];

impl Drop for Mail {
    /// A failed test says what the program said. And the program is gone before its folder is, or
    /// it would write into what is being deleted.
    fn drop(&mut self) {
        if std::thread::panicking() {
            println!("--- the program's log\n{}", self.log());
        }
        let Some(child) = &mut self.child else { return };
        let _ = child.start_kill();
        let until = std::time::Instant::now() + WAIT;
        while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Mail {
    pub fn new() -> Self {
        let layer = std::env::var_os("STALWART_LAYER").expect("STALWART_LAYER: a layer's files");
        let layer = PathBuf::from(layer);
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("layer");
        let data = dir.path().join("data");
        std::fs::create_dir_all(copy.join("etc")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::os::unix::fs::symlink(layer.join("bin"), copy.join("bin")).unwrap();
        for file in ["settings.json", "build.json", "etc/spam-rules.json.gz"] {
            std::fs::copy(layer.join(file), copy.join(file)).unwrap();
        }
        // The one file with the VM's own path in it.
        let config = std::fs::read_to_string(layer.join("etc/config.json")).unwrap();
        let mut config: Value = serde_json::from_str(&config).unwrap();
        let in_vm = config["path"].as_str().unwrap();
        let store = in_vm.strip_prefix("/data/").expect("the store is on /data");
        config["path"] = data.join(store).to_str().unwrap().into();
        std::fs::write(copy.join("etc/config.json"), config.to_string()).unwrap();
        Self {
            paths: Paths {
                layer: copy.to_str().unwrap().into(),
                data: data.to_str().unwrap().into(),
                layer_seen: copy,
                state_dir: dir.path().join("state"),
            },
            facts: MailboxFacts {
                hostname: "mail.example.test".into(),
                source_url: "https://source.example.test/stalwart/abc123".into(),
                admin_secret: "first-secret-of-the-host-0123456789".into(),
                restored_at: None,
                hold_queue: false,
            },
            dir,
            child: None,
            launches: Cell::new(0),
        }
    }

    pub fn launch(&self, m: &ServerManifest) -> Result<Child> {
        self.launches.set(self.launches.get() + 1);
        let to = |stream: &str| {
            std::fs::File::options()
                .create(true)
                .append(true)
                .open(self.dir.path().join(stream))
        };
        let mut program = Command::new(&m.cmd[0]);
        program
            .args(&m.cmd[1..])
            .env_clear()
            .envs(&m.env)
            .stdin(Stdio::null())
            .stdout(to("stdout")?)
            .stderr(to("stderr")?)
            .kill_on_drop(true);
        let cpu = one_cpu()?;
        // SAFETY: one plain syscall between fork and exec, on a set made before.
        unsafe {
            program.pre_exec(
                move || match libc::sched_setaffinity(0, size_of_val(&cpu), &cpu) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                },
            );
        }
        Ok(program.spawn()?)
    }

    pub async fn prepare(&self) -> Result<()> {
        first_boot::prepare(&self.facts, &self.paths, |m| async move { self.launch(&m) }).await
    }

    /// Everything the program has printed.
    pub fn log(&self) -> String {
        self.printed("stdout") + &self.printed("stderr")
    }

    /// What of it went to this stream.
    pub fn printed(&self, stream: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(stream)).unwrap_or_default()
    }

    pub async fn serve(&mut self) {
        let m = manifest(&Run::Serve, &self.facts, &self.paths);
        self.start(m, IMAP_PORT).await;
    }

    pub async fn start(&mut self, m: ServerManifest, port: u16) {
        assert!(self.child.is_none(), "one at a time");
        let mut child = self.launch(&m).unwrap();
        let up = async {
            while TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_err()
            {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("ended at start: {status}\n{}", self.log());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(WAIT, up).await.expect("listening");
        self.child = Some(child);
    }

    /// The process that serves.
    pub fn pid(&self) -> u32 {
        self.child.as_ref().and_then(Child::id).expect("running")
    }

    pub async fn stop(&mut self) {
        let mut child = self.child.take().expect("running");
        first_boot::stop(&mut child).await.unwrap();
    }

    /// Ends it as a crash does.
    pub async fn kill(&mut self) {
        self.child.take().expect("running").kill().await.unwrap();
    }

    /// Where it keeps all it has.
    pub fn data(&self) -> &std::path::Path {
        std::path::Path::new(&self.paths.data)
    }

    /// All settings as the program has them, read as a recovery administrator.
    pub async fn dump(&mut self) -> BTreeMap<String, Value> {
        self.dump_as("dump-0123456789-0123456789").await
    }

    /// The same, with this password for the recovery administrator.
    pub async fn dump_as(&mut self, password: &str) -> BTreeMap<String, Value> {
        let run = Run::Recovery {
            admin_password: password.into(),
        };
        self.start(manifest(&run, &self.facts, &self.paths), HTTP_PORT)
            .await;
        let addr = (Ipv4Addr::LOCALHOST, HTTP_PORT).into();
        let client = Client::new(addr, first_boot::RECOVERY_ADMIN, password);
        let mut out = BTreeMap::new();
        for kind in KINDS.iter().chain(&["x:SpamRule"]) {
            let mut list = client.list(kind).await.unwrap();
            list.sort_by_key(|o| o["id"].as_str().map(str::to_string));
            out.insert(kind.to_string(), list.into());
        }
        self.stop().await;
        out
    }

    /// Until the server has the layer's spam rules, which it loads in the background.
    pub async fn wait_for_rules(&mut self, rules: usize) {
        for _ in 0..20 {
            let dump = self.dump().await;
            if dump["x:SpamRule"].as_array().unwrap().len() >= rules {
                return;
            }
            self.serve().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.stop().await;
        }
        panic!("no spam rules\n{}", self.log());
    }

    /// A management call as the host makes it.
    pub async fn manage(&self, method: &str, arguments: Value) -> Value {
        let login = self.host_login();
        let (status, answer) = jmap(HOST, Some((&login.0, &login.1)), method, arguments).await;
        assert_eq!(status, StatusCode::OK, "{method}: {answer}");
        let result = &answer["methodResponses"][0];
        assert_eq!(result[0], method, "{answer}");
        for refused in ["notCreated", "notUpdated", "notDestroyed"] {
            let refused = result[1][refused].as_object();
            assert!(refused.is_none_or(|r| r.is_empty()), "{method}: {answer}");
        }
        result[1].clone()
    }

    pub fn host_login(&self) -> (String, String) {
        (
            format!("{HOST_ACCOUNT}@{INTERNAL_DOMAIN}"),
            self.facts.admin_secret.clone(),
        )
    }

    /// A mailbox and an app password for it, made as the host's API will.
    pub async fn make_mailbox(&self, name: &str, domain: &str) -> Mailbox {
        let found = self
            .manage("x:Domain/query", json!({"filter": {"name": domain}}))
            .await;
        let domain_id = match found["ids"][0].as_str() {
            Some(id) => id.to_string(),
            None => {
                let new = json!({"name": domain, "dkimManagement": {"@type": "Manual"}});
                let made = self
                    .manage("x:Domain/set", json!({"create": {"d": new}}))
                    .await;
                made["created"]["d"]["id"].as_str().unwrap().to_string()
            }
        };
        let account = json!({
            "@type": "User",
            "name": name,
            "domainId": domain_id,
            "credentials": {},
            "quotas": {"maxDiskQuota": 10 << 20},
        });
        let made = self
            .manage("x:Account/set", json!({"create": {"a": account}}))
            .await;
        let account_id = made["created"]["a"]["id"].as_str().unwrap().to_string();
        Mailbox {
            address: format!("{name}@{domain}"),
            password: self.app_password(&account_id).await,
            account_id,
        }
    }

    /// Waits until `user` has a letter with this text in it.
    pub async fn brings(&self, user: &Mailbox, text: &str) {
        let mut has = Vec::new();
        for _ in 0..120 {
            has = letters(user).await;
            if has.iter().any(|l| l.contains(text)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("no {text:?}: {has:?}");
    }

    /// An app password for an account, made as the host's API will.
    pub async fn app_password(&self, account_id: &str) -> String {
        let permissions: serde_json::Map<String, Value> = APP_PASSWORD_PERMISSIONS
            .iter()
            .map(|p| (p.to_string(), true.into()))
            .collect();
        let password = json!({
            "description": "phone",
            "permissions": {"@type": "Replace", "permissions": permissions},
        });
        let made = self
            .manage(
                "x:AppPassword/set",
                json!({"accountId": account_id, "create": {"p": password}}),
            )
            .await;
        made["created"]["p"]["secret"].as_str().unwrap().into()
    }
}

/// All letters of `user`, each as the program tells it. The spam rules are loaded in the
/// background, so in which of the two folders one is depends on when it came.
pub async fn letters(user: &Mailbox) -> Vec<String> {
    let mut out = letters_in(user, INBOX).await;
    out.extend(letters_in(user, JUNK).await);
    out
}

pub const INBOX: &str = "INBOX";
pub const JUNK: &str = "\"Junk Mail\"";

/// The letters in one folder.
pub async fn letters_in(user: &Mailbox, folder: &str) -> Vec<String> {
    let mut c = Line::imap_as(user).await;
    let said = c.imap(&format!("SELECT {folder}")).await;
    assert!(said.contains("a1 OK"), "{said}");
    let mut out = Vec::new();
    for n in 1.. {
        let said = c.imap(&format!("FETCH {n} BODY[]")).await;
        if !said.contains("BODY[]") {
            break;
        }
        out.push(said);
    }
    out
}

/// A connection from an address on the bridge, and nothing said yet.
pub async fn connect(from: &str, port: u16) -> std::io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::new(from.parse::<IpAddr>().unwrap(), 0))?;
    let to = SocketAddr::new(VM.parse().unwrap(), port);
    tokio::time::timeout(WAIT, socket.connect(to)).await?
}

/// A PROXY v2 header: a TCP connection from `client`.
pub fn proxy_header(client: &str) -> Vec<u8> {
    let mut header = b"\r\n\r\n\x00\r\nQUIT\n\x21".to_vec();
    match client.parse().unwrap() {
        IpAddr::V4(client) => {
            header.extend(b"\x11\x00\x0c");
            header.extend(client.octets());
            header.extend([203, 0, 113, 1]);
        }
        IpAddr::V6(client) => {
            header.extend(b"\x21\x00\x24");
            header.extend(client.octets());
            header.extend("2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
        }
    }
    header.extend(50000u16.to_be_bytes());
    header.extend(993u16.to_be_bytes());
    header
}

/// A connection by `who`, as the program gets it: the host's own and a client's both come from the
/// host, which names the one it is for; another VM's comes as it is.
async fn dial(who: &str, port: u16) -> std::io::Result<TcpStream> {
    if who == STRANGER {
        return connect(who, port).await;
    }
    let mut stream = connect(HOST, port).await?;
    stream.write_all(&proxy_header(who)).await?;
    Ok(stream)
}

pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

/// One HTTP request by `who`, with extra headers.
pub async fn http(
    who: &str,
    login: Option<(&str, &str)>,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Answer {
    let stream = dial(who, HTTP_PORT).await.unwrap();
    http_on(
        stream,
        "dav.example.test",
        login,
        method,
        path,
        headers,
        body,
    )
    .await
}

/// One request over a connection there is, as whoever it is for.
pub async fn http_on(
    stream: TcpStream,
    host: &str,
    login: Option<(&str, &str)>,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Answer {
    let exchange = async {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", host);
        if let Some((user, password)) = login {
            let basic = base64::engine::general_purpose::STANDARD;
            let basic = basic.encode(format!("{user}:{password}"));
            req = req.header("authorization", format!("Basic {basic}"));
        }
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = req.body(Full::new(Bytes::from(body.to_string()))).unwrap();
        let response = sender.send_request(req).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    };
    tokio::time::timeout(WAIT, exchange).await.expect(path)
}

/// One JMAP call; `Null` if the answer isn't JSON.
pub async fn jmap(
    who: &str,
    login: Option<(&str, &str)>,
    method: &str,
    arguments: Value,
) -> (StatusCode, Value) {
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission", "urn:stalwart:jmap"],
        "methodCalls": [[method, arguments, "0"]],
    });
    let headers = [("content-type", "application/json")];
    let answer = http(who, login, "POST", "/jmap/", &headers, &body.to_string()).await;
    let json = serde_json::from_str(&answer.body).unwrap_or(Value::Null);
    (answer.status, json)
}

/// A line-based connection (IMAP, SMTP, LMTP).
pub struct Line {
    stream: BufReader<TcpStream>,
    /// The last command, for messages.
    said: String,
}

impl Line {
    pub async fn open(who: &str, port: u16) -> Self {
        Self::on(dial(who, port).await.unwrap())
    }

    pub fn on(stream: TcpStream) -> Self {
        Self {
            stream: BufReader::new(stream),
            said: String::new(),
        }
    }

    /// One line; empty once the server has closed the connection.
    pub async fn line(&mut self) -> String {
        let mut line = String::new();
        match tokio::time::timeout(WAIT, self.stream.read_line(&mut line)).await {
            Ok(Ok(_)) => line.trim_end().to_string(),
            Ok(Err(_)) => String::new(),
            Err(_) => panic!("no answer to {:?}", self.said),
        }
    }

    /// It is open, and nothing has come since what was read last.
    pub async fn is_silent(&mut self) -> bool {
        let soon = Duration::from_millis(5);
        tokio::time::timeout(soon, self.stream.fill_buf())
            .await
            .is_err()
    }

    /// Says that nothing more comes, and gives all that the server still says until it closes.
    pub async fn hang_up(&mut self) -> String {
        let _ = self.stream.get_mut().shutdown().await;
        let mut said = Vec::new();
        let read = tokio::time::timeout(WAIT, self.stream.read_to_end(&mut said)).await;
        let _ = read.expect("it closes");
        String::from_utf8_lossy(&said).into_owned()
    }

    pub async fn send(&mut self, text: &str) {
        self.said = text.into();
        self.send_bytes(format!("{text}\r\n").as_bytes()).await;
    }

    pub async fn send_bytes(&mut self, bytes: &[u8]) {
        // A closed connection shows in the next line read.
        let _ = self.stream.write_all(bytes).await;
    }

    /// What has come, as it is; nothing once the server has closed the connection.
    pub async fn read_some(&mut self) -> Vec<u8> {
        let read = tokio::time::timeout(WAIT, self.stream.fill_buf()).await;
        let bytes = match read.expect("something comes") {
            Ok(bytes) => bytes.to_vec(),
            Err(_) => Vec::new(),
        };
        self.stream.consume(bytes.len());
        bytes
    }

    /// An SMTP command and its whole answer.
    pub async fn smtp(&mut self, command: &str) -> String {
        self.send(command).await;
        self.smtp_answer().await
    }

    pub async fn smtp_answer(&mut self) -> String {
        let mut out = String::new();
        loop {
            let line = self.line().await;
            let more = line.as_bytes().get(3) == Some(&b'-');
            out.push_str(&line);
            out.push('\n');
            if !more {
                return out;
            }
        }
    }

    /// An IMAP command and everything up to its tagged answer.
    pub async fn imap(&mut self, command: &str) -> String {
        self.send(&format!("a1 {command}")).await;
        let mut out = String::new();
        loop {
            let line = self.line().await;
            let last = line.starts_with("a1 ") || line.is_empty();
            // A literal: its bytes, then the rest of the line.
            let literal = line
                .strip_suffix('}')
                .and_then(|l| l.rsplit_once('{'))
                .and_then(|(_, n)| n.parse::<usize>().ok());
            out.push_str(&line);
            out.push('\n');
            if let Some(n) = literal {
                let mut bytes = vec![0; n];
                self.stream.read_exact(&mut bytes).await.unwrap();
                out.push_str(&String::from_utf8_lossy(&bytes));
            }
            if last {
                return out;
            }
        }
    }

    /// A submission connection signed in as `user`.
    pub async fn submission_as(user: &Mailbox) -> Self {
        let mut c = Self::open(CLIENT, SUBMISSION_PORT).await;
        c.smtp_answer().await;
        c.smtp("EHLO laptop").await;
        let said = c.smtp(&format!("AUTH PLAIN {}", plain(user))).await;
        assert!(said.starts_with("235"), "{said}");
        c
    }

    /// An IMAP connection signed in as `user`.
    pub async fn imap_as(user: &Mailbox) -> Self {
        let mut c = Self::open(CLIENT, IMAP_PORT).await;
        c.line().await;
        let (name, password) = user.login();
        let said = c.imap(&format!("LOGIN {name} {password}")).await;
        assert!(said.contains("a1 OK"), "{said}");
        c
    }
}

/// What `AUTH PLAIN` sends for a mailbox.
pub fn plain(user: &Mailbox) -> String {
    let text = format!("\0{}\0{}", user.address, user.password);
    base64::engine::general_purpose::STANDARD.encode(text)
}
