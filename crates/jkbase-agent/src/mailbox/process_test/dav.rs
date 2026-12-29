//! Calendars and contacts through the platform's own proxy, as a client on the internet has them
//! (design §4.5).

use super::harness::{Answer, Mail, Mailbox, VM, http_on};
use async_trait::async_trait;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_proxy::mail_dav::{DavLimits, MailDavConfig};
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::standing::Standings;
use jkbase_proxy::mail_ports::{MailBackend, MailLookup, MailRoute, RunningVm};
use jkbase_proxy::{ProxyConfig, WakeError, new_routing_table, serve};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket};
use tokio_util::sync::{CancellationToken, DropGuard};

const NAME: &str = "mbx-0a.mail.platform.example";
/// Whom the program must take the client for: neither the host nor another VM.
const PHONE: &str = "127.0.0.7";
const TYPES: [(&str, &str, &str); 2] = [
    ("cal", "text/calendar; charset=utf-8", "caldav"),
    ("card", "text/vcard; charset=utf-8", "carddav"),
];

/// The VM is the program, and it is awake.
struct Awake;

#[async_trait]
impl MailBackend for Awake {
    fn find(&self, mbx_id: &str) -> MailLookup {
        if mbx_id != "mbx-0a" {
            return MailLookup::Unknown;
        }
        MailLookup::Serve(MailRoute {
            project_id: "shop".into(),
            vm_id: "shop.mail".into(),
        })
    }
    async fn wake(&self, _: &str) -> Result<String, WakeError> {
        Ok(VM.into())
    }
    async fn running(&self, _: &str) -> Option<RunningVm> {
        Some(RunningVm {
            address: VM.into(),
            incarnation: 1,
        })
    }
}

pub struct Host {
    proxy: SocketAddr,
    _stop: DropGuard,
}

/// `text` between the first `from` and the next `to`.
fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let rest = text.split_once(from).map(|(_, rest)| rest);
    let found = rest.and_then(|rest| rest.split_once(to));
    found.unwrap_or_else(|| panic!("no {from}..{to}: {text}")).0
}

/// An event or a contact.
fn item(kind: &str, title: &str) -> String {
    match kind {
        "cal" => format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:one\r\n\
             DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nDTEND:20990101T110000Z\r\n\
             SUMMARY:{title}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        ),
        _ => format!("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:one\r\nFN:{title}\r\nEND:VCARD\r\n"),
    }
}

fn home(kind: &str, user: &Mailbox) -> String {
    let name = user.address.replace('@', "%40");
    format!("/dav/{kind}/{name}/default/")
}

impl Host {
    pub async fn start() -> Host {
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = front.local_addr().unwrap();
        let stop = CancellationToken::new();
        let config = ProxyConfig {
            http_port: 0,
            https_port: None,
            platform_domain: "platform.example".into(),
            cert_manager: None,
            api_addr: None,
            storage: None,
            auth_addr: None,
            mail_addr: None,
            domains: None,
            activity_tracker: None,
            wake_callback: None,
            db_wake_callback: None,
            backend_port: 80,
            relay_idle_timeout: Duration::from_secs(600),
            max_concurrent_upgrades: 64,
            http_listener: Some(front),
            https_listener: None,
            db_auth_callback: None,
            db_relay_registry: None,
            db_max_concurrent: 1024,
            db_preauth_max: 256,
            db_preauth_per_ip_max: 32,
            db_max_per_project: 64,
            static_edge: None,
            mail_setup: false,
            files: None,
            vm_ends: Default::default(),
            mail_dav: Some(MailDavConfig {
                backend: Arc::new(Awake),
                names: Default::default(),
                sessions: MailSessions::new(),
                standings: Arc::new(Standings::new(&DavLimits::default())),
                limits: DavLimits::default(),
                vm_port: HTTP_PORT,
            }),
        };
        tokio::spawn(serve(config, new_routing_table(), stop.clone()));
        Host {
            proxy,
            _stop: stop.drop_guard(),
        }
    }

    async fn ask(
        &self,
        login: Option<(&str, &str)>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Answer {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(format!("{PHONE}:0").parse().unwrap()).unwrap();
        let stream = socket.connect(self.proxy).await.unwrap();
        http_on(stream, NAME, login, method, path, headers, body).await
    }

    async fn sync(&self, user: &Mailbox, path: &str, token: &str) -> String {
        let body = format!(
            "<?xml version=\"1.0\"?><D:sync-collection xmlns:D=\"DAV:\">\
             <D:sync-token>{token}</D:sync-token><D:sync-level>1</D:sync-level>\
             <D:prop><D:getetag/></D:prop></D:sync-collection>"
        );
        let xml = [("content-type", "application/xml"), ("depth", "0")];
        let a = self
            .ask(Some(user.login()), "REPORT", path, &xml, &body)
            .await;
        assert_eq!(a.status, 207, "{}", a.body);
        a.body
    }

    /// What a phone does, from the domain's name on.
    pub async fn events_and_contacts_come_change_and_go(&self, user: &Mailbox) {
        let login = Some(user.login());
        for (kind, content, known) in TYPES {
            let a = self
                .ask(None, "PROPFIND", &format!("/.well-known/{known}"), &[], "")
                .await;
            assert_eq!(a.status, 307);
            let start = a.headers["location"].to_str().unwrap().to_string();
            let find = "<?xml version=\"1.0\"?><D:propfind xmlns:D=\"DAV:\"><D:prop>\
                        <D:current-user-principal/></D:prop></D:propfind>";
            let depth = [("depth", "0"), ("content-type", "application/xml")];
            assert_eq!(
                self.ask(None, "PROPFIND", &start, &depth, find)
                    .await
                    .status,
                401
            );
            let a = self.ask(login, "PROPFIND", &start, &depth, find).await;
            assert_eq!(a.status, 207, "{}", a.body);
            // Where the program sends the client next is let through too.
            let principal = between(&a.body, "current-user-principal>", "</D:current-user");
            let principal = between(principal, "href>", "</").to_string();
            let a = self.ask(login, "PROPFIND", &principal, &depth, "").await;
            assert_eq!(a.status, 207, "{principal}: {}", a.body);

            let path = home(kind, user);
            let empty = self.sync(user, &path, "").await;
            assert!(!empty.contains("getetag>\""), "{empty}");
            let token = between(&empty, "sync-token>", "</").to_string();

            let one = format!("{path}one");
            let new = [("content-type", content), ("if-none-match", "*")];
            let a = self
                .ask(login, "PUT", &one, &new, &item(kind, "first"))
                .await;
            assert_eq!(a.status, 201, "{}", a.body);
            let again = self
                .ask(login, "PUT", &one, &new, &item(kind, "first"))
                .await;
            assert_eq!(again.status, 412);
            let a = self.ask(login, "GET", &one, &[], "").await;
            assert!(a.status == 200 && a.body.contains("first"), "{}", a.body);
            let etag = a.headers["etag"].to_str().unwrap().to_string();
            assert_eq!(a.headers["x-content-type-options"], "nosniff");

            let change = [("content-type", content), ("if-match", etag.as_str())];
            let a = self
                .ask(login, "PUT", &one, &change, &item(kind, "second"))
                .await;
            assert!(a.status.is_success());
            let a = self.ask(login, "GET", &one, &[], "").await;
            assert!(a.body.contains("second"), "{}", a.body);
            let list = self
                .ask(login, "PROPFIND", &path, &[("depth", "1")], "")
                .await;
            assert!(list.status == 207 && list.body.contains("/default/one"));

            let changed = self.sync(user, &path, &token).await;
            assert!(changed.contains("/default/one"), "{changed}");
            let token = between(&changed, "sync-token>", "</").to_string();

            // Moved, with the whole address as clients give it; and not to another place.
            let two = format!("https://{NAME}{path}two");
            let a = self
                .ask(login, "MOVE", &one, &[("destination", &two)], "")
                .await;
            assert!(a.status.is_success());
            assert_eq!(self.ask(login, "GET", &one, &[], "").await.status, 404);
            let two = format!("{path}two");
            for to in [
                "/dav/file/x",
                "https://mbx-0b.mail.platform.example/dav/cal/x",
            ] {
                for method in ["MOVE", "COPY"] {
                    let a = self
                        .ask(login, method, &two, &[("destination", to)], "")
                        .await;
                    assert_eq!(a.status, 403, "{to}");
                }
            }
            assert!(
                self.ask(login, "DELETE", &two, &[], "")
                    .await
                    .status
                    .is_success()
            );
            assert_eq!(self.ask(login, "GET", &two, &[], "").await.status, 404);
            let gone = self.sync(user, &path, &token).await;
            assert!(
                gone.contains("/default/one") && gone.contains("404"),
                "{gone}"
            );
        }
    }

    pub async fn nothing_else_is_there(&self, user: &Mailbox, other: &Mailbox) {
        let login = Some(user.login());
        for path in [
            "/",
            "/admin",
            "/jmap/session",
            "/.well-known/jmap",
            "/.well-known/oauth-authorization-server",
            "/metrics/prometheus",
            "/healthz/live",
            "/dav/file/",
            "/dav/cal/../../jmap/session",
            "/dav/cal/%2e%2e/%2e%2e/jmap/session",
            "/dav/cal/%252e%252e/%252e%252e/jmap/session",
            "//jmap/session",
        ] {
            for method in ["GET", "POST", "PROPFIND"] {
                let a = self.ask(login, method, path, &[], "{}").await;
                assert_eq!(a.status, 404, "{method} {path}: {}", a.body);
            }
        }
        // A colleague's are the program's to refuse.
        for (kind, ..) in TYPES {
            let a = self
                .ask(login, "PROPFIND", &home(kind, other), &[("depth", "1")], "")
                .await;
            assert!(
                a.status == 403 || a.status == 404,
                "{}: {}",
                a.status,
                a.body
            );
        }
    }

    pub async fn a_password_that_is_gone_is_refused(&self, mail: &Mail, user: &Mailbox) {
        let path = home("cal", user);
        let depth = [("depth", "0")];
        let ask = |login| self.ask(Some(login), "PROPFIND", &path, &depth, "");
        assert_eq!(ask((user.address.as_str(), "wrong")).await.status, 401);
        // The program was told by the host who asked.
        let log = mail.log();
        assert!(log.contains(&format!("remoteIp = {PHONE}")), "{log}");

        // It was in use until now, so the program remembers it.
        assert_eq!(ask(user.login()).await.status, 207);
        let account = json!({"accountId": user.account_id});
        let all = mail.manage("x:AppPassword/get", account).await;
        let ids: Vec<_> = all["list"].as_array().unwrap().iter().collect();
        let ids: Vec<_> = ids.iter().map(|p| p["id"].clone()).collect();
        assert_eq!(ids.len(), 1);
        let gone = json!({"accountId": user.account_id, "destroy": ids});
        let gone = mail.manage("x:AppPassword/set", gone).await;
        assert_eq!(
            gone["destroyed"].as_array().map(Vec::len),
            Some(1),
            "{gone}"
        );
        let a = ask(user.login()).await;
        assert_eq!(a.status, 401);
        let challenge = a.headers["www-authenticate"].to_str().unwrap();
        assert!(challenge.starts_with("Basic realm="), "{challenge}");
    }
}
