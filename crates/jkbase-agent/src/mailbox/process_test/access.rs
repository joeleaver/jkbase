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
    for claim in ["127.0.0.1", "::1", "10.0.0.1, 127.0.0.1", "nonsense"] {
        for name in ["x-forwarded-for", "forwarded", "x-real-ip"] {
            let claim = match name {
                "forwarded" => format!("for={claim}"),
                _ => claim.to_string(),
            };
            let headers = [(name, claim.as_str())];
            let a = http(STRANGER, Some(host), "POST", "/jmap/", &headers, "{}").await;
            assert!(
                [StatusCode::NOT_FOUND, StatusCode::BAD_REQUEST].contains(&a.status),
                "{name}: {claim}: {}",
                a.status
            );
        }
    }
    // What the host passes on from a client is the client's request, not its own.
    let passed_on = [("x-forwarded-for", CLIENT)];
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
            let status = http(HOST, login, method, path, &passed_on, "").await.status;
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
    let mut c = Line::open(STRANGER, IMAP_PORT, true).await.unwrap();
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
    let mut c = Line::as_host(IMAP_PORT).await;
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
    let passed_on = [("x-forwarded-for", CLIENT), ("depth", "0")];
    for (path, name) in [("cal", "calendar"), ("card", "addressbook")] {
        let path = format!("/dav/{path}/{}/", user.address.replace('@', "%40"));
        let a = http(HOST, Some(user.login()), "PROPFIND", &path, &passed_on, "").await;
        assert_eq!(a.status, StatusCode::MULTI_STATUS, "{path}: {}", a.body);
        let a = http(HOST, None, "PROPFIND", &path, &passed_on, "").await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{path}");
        let own = format!("{path}default/");
        let a = http(HOST, Some(user.login()), "PROPFIND", &own, &passed_on, "").await;
        assert_eq!(a.status, StatusCode::MULTI_STATUS, "{own}: {}", a.body);
        assert!(a.body.contains(name), "{own}: {}", a.body);
        let others = path.replace("alice", "bob");
        let a = http(
            HOST,
            Some(user.login()),
            "PROPFIND",
            &others,
            &passed_on,
            "",
        )
        .await;
        assert_ne!(a.status, StatusCode::MULTI_STATUS, "{others}: {}", a.body);
    }
    // Sharing is off.
    let share = r#"<?xml version="1.0"?><D:acl xmlns:D="DAV:"><D:ace><D:principal><D:all/></D:principal><D:grant><D:privilege><D:read/></D:privilege></D:grant></D:ace></D:acl>"#;
    let path = format!("/dav/cal/{}/default/", user.address.replace('@', "%40"));
    let a = http(HOST, Some(user.login()), "ACL", &path, &passed_on, share).await;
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
    let mut c = Line::as_host(LMTP_PORT).await;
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
    let plain = |login: (&str, &str)| {
        use base64::Engine;
        let text = format!("\0{}\0{}", login.0, login.1);
        base64::engine::general_purpose::STANDARD.encode(text)
    };
    let mut c = Line::as_host(SUBMISSION_PORT).await;
    c.smtp_answer().await;
    c.smtp("EHLO laptop").await;
    let said = c.smtp(&format!("MAIL FROM:<{}>", user.address)).await;
    assert!(said.starts_with('5'), "without a password: {said}");
    let said = c.smtp(&format!("AUTH PLAIN {}", plain(user.login()))).await;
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

    // LMTP signs nobody in.
    let mut c = Line::as_host(LMTP_PORT).await;
    c.smtp_answer().await;
    assert!(!c.smtp("LHLO edge").await.contains("AUTH"));
}

/// AGPL section 13: everyone who uses it over a network is told where the source is.
pub async fn the_source_is_offered(mail: &Mail, user: &Mailbox) {
    let url = mail.facts.source_url.as_str();
    let mut c = Line::as_host(IMAP_PORT).await;
    let hello = c.line().await;
    assert!(hello.starts_with("* OK") && hello.contains(url), "{hello}");
    assert!(c.imap("ID NIL").await.contains(url));
    for port in [SUBMISSION_PORT, LMTP_PORT] {
        let hello = Line::as_host(port).await.smtp_answer().await;
        assert!(hello.contains(url), "{hello}");
    }
    let path = format!("/dav/cal/{}/", user.address.replace('@', "%40"));
    let headers = [("x-forwarded-for", CLIENT), ("depth", "0")];
    let a = http(HOST, Some(user.login()), "PROPFIND", &path, &headers, "").await;
    let link = a.headers.get("link").and_then(|l| l.to_str().ok());
    assert_eq!(link, Some(format!("<{url}>; rel=\"source\"").as_str()));
}

/// Design §4.3: the host counts wrong passwords from the log. P0-MBX-7: no secret is in it.
pub async fn failures_are_logged_and_secrets_are_not(mail: &Mail, user: &Mailbox) {
    let mut c = Line::as_host(IMAP_PORT).await;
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
