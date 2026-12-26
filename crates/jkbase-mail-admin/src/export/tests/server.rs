//! A mail server as far as an export goes, which does what a test says at any request.

use super::super::*;
use super::dav_server::Group;
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

pub const ACCOUNT: &str = "acc1";

#[derive(Clone)]
pub struct Letter {
    pub id: String,
    pub blob: String,
    pub folders: Vec<&'static str>,
    pub text: Vec<u8>,
}

/// Folders by id, name and parent; letters in the order they came.
#[derive(Clone, Default)]
pub struct Mailbox {
    pub folders: Vec<(&'static str, String, Option<&'static str>)>,
    pub letters: Vec<Letter>,
    pub calendars: Vec<Group>,
    pub contacts: Vec<Group>,
}

impl Mailbox {
    /// An inbox with so many letters, each with a text of its own.
    pub fn of(letters: usize) -> Self {
        let letter = |n: usize| Letter {
            id: format!("e{n}"),
            blob: format!("blob{n}"),
            folders: vec!["in"],
            text: format!("Subject: letter {n}\r\n\r\n").into_bytes(),
        };
        Self {
            folders: vec![("in", "Inbox".into(), None)],
            letters: (0..letters).map(letter).collect(),
            ..Self::default()
        }
    }

    pub fn lose(&mut self, id: &str) {
        self.letters.retain(|l| l.id != id);
    }

    fn call(&self, method: &str, arguments: &Value) -> Value {
        assert_eq!(arguments["accountId"], ACCOUNT);
        let asked = |id: &str| {
            let ids = arguments["ids"].as_array().unwrap();
            ids.iter().any(|i| i == id)
        };
        // As the real one: an object has what was asked for, and no more.
        let shown = |mut object: Value| {
            let names = arguments["properties"].as_array().unwrap();
            let fields = object.as_object_mut().unwrap();
            fields.retain(|name, _| names.iter().any(|n| n == name));
            object
        };
        match method {
            "Mailbox/query" => {
                let from = arguments["position"].as_u64().unwrap() as usize;
                let ids: Vec<_> = self.folders.iter().skip(from).map(|f| f.0).collect();
                json!({ "ids": ids })
            }
            "Mailbox/get" => {
                let list = self.folders.iter().filter(|f| asked(f.0));
                let list = list.map(|(id, name, parent)| {
                    let role = (*id == "in").then_some("inbox");
                    shown(json!({"id": id, "name": name, "parentId": parent, "role": role}))
                });
                json!({"list": list.collect::<Vec<_>>()})
            }
            "Email/query" => {
                let order = json!([{"property": "receivedAt", "isAscending": true}]);
                assert_eq!(arguments["sort"], order);
                let from = match arguments["anchor"].as_str() {
                    None => 0,
                    Some(anchor) => match self.letters.iter().position(|l| l.id == anchor) {
                        Some(at) => at + arguments["anchorOffset"].as_u64().unwrap() as usize,
                        None => return json!({"error": "anchorNotFound"}),
                    },
                };
                let most = arguments["limit"].as_u64().unwrap() as usize;
                let ids = self.letters.iter().skip(from).take(most);
                json!({"ids": ids.map(|l| &l.id).collect::<Vec<_>>()})
            }
            "Email/get" => {
                let list = self.letters.iter().filter(|l| asked(&l.id)).map(|l| {
                    let is_in = l.folders.iter().map(|f| (*f, true));
                    let folders: BTreeMap<_, _> = is_in.chain([("not in", false)]).collect();
                    shown(json!({"id": l.id, "blobId": l.blob, "size": l.text.len(),
                        "mailboxIds": folders, "keywords": {"$seen": true, "$draft": false},
                        "receivedAt": "2026-12-26T10:00:00Z"}))
                });
                json!({"list": list.collect::<Vec<_>>()})
            }
            other => panic!("an export asked for {other}"),
        }
    }
}

/// What comes back for one request.
pub enum Reply {
    /// The arguments of an answer in order.
    Said(Value),
    /// These bytes, and the end.
    Raw(Vec<u8>),
    /// These bytes, and then nothing, for ever.
    Hang(Vec<u8>),
    /// These bytes, and then a byte every so often, for ever.
    Drip(Vec<u8>, Duration),
    /// These bytes, and then a chunk of a body, over and over.
    Endless(Vec<u8>),
}

pub fn head(length: usize) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n").into_bytes()
}

pub fn status(code: u16) -> Reply {
    Reply::Raw(format!("HTTP/1.1 {code} No\r\ncontent-length: 0\r\n\r\n").into_bytes())
}

/// Method and arguments of a call; `download` and the blob; a WebDAV method and the path, for `REPORT`
/// with the token.
type Twist = dyn FnMut(&str, &Value, &mut Mailbox) -> Option<Reply> + Send;

pub struct Vm {
    pub mailbox: Mutex<Mailbox>,
    twist: Mutex<Box<Twist>>,
    /// Every request, as the twist gets it.
    pub asked: Mutex<Vec<(String, Value)>>,
    /// Connections that aren't closed.
    pub open: AtomicUsize,
}

impl Vm {
    pub fn plain(mailbox: Mailbox) -> &'static Self {
        Self::new(mailbox, |_, _, _| None)
    }

    pub fn new(
        mailbox: Mailbox,
        twist: impl FnMut(&str, &Value, &mut Mailbox) -> Option<Reply> + Send + 'static,
    ) -> &'static Self {
        Box::leak(Box::new(Self {
            mailbox: Mutex::new(mailbox),
            twist: Mutex::new(Box::new(twist)),
            asked: Mutex::new(Vec::new()),
            open: AtomicUsize::new(0),
        }))
    }

    /// Into this account of it.
    pub fn reader_of(&'static self, account: &str) -> Reader<Way> {
        let password = NewPassword::for_test("export-password-1");
        Reader::new(Way(self), "alice@example.com", account, &password)
    }

    pub fn reader(&'static self) -> Reader<Way> {
        self.reader_of(ACCOUNT)
    }

    pub fn times(&self, method: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|(m, _)| m == method).count()
    }

    fn reply(&self, method: &str, arguments: &Value) -> Reply {
        let mut mailbox = self.mailbox.lock().unwrap();
        let own = (method.to_string(), arguments.clone());
        self.asked.lock().unwrap().push(own);
        let twisted = (self.twist.lock().unwrap())(method, arguments, &mut mailbox);
        twisted.unwrap_or_else(|| {
            if ["PROPFIND", "REPORT", "GET"].contains(&method) {
                return mailbox.dav(method, arguments);
            }
            if method != "download" {
                return Reply::Said(mailbox.call(method, arguments));
            }
            match mailbox.letters.iter().find(|l| arguments == &l.blob) {
                Some(l) => Reply::Raw([head(l.text.len()), l.text.clone()].concat()),
                None => status(404),
            }
        })
    }

    /// `None` once the other end is gone.
    async fn serve(&self, stream: &mut DuplexStream) -> Option<()> {
        let mut proxy = [0; 28];
        stream.read_exact(&mut proxy).await.ok()?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.ok()?);
        }
        let head = String::from_utf8(head).unwrap();
        // alice@example.com:export-password-1
        let login = "Basic YWxpY2VAZXhhbXBsZS5jb206ZXhwb3J0LXBhc3N3b3JkLTE=";
        assert!(head.contains(login), "{head}");
        let (method, arguments) = match head.strip_prefix("GET /jmap/download/acc1/") {
            Some(rest) => {
                let blob = rest.split_once("/l HTTP/1.1").unwrap().0;
                ("download".to_string(), json!(blob))
            }
            None if !head.starts_with("POST ") => {
                let mut words = head.split(' ');
                let (method, path) = (words.next().unwrap(), words.next().unwrap());
                let length = head.split("content-length: ").nth(1);
                let length = length.map_or(0, |l| l.lines().next().unwrap().parse().unwrap());
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.ok()?;
                let arguments = super::dav_server::arguments(method, path, &head, &body);
                (method.to_string(), arguments)
            }
            None => {
                assert!(head.starts_with("POST /jmap/ "), "{head}");
                let length = head.split("content-length: ").nth(1).unwrap();
                let mut body = vec![0; length.lines().next().unwrap().parse().unwrap()];
                stream.read_exact(&mut body).await.ok()?;
                let mut body: Value = serde_json::from_slice(&body).unwrap();
                let mut call = body["methodCalls"][0].take();
                (call[0].as_str().unwrap().into(), call[1].take())
            }
        };
        match self.reply(&method, &arguments) {
            Reply::Said(answer) => {
                let (method, answer) = match answer["error"].as_str() {
                    Some(why) => ("error", json!({ "type": why })),
                    None => (method.as_str(), answer),
                };
                let answer = json!({"methodResponses": [[method, answer, "0"]]}).to_string();
                let all = [self::head(answer.len()), answer.into_bytes()].concat();
                stream.write_all(&all).await.ok()
            }
            Reply::Raw(bytes) => stream.write_all(&bytes).await.ok(),
            Reply::Hang(bytes) => {
                stream.write_all(&bytes).await.ok()?;
                stream.read_u8().await.ok().map(drop)
            }
            Reply::Drip(bytes, every) => {
                stream.write_all(&bytes).await.ok()?;
                loop {
                    tokio::time::sleep(every).await;
                    stream.write_all(b"x").await.ok()?;
                }
            }
            Reply::Endless(bytes) => {
                stream.write_all(&bytes).await.ok()?;
                loop {
                    stream.write_all(b"4\r\nmore\r\n").await.ok()?;
                }
            }
        }
    }
}

/// The way to it.
pub struct Way(&'static Vm);

impl Dial for Way {
    type Stream = DuplexStream;
    async fn dial(&self) -> anyhow::Result<DuplexStream> {
        let vm = self.0;
        let (ours, mut theirs) = tokio::io::duplex(4096);
        vm.open.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            vm.serve(&mut theirs).await;
            vm.open.fetch_sub(1, Ordering::SeqCst);
        });
        Ok(ours)
    }
}
