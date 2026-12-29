//! What the pass says to a mail server: management as the host, IMAP as a customer.

use base64::Engine;
use jkbase_common::mailbox::{
    APP_PASSWORD_PERMISSIONS, HOST_ACCOUNT, HTTP_PORT, IMAP_PORT, INTERNAL_DOMAIN,
};
use serde_json::{Map, Value, json};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::OnceLock;
use std::time::Duration;

pub(super) struct Mail {
    ip: String,
    secret: String,
    domain: OnceLock<String>,
}

pub(super) struct User {
    pub(super) address: String,
    pub(super) password: String,
}

/// A connection to `port` that names its client, as each must (PROXY v2).
pub(super) fn dial(ip: &str, port: u16, client: [u8; 4]) -> std::io::Result<TcpStream> {
    let to = format!("{ip}:{port}").parse().unwrap();
    let mut stream = TcpStream::connect_timeout(&to, Duration::from_secs(10))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(120)))?;
    let mut header = b"\r\n\r\n\x00\r\nQUIT\n\x21\x11\x00\x0c".to_vec();
    header.extend(client);
    header.extend([203, 0, 113, 1]);
    header.extend(50000u16.to_be_bytes());
    header.extend(993u16.to_be_bytes());
    stream.write_all(&header)?;
    Ok(stream)
}

impl Mail {
    pub(super) fn new(ip: &str, secret: &str) -> Self {
        Self {
            ip: ip.into(),
            secret: secret.into(),
            domain: OnceLock::new(),
        }
    }

    fn manage(&self, method: &str, arguments: Value) -> Value {
        let body = json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:stalwart:jmap"],
            "methodCalls": [[method, arguments, "0"]],
        })
        .to_string();
        let login = format!("{HOST_ACCOUNT}@{INTERNAL_DOMAIN}:{}", self.secret);
        let login = base64::engine::general_purpose::STANDARD.encode(login);
        let mut stream = dial(&self.ip, HTTP_PORT, [172, 16, 0, 1]).unwrap();
        // 1.0: the answer comes in one piece and ends with the connection.
        write!(
            stream,
            "POST /jmap/ HTTP/1.0\r\nhost: onbox.example\r\nauthorization: Basic {login}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (_, json) = answer.split_once("\r\n\r\n").expect(method);
        let json: Value = serde_json::from_str(json).unwrap_or_else(|_| panic!("{answer}"));
        json["methodResponses"][0][1].clone()
    }

    /// Whether it takes the host's secret.
    pub(super) fn is_the_hosts(&self) -> bool {
        self.manage("x:Domain/query", json!({}))["ids"].is_array()
    }

    /// The id of shop.example, which the host has made already if it made a mailbox there.
    fn domain(&self) -> String {
        let named = json!({"filter": {"name": "shop.example"}, "position": 0});
        let there = self.manage("x:Domain/query", named);
        let ids = there["ids"].as_array();
        if let Some(id) = ids.unwrap_or_else(|| panic!("{there}")).first() {
            return id.as_str().unwrap_or_else(|| panic!("{there}")).into();
        }
        let domain = json!({"name": "shop.example", "dkimManagement": {"@type": "Manual"}});
        let made = self.manage("x:Domain/set", json!({"create": {"d": domain}}));
        let id = made["created"]["d"]["id"].as_str();
        id.unwrap_or_else(|| panic!("no domain: {made}")).into()
    }

    /// A mailbox without a quota of its own, and an app password for it.
    pub(super) fn make_mailbox(&self, name: &str) -> User {
        let domain = self.domain.get_or_init(|| self.domain());
        let account = json!({"@type": "User", "name": name, "domainId": domain, "credentials": {}});
        let made = self.manage("x:Account/set", json!({"create": {"a": account}}));
        let account = made["created"]["a"]["id"].as_str();
        let account = account.unwrap_or_else(|| panic!("no account: {made}"));
        let permissions: Map<String, Value> = APP_PASSWORD_PERMISSIONS
            .iter()
            .map(|p| (p.to_string(), true.into()))
            .collect();
        let password = json!({
            "description": "phone",
            "permissions": {"@type": "Replace", "permissions": permissions},
        });
        let made = self.manage(
            "x:AppPassword/set",
            json!({"accountId": account, "create": {"p": password}}),
        );
        let password = made["created"]["p"]["secret"].as_str();
        User {
            address: format!("{name}@shop.example"),
            password: password
                .unwrap_or_else(|| panic!("no app password: {made}"))
                .into(),
        }
    }

    /// A new event or contact at `path`, as a phone puts it there.
    pub(super) fn put(&self, user: &User, path: &str, kind: &str, text: &str) {
        let login = format!("{}:{}", user.address, user.password);
        let login = base64::engine::general_purpose::STANDARD.encode(login);
        let mut stream = dial(&self.ip, HTTP_PORT, [198, 51, 100, 7]).unwrap();
        write!(
            stream,
            "PUT {path} HTTP/1.0\r\nhost: onbox.example\r\nauthorization: Basic {login}\r\n\
             content-type: {kind}\r\ncontent-length: {}\r\n\r\n{text}",
            text.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert_eq!(answer.split(' ').nth(1), Some("201"), "{answer}");
    }

    /// The tags of the app passwords `account` has.
    pub(super) fn passwords(&self, account: &str) -> Vec<String> {
        let what = json!({"accountId": account, "ids": null, "properties": ["description"]});
        let all = self.manage("x:AppPassword/get", what);
        let all = all["list"].as_array().expect("a list").iter();
        all.map(|p| p["description"].as_str().unwrap().into())
            .collect()
    }

    /// `Err` with what it said.
    pub(super) fn signs_in(&self, user: &User) -> Result<(), String> {
        let stream = dial(&self.ip, IMAP_PORT, [198, 51, 100, 7]).unwrap();
        Imap::signs_in(stream, user).map(drop)
    }

    pub(super) fn imap(&self, user: &User) -> Imap {
        Imap::login(dial(&self.ip, IMAP_PORT, [198, 51, 100, 7]).unwrap(), user)
    }

    /// A session with the inbox open, waiting for news.
    pub(super) fn idle(&self, user: &User) -> Imap {
        let mut imap = self.imap(user);
        imap.say("SELECT INBOX").unwrap();
        imap.0.get_mut().write_all(b"a IDLE\r\n").unwrap();
        imap.line().unwrap();
        imap
    }

    pub(super) fn count(&self, user: &User) -> usize {
        self.imap(user).count()
    }

    pub(super) fn append(&self, user: &User, n: u64, size: usize) -> Result<(), String> {
        self.imap(user).append(n, size)
    }
}

pub(super) struct Imap<S: Read + Write = TcpStream>(BufReader<S>);

impl<S: Read + Write> Imap<S> {
    /// On a connection that hasn't said anything yet.
    pub(super) fn login(stream: S, user: &User) -> Self {
        Self::signs_in(stream, user).unwrap()
    }

    /// `Err` with the greeting, if it is no welcome, or with the answer to the password.
    pub(super) fn signs_in(stream: S, user: &User) -> Result<Self, String> {
        let mut imap = Self(BufReader::new(stream));
        let greeting = imap.line()?;
        if !greeting.starts_with("* OK") {
            return Err(greeting);
        }
        let login = format!("LOGIN {} {}", user.address, user.password);
        let said = imap.say(&login);
        said.map_err(|said| said.lines().last().unwrap_or_default().to_string())?;
        Ok(imap)
    }

    /// Returns when the other side has ended it.
    pub(super) fn ends(&mut self) {
        while self.line().is_ok() {}
    }

    pub(super) fn count(&mut self) -> usize {
        self.count_in("INBOX")
    }

    pub(super) fn count_in(&mut self, folder: &str) -> usize {
        let said = self.say(&format!("STATUS {folder} (MESSAGES)")).unwrap();
        let (_, n) = said.split_once("MESSAGES ").expect("a count");
        n.split(')').next().unwrap().trim().parse().unwrap()
    }

    pub(super) fn select_in(&mut self, folder: &str) {
        self.say(&format!("SELECT {folder}")).unwrap();
    }

    /// So that letters can be [read](Self::read).
    pub(super) fn select(&mut self) {
        self.select_in("INBOX");
    }

    /// The whole of the `nth` letter in the inbox.
    pub(super) fn read(&mut self, nth: usize) -> Result<String, String> {
        let said = self.say(&format!("FETCH {nth} BODY.PEEK[]"))?;
        let (_, text) = said.split_once("}\r\n").expect("a literal");
        let (text, _) = text.rsplit_once(")\r\n").expect("its end");
        Ok(text.into())
    }

    pub(super) fn append(&mut self, n: u64, size: usize) -> Result<(), String> {
        self.append_all([(n, size)])
    }

    /// In one command: the mail server limits how many a minute an account may give.
    pub(super) fn append_all(
        &mut self,
        letters: impl IntoIterator<Item = (u64, usize)>,
    ) -> Result<(), String> {
        self.append_texts(letters.into_iter().map(|(n, size)| letter(n, size)))
    }

    pub(super) fn append_texts(
        &mut self,
        letters: impl IntoIterator<Item = String>,
    ) -> Result<(), String> {
        let mut command = String::from("APPEND INBOX");
        for text in letters {
            command += &format!(" {{{}+}}\r\n{text}", text.len());
        }
        self.say(&command).map(drop)
    }

    /// How many letters of the selected folder have this word in their text.
    pub(super) fn search(&mut self, word: &str) -> Result<usize, String> {
        let said = self.say(&format!("SEARCH BODY {word}"))?;
        let hits = said.lines().find_map(|l| l.strip_prefix("* SEARCH"));
        Ok(hits.unwrap_or_default().split_whitespace().count())
    }

    /// Deletes all letters of the selected folder.
    pub(super) fn empty(&mut self) -> Result<(), String> {
        self.say("STORE 1:* +FLAGS.SILENT (\\Deleted)")?;
        self.say("EXPUNGE").map(drop)
    }

    /// Deletes the `nth` letter of the selected folder.
    pub(super) fn delete(&mut self, nth: usize) -> Result<(), String> {
        self.say(&format!("STORE {nth} +FLAGS.SILENT (\\Deleted)"))?;
        self.say("EXPUNGE").map(drop)
    }

    fn line(&mut self) -> Result<String, String> {
        let mut line = String::new();
        match self.0.read_line(&mut line) {
            Ok(n) if n > 0 => Ok(line),
            other => Err(format!("the connection ended: {other:?}")),
        }
    }

    /// Everything up to the end of the answer; `Err` unless that is OK.
    pub(super) fn say(&mut self, command: &str) -> Result<String, String> {
        write!(self.0.get_mut(), "a {command}\r\n").map_err(|e| e.to_string())?;
        let mut said = String::new();
        loop {
            let line = self.line()?;
            said += &line;
            if line.starts_with("a OK") {
                return Ok(said);
            }
            if line.starts_with("a ") {
                return Err(said);
            }
        }
    }
}

impl Imap {
    /// All but the last byte of `text`, to be stored, and what the server [says](Self::hears) to it.
    pub(super) fn begin_append(&mut self, text: &str, soon: Duration) -> Option<String> {
        let command = format!("a APPEND INBOX {{{}+}}\r\n", text.len());
        let stream = self.0.get_mut();
        stream.write_all(command.as_bytes()).unwrap();
        // One that was refused may be closed, and then its answer is still there to read.
        let _ = stream.write_all(&text.as_bytes()[..text.len() - 1]);
        self.hears(soon)
    }

    /// What the server says within `soon`, and if it has ended the connection, that. `None`: the
    /// connection is open and silent.
    pub(super) fn hears(&mut self, soon: Duration) -> Option<String> {
        let wait = |stream: &mut TcpStream, most| stream.set_read_timeout(Some(most)).unwrap();
        wait(self.0.get_mut(), soon);
        let mut line = String::new();
        let read = self.0.read_line(&mut line);
        wait(self.0.get_mut(), Duration::from_secs(120));
        match read {
            Ok(0) => Some("the connection ended".into()),
            Ok(_) => Some(line),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
            Err(e) => Some(format!("the connection ended: {e}")),
        }
    }
}

/// Letter `n`, of `size` bytes nothing can compress or share with another's.
pub(super) fn letter(n: u64, size: usize) -> String {
    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut text = format!("From: a@shop.example\r\nSubject: {n}\r\n\r\n");
    while text.len() < size {
        for _ in 0..5 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            text += &base64::engine::general_purpose::STANDARD_NO_PAD.encode(x.to_le_bytes());
        }
        text += "\r\n";
    }
    text
}
