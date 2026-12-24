//! Who may do what while it serves.

use super::harness::*;
use hyper::StatusCode;
use jkbase_common::mailbox::*;
use serde_json::json;
use std::time::Duration;

/// P0-MBX-5.
pub async fn only_the_host_reaches_management(mail: &Mail, user: &Mailbox) {
    let host = mail.host_login();
    let host = (host.0.as_str(), host.1.as_str());
    let get = |from, login| jmap(from, login, "x:Domain/get", json!({}));
    assert_eq!(get(HOST, Some(host)).await.0, StatusCode::OK);
    assert_eq!(get(HOST, None).await.0, StatusCode::UNAUTHORIZED);
    let wrong = Some((host.0, "wrong"));
    assert_eq!(get(HOST, wrong).await.0, StatusCode::UNAUTHORIZED);
    // From another VM not even the right password helps, whatever it says of itself.
    assert_eq!(get(STRANGER, Some(host)).await.0, StatusCode::NOT_FOUND);
    for claim in ["172.16.0.1", "127.0.0.1", "::1", "10.0.0.1, 172.16.0.1"] {
        for name in ["x-forwarded-for", "forwarded", "x-real-ip"] {
            let claim = match name {
                "forwarded" => format!("for={claim}"),
                _ => claim.to_string(),
            };
            let headers = [(name, claim.as_str())];
            for who in [STRANGER, CLIENT] {
                let a = http(who, Some(host), "POST", "/jmap/", &headers, "{}").await;
                assert_eq!(a.status, StatusCode::NOT_FOUND, "{who}: {name}: {claim}");
            }
        }
    }
    // Nor with a PROXY header of its own, which is no HTTP.
    let mut c = Line::on(connect(STRANGER, HTTP_PORT).await.unwrap());
    c.send_bytes(&proxy_header(HOST)).await;
    c.send("GET /jmap/session HTTP/1.1\r\nhost: a\r\n").await;
    let said = c.line().await;
    assert!(said.is_empty() || said.contains(" 400 "), "{said}");
    // The host has to say whose connection it is: one it forgot to name isn't taken for its own.
    let mut c = Line::on(connect(HOST, HTTP_PORT).await.unwrap());
    c.send("GET /jmap/session HTTP/1.1\r\nhost: a\r\n").await;
    assert_eq!(c.line().await, "");
    // What the host passes on from a client is the client's request, not its own.
    for (path, login) in [
        ("/jmap/", Some(host)),
        ("/jmap/", Some(user.login())),
        ("/jmap", None),
        ("/jmap/session", Some(user.login())),
        ("/.well-known/jmap", None),
        ("/.well-known/oauth-authorization-server", None),
        ("/.well-known/openid-configuration", None),
        ("/.well-known/acme-challenge/x", None),
        ("/.well-known/mta-sts.txt", None),
        ("/", None),
        ("/admin", None),
        ("/account", None),
        ("/login", None),
        ("/api/", Some(host)),
        ("/api/schema", Some(host)),
        ("/auth/token", None),
        ("/dav/file/", Some(user.login())),
        ("/dav/../jmap/", Some(host)),
        ("/dav/cal/../../jmap/", Some(host)),
        ("/metrics/prometheus", None),
        ("/healthz/ready", None),
        ("/mail/config-v1.1.xml", None),
        ("/autodiscover/autodiscover.xml", None),
        ("/EWS/Exchange.asmx", Some(user.login())),
        ("/form", None),
        ("/robots.txt", None),
    ] {
        for method in ["GET", "POST"] {
            let status = http(CLIENT, login, method, path, &[], "").await.status;
            // A path in /dav is DAV's to refuse: it isn't resolved to one outside.
            let dav = path.starts_with("/dav/") && status == StatusCode::FORBIDDEN;
            assert!(
                dav || [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED].contains(&status),
                "{method} {path}: {status}"
            );
        }
    }
    // The mail ports take no one's word but the host's for who is connecting: another's PROXY
    // header is noise in its session, and the log names the address it really has.
    let mut c = Line::on(connect(STRANGER, IMAP_PORT).await.unwrap());
    c.send_bytes(&proxy_header(CLIENT)).await;
    c.send("").await;
    c.line().await;
    c.imap("LOGIN stranger@customer.example guess").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = mail.log();
    let line = log
        .lines()
        .find(|l| l.contains("stranger@customer.example"));
    let line = line.unwrap_or_else(|| panic!("no line on it\n{log}"));
    assert!(line.contains(STRANGER) && !line.contains(CLIENT), "{line}");
    // The host's account is for management from the host's address, not for reading mail.
    let mut c = Line::open(CLIENT, IMAP_PORT).await;
    c.line().await;
    let said = c.imap(&format!("LOGIN {} {}", host.0, host.1)).await;
    assert!(!said.contains("a1 OK"), "{said}");
}

/// Design §4.4: every call outside mail, calendars and contacts is refused.
pub async fn an_app_password_is_for_mail_calendars_and_contacts(mail: &Mail, user: &Mailbox) {
    // Even past the host's door.
    let permitted = "nothing by JMAP";
    for (method, arguments) in [
        ("x:Account/get", json!({})),
        (
            "x:Account/set",
            json!({"update": {&user.account_id: {"quotas": {}}}}),
        ),
        (
            "x:AccountPassword/set",
            json!({"update": {"singleton": {"secret": "a-new-password-1"}}}),
        ),
        ("x:AppPassword/get", json!({})),
        (
            "x:AppPassword/set",
            json!({"create": {"p": {"description": "more"}}}),
        ),
        (
            "x:ApiKey/set",
            json!({"create": {"p": {"description": "more"}}}),
        ),
        ("x:Domain/get", json!({})),
        (
            "x:Domain/set",
            json!({"create": {"d": {"name": "evil.example"}}}),
        ),
        ("x:Role/get", json!({})),
        ("x:Http/get", json!({})),
        (
            "x:Http/set",
            json!({"update": {"singleton": {"enableHsts": true}}}),
        ),
        ("x:QueuedMessage/query", json!({})),
        ("x:Task/set", json!({"create": {}})),
        ("x:Log/query", json!({})),
        ("Email/get", json!({"ids": []})),
        ("Email/query", json!({})),
        ("Mailbox/get", json!({})),
        (
            "Identity/set",
            json!({"create": {"i": {"name": "x", "email": "ceo@customer.example"}}}),
        ),
        ("SieveScript/get", json!({})),
        ("VacationResponse/get", json!({})),
        ("PushSubscription/get", json!({})),
        ("Principal/query", json!({})),
    ] {
        let mut arguments = arguments;
        arguments["accountId"] = user.account_id.as_str().into();
        let (status, answer) = jmap(HOST, Some(user.login()), method, arguments).await;
        let refused = status != StatusCode::OK || {
            let result = &answer["methodResponses"][0];
            let set = ["notCreated", "notUpdated"];
            let not_done = |k: &&str| result[1][*k].as_object().is_some_and(|m| !m.is_empty());
            result[0] == "error" || set.iter().any(not_done)
        };
        assert!(refused, "{permitted}, but {method}: {answer}");
    }

    for refused in [
        "SETACL INBOX bob@customer.example lr",
        "DELETEACL INBOX bob@customer.example",
        "LISTRIGHTS INBOX bob@customer.example",
    ] {
        // A refusal ends the connection.
        let said = Line::imap_as(user).await.imap(refused).await;
        assert!(!said.contains("a1 OK"), "{refused}: {said}");
    }
    let mut c = Line::imap_as(user).await;
    for allowed in [
        // What mail programs ask of a server with these capabilities.
        "CAPABILITY",
        "ENABLE CONDSTORE",
        "MYRIGHTS INBOX",
        "GETACL INBOX",
        "GETQUOTAROOT INBOX",
        "CREATE Work",
        "SUBSCRIBE Work",
        "SELECT INBOX",
        "STATUS Work (MESSAGES)",
        "LIST \"\" *",
        "UID SEARCH ALL",
        "NAMESPACE",
    ] {
        let said = c.imap(allowed).await;
        assert!(said.contains("a1 OK"), "{allowed}: {said}");
    }

    // Calendars and contacts, passed on by the host from the client.
    let depth = [("depth", "0")];
    for (path, name) in [("cal", "calendar"), ("card", "addressbook")] {
        let path = format!("/dav/{path}/{}/", user.address.replace('@', "%40"));
        let a = http(CLIENT, Some(user.login()), "PROPFIND", &path, &depth, "").await;
        assert_eq!(a.status, StatusCode::MULTI_STATUS, "{path}: {}", a.body);
        let a = http(CLIENT, None, "PROPFIND", &path, &depth, "").await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{path}");
        let own = format!("{path}default/");
        let a = http(CLIENT, Some(user.login()), "PROPFIND", &own, &depth, "").await;
        assert_eq!(a.status, StatusCode::MULTI_STATUS, "{own}: {}", a.body);
        assert!(a.body.contains(name), "{own}: {}", a.body);
        let others = path.replace("alice", "bob");
        let a = http(CLIENT, Some(user.login()), "PROPFIND", &others, &depth, "").await;
        assert_ne!(a.status, StatusCode::MULTI_STATUS, "{others}: {}", a.body);
    }
    // Sharing is off.
    let share = r#"<?xml version="1.0"?><D:acl xmlns:D="DAV:"><D:ace><D:principal><D:all/></D:principal><D:grant><D:privilege><D:read/></D:privilege></D:grant></D:ace></D:acl>"#;
    let path = format!("/dav/cal/{}/default/", user.address.replace('@', "%40"));
    let a = http(CLIENT, Some(user.login()), "ACL", &path, &depth, share).await;
    assert!(a.status.is_client_error(), "ACL: {}", a.status);

    // No password is ever an account's own: only app passwords and the host's.
    let accounts = mail.manage("x:Account/get", json!({"ids": [user.account_id]}));
    let credentials = accounts.await["list"][0]["credentials"].clone();
    let own = credentials.as_object().unwrap().values();
    assert!(
        own.clone().all(|c| c["@type"] != "Password"),
        "{credentials}"
    );
}

/// Design §5 and §6: LMTP from the host in, submission as oneself out.
pub async fn mail_arrives_from_the_host_and_leaves_as_its_owner(
    mail: &Mail,
    user: &Mailbox,
    other: &Mailbox,
) {
    let mut c = Line::open(HOST, LMTP_PORT).await;
    let hello = c.smtp_answer().await;
    assert!(hello.starts_with("220"), "{hello}");
    assert!(c.smtp("LHLO edge").await.contains("250"));
    assert!(
        c.smtp("MAIL FROM:<someone@elsewhere.example>")
            .await
            .starts_with("250")
    );
    let known = c.smtp(&format!("RCPT TO:<{}>", user.address)).await;
    assert!(known.starts_with("250"), "{known}");
    for nobody in ["nobody@customer.example", "someone@elsewhere.example"] {
        let said = c.smtp(&format!("RCPT TO:<{nobody}>")).await;
        assert!(said.starts_with('5'), "{nobody}: {said}");
    }
    assert!(c.smtp("DATA").await.starts_with("354"));
    let message = "From: someone@elsewhere.example\r\nTo: alice@customer.example\r\n\
                   Subject: lunch\r\nMessage-ID: <1@elsewhere.example>\r\n\r\nAt noon?\r\n.";
    let said = c.smtp(message).await;
    assert!(said.starts_with("250"), "{said}");

    let mut inbox = Line::imap_as(user).await;
    let mut said = String::new();
    for _ in 0..40 {
        inbox.imap("SELECT INBOX").await;
        said = inbox.imap("FETCH 1 BODY[]").await;
        if said.contains("At noon?") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(said.contains("At noon?"), "{said}\n{}", mail.log());

    // Submission needs a password, and then sends as that mailbox only.
    let mut c = Line::open(CLIENT, SUBMISSION_PORT).await;
    c.smtp_answer().await;
    c.smtp("EHLO laptop").await;
    let said = c.smtp(&format!("MAIL FROM:<{}>", user.address)).await;
    assert!(said.starts_with('5'), "without a password: {said}");
    let said = c.smtp(&format!("AUTH PLAIN {}", plain(user))).await;
    assert!(said.starts_with("235"), "{said}");
    let said = c.smtp(&format!("MAIL FROM:<{}>", other.address)).await;
    assert!(said.starts_with('5'), "as somebody else: {said}");
    let said = c.smtp(&format!("MAIL FROM:<{}>", user.address)).await;
    assert!(said.starts_with("250"), "{said}");
    let said = c.smtp("RCPT TO:<friend@elsewhere.example>").await;
    assert!(said.starts_with("250"), "{said}");
    assert!(c.smtp("DATA").await.starts_with("354"));
    let said = c
        .smtp("From: alice@customer.example\r\nSubject: hi\r\n\r\nHello\r\n.")
        .await;
    assert!(said.starts_with("250"), "{said}");
    // It waits for the host's relay, where nobody listens here.
    let queued = mail.manage("x:QueuedMessage/query", json!({})).await;
    assert_eq!(queued["ids"].as_array().map(Vec::len), Some(1), "{queued}");
    let ids = queued["ids"].clone();
    let message = mail
        .manage("x:QueuedMessage/get", json!({"ids": ids}))
        .await;
    let text = message.to_string();
    assert!(text.contains("friend@elsewhere.example"), "{text}");

    // Only the host delivers, and as itself: another VM would get past all the edge checks.
    for who in [STRANGER, CLIENT] {
        let mut c = Line::open(who, LMTP_PORT).await;
        c.smtp_answer().await;
        c.smtp("LHLO edge").await;
        let said = c.smtp("MAIL FROM:<ceo@customer.example>").await;
        assert!(said.starts_with('5'), "from {who}: {said}");
    }

    // LMTP signs nobody in.
    let mut c = Line::open(HOST, LMTP_PORT).await;
    c.smtp_answer().await;
    assert!(!c.smtp("LHLO edge").await.contains("AUTH"));
}

/// Only the host's own probe may tell it that a project's mail is stuck, so nobody else may get
/// anything into that mailbox: not by submission, an invitation, or from outside.
pub async fn only_the_host_writes_to_the_probe(mail: &Mail, user: &Mailbox, other: &Mailbox) {
    let probe = format!("{PROBE_ACCOUNT}@{INTERNAL_DOMAIN}");
    let ids = mail
        .manage(
            "x:Account/query",
            json!({"filter": {"name": PROBE_ACCOUNT}}),
        )
        .await;
    let account = ids["ids"][0].as_str().expect("a probe account").to_string();
    let subjects = || async {
        let of = json!({"accountId": account});
        let found = mail.manage("Email/query", of).await;
        let of = json!({"accountId": account, "ids": found["ids"], "properties": ["subject"]});
        mail.manage("Email/get", of).await["list"].clone()
    };

    let mut c = Line::open(CLIENT, SUBMISSION_PORT).await;
    c.smtp_answer().await;
    c.smtp("EHLO laptop").await;
    let said = c.smtp(&format!("AUTH PLAIN {}", plain(user))).await;
    assert!(said.starts_with("235"), "{said}");
    c.smtp(&format!("MAIL FROM:<{}>", user.address)).await;
    for to in [&probe, &format!("{HOST_ACCOUNT}@{INTERNAL_DOMAIN}")] {
        let said = c.smtp(&format!("RCPT TO:<{to}>")).await;
        assert!(said.starts_with("550"), "{to}: {said}");
    }

    // The colleague's invitation shows that invitations do go out.
    let event = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:invite-1\r\n\
         DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nDTEND:20990101T110000Z\r\n\
         SUMMARY:invited\r\nORGANIZER:mailto:{}\r\nATTENDEE:mailto:{probe}\r\n\
         ATTENDEE:mailto:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        user.address, other.address
    );
    let name = user.address.replace('@', "%40");
    let path = format!("/dav/cal/{name}/default/invite.ics");
    let headers = [("content-type", "text/calendar; charset=utf-8")];
    let a = http(CLIENT, Some(user.login()), "PUT", &path, &headers, &event).await;
    assert!(a.status.is_success(), "{}: {}", a.status, a.body);
    let mut inbox = Line::imap_as(other).await;
    let mut said = String::new();
    for _ in 0..40 {
        inbox.imap("SELECT INBOX").await;
        said = inbox.imap("FETCH 1:* BODY[HEADER.FIELDS (SUBJECT)]").await;
        if said.contains("invited") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(said.contains("invited"), "{said}\n{}", mail.log());

    // The host's own arrives, by LMTP and with no sender.
    let mut c = Line::open(HOST, LMTP_PORT).await;
    c.smtp_answer().await;
    c.smtp("LHLO host").await;
    let forged = c.smtp(&format!("MAIL FROM:<{probe}>")).await;
    assert!(forged.starts_with("550"), "{forged}");
    for command in ["MAIL FROM:<>", &format!("RCPT TO:<{probe}>")] {
        let said = c.smtp(command).await;
        assert!(said.starts_with("250"), "{command}: {said}");
    }
    c.smtp("DATA").await;
    let said = c.smtp("Subject: probe\r\n\r\nprobe\r\n.").await;
    assert!(said.starts_with("250"), "{said}");
    let mut got = subjects().await;
    for _ in 0..40 {
        if got != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        got = subjects().await;
    }
    let list = got.as_array().unwrap();
    assert!(list.len() == 1 && list[0]["subject"] == "probe", "{got}");
}

/// What `AUTH PLAIN` sends for a mailbox.
fn plain(user: &Mailbox) -> String {
    use base64::Engine;
    let text = format!("\0{}\0{}", user.address, user.password);
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// AGPL section 13: everyone who uses it over a network is told where the source is.
pub async fn the_source_is_offered(mail: &Mail, user: &Mailbox) {
    let url = mail.facts.source_url.as_str();
    let mut c = Line::open(CLIENT, IMAP_PORT).await;
    let hello = c.line().await;
    assert!(hello.starts_with("* OK") && hello.contains(url), "{hello}");
    assert!(c.imap("ID NIL").await.contains(url));
    for port in [SUBMISSION_PORT, LMTP_PORT] {
        let hello = Line::open(CLIENT, port).await.smtp_answer().await;
        assert!(hello.contains(url), "{hello}");
    }
    let path = format!("/dav/cal/{}/", user.address.replace('@', "%40"));
    let headers = [("depth", "0")];
    let a = http(CLIENT, Some(user.login()), "PROPFIND", &path, &headers, "").await;
    let link = a.headers.get("link").and_then(|l| l.to_str().ok());
    assert_eq!(link, Some(format!("<{url}>; rel=\"source\"").as_str()));
}

/// Design §4.3: the host counts wrong passwords from the log. P0-MBX-7: no secret is in it.
pub async fn failures_are_logged_and_secrets_are_not(mail: &Mail, user: &Mailbox) {
    let mut c = Line::open(CLIENT, IMAP_PORT).await;
    c.line().await;
    let said = c
        .imap(&format!("LOGIN {} not-the-password", user.address))
        .await;
    assert!(said.contains("a1 NO"), "{said}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = mail.log();
    let line = log
        .lines()
        .find(|l| l.contains("auth.failed") && l.contains(&user.address));
    let line = line.unwrap_or_else(|| panic!("no auth.failed line\n{log}"));
    assert!(line.contains(CLIENT), "names the client's address: {line}");
    let secrets: [&str; 3] = [&user.password, &mail.facts.admin_secret, "not-the-password"];
    for secret in secrets {
        assert!(!log.contains(secret), "a secret is in the log");
    }
    assert!(!log.contains("At noon?"));
    // Nor did it ask anything of the network.
    let fetch = log
        .lines()
        .find(|l| l.contains("http://") || l.contains("https://"));
    assert!(fetch.is_none(), "{}", fetch.unwrap_or_default());
}
