//! A mailbox read into an archive (design §8.5), from the real program.

use super::harness::*;
use super::management::*;
use hyper::StatusCode;
use hyper::body::Bytes;
use jkbase_common::mailbox::IMAP_PORT;
use jkbase_mail_admin::export::{Counts, ExportError, Limits, Reader, Sink, export};
use jkbase_mail_admin::{
    Access, EXPORT_LIFE, NewPassword, Wanted, add_export_password, add_password,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

const N: u32 = 31;
const ADDRESS: &str = "lena@g.example";
const TAG: &str = "an export's";
/// More than a page of 500, twice; and with its other calls, more than the 1000 requests a minute
/// that others may make.
const SMALL: usize = 1010;

struct Kept {
    bytes: Vec<u8>,
    /// Done once, at the first letter.
    then: Option<(Mailbox, &'static str)>,
}

impl Sink for Kept {
    async fn put(&mut self, piece: Bytes) -> anyhow::Result<()> {
        self.bytes.extend(&piece);
        if let Some((user, command)) = self.then.take() {
            let mut c = Line::imap_as(&user).await;
            for command in ["SELECT Many", command, "EXPUNGE"] {
                let said = c.imap(command).await;
                anyhow::ensure!(said.contains("a1 OK"), "{said}");
            }
        }
        Ok(())
    }
}

type Files = Vec<(String, Vec<u8>)>;

fn files(tar: &[u8]) -> Files {
    let mut out = Vec::new();
    for entry in tar::Archive::new(tar).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_str().unwrap().to_string();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
        out.push((path, bytes));
    }
    out
}

fn small(n: usize) -> Vec<u8> {
    format!("From: a@b.example\r\nSubject: small {n}\r\n\r\n{n}\r\n").into_bytes()
}

/// Letters no two programs would write the same.
fn odd() -> Vec<Vec<u8>> {
    let mut large = b"Subject: large\r\n\r\n".to_vec();
    large.extend((0..3_000_000u32).map(|n| if n % 78 == 77 { b'\n' } else { b'a' }));
    vec![
        b"Subject: bytes\r\n\r\n\xff\xfe\x80 no end of line".to_vec(),
        b"Subject: bare\n\nline ends\n.\n..\n".to_vec(),
        b"Subject: no body\r\n".to_vec(),
        large,
    ]
}

pub struct Person {
    account: String,
    ordinary: Mailbox,
    password: NewPassword,
    way: Way,
}

fn table() -> Vec<Wanted> {
    vec![wanted(N, ADDRESS, &[], Access::Open)]
}

impl Person {
    pub async fn new(mail: &Mail) -> Self {
        settle(mail, &table(), &[]).await;
        let account = account_id(mail, N).await;
        let way = Way::whole();
        let (client, id) = (way.client(mail), mailbox_id(N));
        let ordinary = add_password(&client, &id, &account, "a phone's").await;
        let password = add_export_password(&client, &id, &account, TAG).await;
        Self {
            ordinary: Mailbox {
                address: ADDRESS.into(),
                account_id: account.clone(),
                password: ordinary.unwrap().expose().into(),
            },
            password: password.unwrap(),
            account,
            way,
        }
    }

    fn login(&self) -> (&str, &str) {
        (ADDRESS, self.password.expose())
    }

    async fn read(&self, then: Option<&'static str>) -> Result<(Counts, Files), ExportError> {
        let reader = Reader::new(&self.way, ADDRESS, &self.account, &self.password);
        let limits = Limits {
            letters: 10_000,
            bytes: 100 << 20,
            time: Duration::from_secs(300),
        };
        let user = || Mailbox {
            address: ADDRESS.into(),
            account_id: self.account.clone(),
            password: self.ordinary.password.clone(),
        };
        let mut kept = Kept {
            bytes: Vec::new(),
            then: then.map(|command| (user(), command)),
        };
        let counts = export(&reader, limits, &mut kept).await?;
        Ok((counts, files(&kept.bytes)))
    }

    pub async fn everything_is_read_byte_for_byte(&self) {
        // Nothing but the folders every mailbox has.
        let (counts, _) = self.read(None).await.unwrap();
        assert_eq!(counts.letters, 0);
        assert!(counts.folders >= 5, "{counts:?}");

        let mut c = Line::imap_as(&self.ordinary).await;
        for command in ["CREATE Many", "CREATE \"Work/../a b\"", "CREATE Copies"] {
            let said = c.imap(command).await;
            assert!(said.contains("a1 OK"), "{said}");
        }
        let small: Vec<_> = (0..SMALL).map(small).collect();
        let odd = odd();
        let all = small.iter().map(|l| ("Many", l));
        for (folder, letter) in all.chain(odd.iter().map(|l| ("\"Work/../a b\"", l))) {
            let head = format!(
                "a1 APPEND {folder} (\\Seen $Mine) {{{}+}}\r\n",
                letter.len()
            );
            c.send_bytes(&[head.as_bytes(), letter, b"\r\n"].concat())
                .await;
            let said = c.line().await;
            assert!(said.starts_with("a1 OK"), "{said}");
        }
        c.imap("SELECT Many").await;
        let said = c.imap("COPY 1 Copies").await;
        assert!(said.contains("a1 OK"), "{said}");
        // And one as they come from outside, with what the program adds to it.
        let text = "From: x@y.example\r\nSubject: from outside\r\n\r\nhello\r\n";
        super::delivery::send("x@y.example", ADDRESS, text).await;
        let mut came = Vec::new();
        for _ in 0..80 {
            came = letters(&self.ordinary).await;
            if !came.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert_eq!(came.len(), 1);

        let (counts, files) = self.read(None).await.unwrap();
        let mail = files.iter().filter(|(path, _)| path.starts_with("mail/"));
        let mut mail: Vec<_> = mail.map(|(_, text)| text.clone()).collect();
        assert_eq!(counts.letters as usize, mail.len());
        let outside = |l: &Vec<u8>| String::from_utf8_lossy(l).contains("from outside");
        let at = mail.iter().position(outside).unwrap();
        let outside = String::from_utf8(mail.remove(at)).unwrap();
        assert!(
            came[0].contains(&outside),
            "{outside:?} isn't {:?}",
            came[0]
        );
        let mut put = [small, odd].concat();
        put.sort();
        mail.sort();
        assert!(put == mail, "{} put in, {} read", put.len(), mail.len());

        // Where they were, and how.
        let entries: Vec<Value> = (files.iter())
            .filter(|(path, _)| path.starts_with("flags/"))
            .flat_map(|(_, text)| serde_json::from_slice::<Vec<Value>>(text).unwrap())
            .collect();
        assert_eq!(entries.len(), counts.letters as usize);
        let marked = |e: &&Value| {
            let keywords = e["keywords"].as_array().unwrap();
            ["$seen", "$mine"]
                .iter()
                .all(|k| keywords.contains(&json!(k)))
        };
        assert_eq!(entries.iter().filter(marked).count(), put.len());
        let twice = |e: &&Value| e["folders"].as_array().unwrap().len() == 2;
        assert_eq!(entries.iter().filter(twice).count(), 1);
        let (_, folders) = files.iter().find(|(p, _)| p == "folders.json").unwrap();
        let folders: Vec<Value> = serde_json::from_slice(folders).unwrap();
        let folder = |name: &str| folders.iter().find(|f| f["name"] == name).expect(name);
        let (work, inner) = (folder("Work"), folder("a b"));
        assert!(!inner["parent"].is_null() && work["parent"].is_null());
        assert!(folders.iter().any(|f| f["role"] == "inbox"));
    }

    /// Letters go while they are read, the last of the first page among them.
    pub async fn what_changes_meanwhile_isnt_left_out(&self) {
        let gone = "STORE 400:600 +FLAGS (\\Deleted)";
        let (_, files) = self.read(Some(gone)).await.unwrap();
        let there: BTreeSet<_> = files.into_iter().map(|(_, text)| text).collect();
        let kept = (0..SMALL).filter(|n| !(399..600).contains(n)).map(small);
        for letter in kept.chain(odd()) {
            assert!(there.contains(&letter), "a letter that stayed is missing");
        }
    }

    pub async fn its_password_only_reads(&self, mail: &Mail) {
        let own = |arguments: Value| {
            let mut arguments = arguments;
            arguments["accountId"] = self.account.as_str().into();
            arguments
        };
        let query = own(json!({"limit": 1}));
        let (_, found) = jmap(HOST, Some(self.login()), "Email/query", query.clone()).await;
        let letter = found["methodResponses"][0][1]["ids"][0].as_str().unwrap();
        let new = json!({"create": {"new": {"name": "x", "description": "x"}}});
        for (method, arguments) in [
            ("Email/set", json!({"destroy": [letter]})),
            ("Email/set", json!({"update": {letter: {"keywords": {}}}})),
            ("Email/import", json!({"emails": {}})),
            ("Mailbox/set", new.clone()),
            ("EmailSubmission/set", json!({"create": {}})),
            ("Identity/get", json!({"ids": null})),
            ("x:AppPassword/set", new),
            ("x:AppPassword/get", json!({"ids": null})),
            ("x:Account/get", json!({"ids": null})),
        ] {
            let (_, said) = jmap(HOST, Some(self.login()), method, own(arguments)).await;
            let result = &said["methodResponses"][0];
            assert_eq!(result[1]["type"], "forbidden", "{method}: {said}");
        }
        // No other way in, and from nowhere else.
        let mut c = Line::open(CLIENT, IMAP_PORT).await;
        c.line().await;
        let (name, password) = self.login();
        let said = c.imap(&format!("LOGIN {name} {password}")).await;
        assert!(!said.contains("a1 OK"), "{said}");
        let dav = "/dav/cal/lena%40g.example/";
        for who in [HOST, CLIENT] {
            let a = http(who, Some(self.login()), "PROPFIND", dav, &[], "").await;
            assert!(a.status.is_client_error(), "{}", a.status);
        }
        let (status, _) = jmap(CLIENT, Some(self.login()), "Email/query", query).await;
        assert_ne!(status, StatusCode::OK);
        // Another's mail.
        let other = mail.make_mailbox("bob", "customer.example").await;
        for method in ["Email/query", "Mailbox/get"] {
            let theirs = json!({"accountId": other.account_id});
            let (_, said) = jmap(HOST, Some(self.login()), method, theirs).await;
            assert_eq!(said["methodResponses"][0][0], "error", "{method}: {said}");
        }
    }

    pub async fn an_app_password_gained_nothing(&self) {
        for method in ["Email/query", "Email/get", "Mailbox/query", "Mailbox/get"] {
            let mut own = json!({"accountId": self.account});
            if method.ends_with("/get") {
                own["ids"] = json!([]);
            }
            let (_, said) = jmap(HOST, Some(self.ordinary.login()), method, own.clone()).await;
            let result = &said["methodResponses"][0];
            assert_eq!(result[1]["type"], "forbidden", "{method}: {said}");
            // Which an export may.
            let (_, said) = jmap(HOST, Some(self.login()), method, own).await;
            assert_eq!(said["methodResponses"][0][0], method, "{said}");
        }
    }

    /// By itself, and at the next run of the host, which doesn't list it.
    pub async fn its_password_ends(&self, mail: &Mail) {
        let all = json!({"accountId": self.account, "ids": null});
        let all = mail.manage("x:AppPassword/get", all).await;
        let mut all = all["list"].as_array().unwrap().iter();
        let made = all.find(|p| p["description"] == TAG).unwrap();
        let time = |field: &str| {
            let at = made[field].as_str().expect(field);
            chrono::DateTime::parse_from_rfc3339(at).unwrap()
        };
        let life = time("expiresAt") - time("createdAt");
        let off = (life.num_seconds() - EXPORT_LIFE.as_secs() as i64).abs();
        assert!(off <= 5, "{made}");
        assert_eq!(made["allowedIps"], json!({HOST: true}), "{made}");

        // The program keeps to it: the same one, but its hour is over.
        let id = made["id"].as_str().unwrap();
        let over = json!({"update": {id: {"expiresAt": "2026-01-01T00:00:00Z"}},
            "accountId": self.account});
        mail.manage("x:AppPassword/set", over).await;
        assert!(matches!(self.read(None).await, Err(ExportError::Server(_))));

        settle(mail, &table(), &[]).await;
        let all = json!({"accountId": self.account, "ids": null});
        let left = mail.manage("x:AppPassword/get", all).await;
        assert_eq!(left["list"], json!([]));
    }
}
