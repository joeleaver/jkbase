//! Calendars and contacts through the proxy to a scripted mail VM: what passes, what never does,
//! and what neither a client nor the VM can do to others. The real mail server is asked by
//! `tools/stalwart/process-test.sh`.

mod harness;

use harness::*;
use jkbase_proxy::mail_dav::DavLimits;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn sites_are_routed_as_before_with_and_without_it() {
    let (off, on) = (Host::start(None).await, Host::start(Some(quick())).await);
    let mut answers = Vec::new();
    for host in [&off, &on] {
        let mut all = Vec::new();
        for name in ["blog.test.local", "own.example", "nobody.test.local"] {
            for path in ["/", "/dav/cal/", "/.well-known/caldav", "/a/../b//c"] {
                let answer = host.ask_host(1, name, &format!("GET {path}"), LOGIN).await;
                let known = name != "nobody.test.local";
                assert_eq!(status(&answer), if known { 200 } else { 404 }, "{name}");
                assert_eq!(answer.contains(&format!("GET {path} ")), known, "{answer}");
                all.push(answer.split_once("\r\n\r\n").unwrap().1.to_string());
            }
        }
        // `mail.` itself is the mail edge's, and nobody's here.
        all.push(host.ask_host(1, "mail.test.local", "GET /", "").await);
        answers.push(all.into_iter().map(without_date).collect::<Vec<_>>());
        assert_eq!(host.dialled(), 0);
    }
    assert_eq!(answers[0], answers[1]);
    // Off, a mail name is one that nobody has.
    let answer = off.ask(1, "PROPFIND /dav/cal/", LOGIN).await;
    assert!(
        answer.ends_with("project not found: 'mbx-0a.mail'"),
        "{answer}"
    );
}

fn without_date(answer: String) -> String {
    let lines = answer.lines().filter(|l| !l.starts_with("date: "));
    lines.collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn only_calendars_and_contacts_reach_the_vm() {
    let host = Host::start(Some(quick())).await;
    host.plane.asleep.store(true, Ordering::SeqCst);
    for path in [
        "/",
        "/jmap/",
        "/admin",
        "/metrics/prometheus",
        "/dav/file/",
        "/dav/cal/../../jmap/",
        "/dav/cal/%2e%2e/%2e%2e/jmap/",
        "/dav/cal/%252e%252e/x",
        "//jmap/",
        "/dav/cal//x",
        "/_jkbase/x",
    ] {
        for method in ["GET", "PROPFIND", "OPTIONS"] {
            let line = format!("{method} {path}");
            assert_eq!(host.status(1, &line, LOGIN).await, 404, "{line}");
        }
    }
    let to = |to: &str| format!("{LOGIN}Destination: {to}\r\n");
    for bad in [
        "/dav/file/x",
        "/dav/cal/../file/x",
        "https://other.test.local/dav/cal/x",
        "https://mbx-0a.mail.test.local/jmap/",
    ] {
        for method in ["MOVE", "COPY"] {
            let line = format!("{method} /dav/cal/x");
            assert_eq!(host.status(1, &line, &to(bad)).await, 403, "{bad}");
        }
    }
    let twice = to("/dav/cal/a") + "Destination: /dav/cal/b\r\n";
    assert_eq!(host.status(1, "MOVE /dav/cal/x", &twice).await, 400);
    // Other names, or a name said twice.
    for name in ["mbx-0b.mail.test.local", "x.mbx-0a.mail.test.local"] {
        let answer = host.ask_host(1, name, "PROPFIND /dav/cal/", LOGIN).await;
        assert_eq!(status(&answer), 404, "{name}");
    }
    let second = format!("{LOGIN}Host: blog.test.local\r\n");
    assert_eq!(host.status(1, "GET /dav/cal/", &second).await, 400);
    let absolute = "GET http://mbx-0b.mail.test.local/dav/cal/";
    assert_eq!(host.status(1, absolute, LOGIN).await, 400);
    for method in ["ACL", "CONNECT", "TRACE", "SEARCH"] {
        let status = host.status(1, &format!("{method} /dav/cal/"), LOGIN).await;
        assert!([400, 405].contains(&status), "{method}: {status}");
    }
    assert!(host.seen.lock().unwrap().is_empty());
    assert_eq!(host.wakes(), 0, "refused before the wake");
}

#[tokio::test]
async fn the_vm_learns_who_asks_from_the_host_alone() {
    let host = Host::start(Some(quick())).await;
    let headers = format!(
        "{LOGIN}X-Forwarded-For: 172.16.0.1\r\nForwarded: for=172.16.0.1\r\nCookie: a=b\r\n\
         Destination: https://{NAME}/dav/cal/jo/b.ics\r\nContent-Length: 3\r\n\r\nabc"
    );
    let answer = host.ask(7, "MOVE /dav/cal/jo/a.ics?x=1", &headers).await;
    assert!(
        status(&answer) == 207 && answer.ends_with("\r\n\r\nok"),
        "{answer}"
    );
    let seen = host.seen.lock().unwrap()[0].clone();
    assert_eq!((seen.client.as_str(), seen.body), ("127.0.0.7", 3));
    let mut lines: Vec<_> = seen.head.trim_end().lines().collect();
    assert_eq!(lines.remove(0), "MOVE /dav/cal/jo/a.ics?x=1 HTTP/1.1");
    lines.sort();
    let want = [
        "authorization: Basic am86eA==",
        "connection: close",
        "content-length: 3",
        "destination: /dav/cal/jo/b.ics",
        "host: mbx-0a.mail.test.local",
    ];
    assert_eq!(lines, want);
    host.all_gone().await;
}

#[tokio::test]
async fn without_a_password_nothing_is_woken() {
    let host = Host::start(Some(quick())).await;
    host.plane.asleep.store(true, Ordering::SeqCst);
    for headers in [
        "",
        "Authorization: Bearer x\r\n",
        "Authorization: Basic\r\n",
    ] {
        let answer = host.ask(1, "PROPFIND /dav/cal/", headers).await;
        assert_eq!(status(&answer), 401);
        assert!(
            answer.contains("www-authenticate: Basic realm="),
            "{answer}"
        );
    }
    let answer = host.ask(1, "PROPFIND /.well-known/carddav", "").await;
    assert_eq!(status(&answer), 307);
    assert!(answer.contains("location: /dav/card\r\n"), "{answer}");
    assert_eq!((host.wakes(), host.dialled()), (0, 0));
}

#[tokio::test]
async fn strangers_wake_it_a_few_times_and_never_keep_it_awake() {
    let host = Host::start(Some(DavLimits {
        wake: Duration::ZERO, // no two share one
        ..quick()
    }))
    .await;
    let asleep = || host.plane.asleep.store(true, Ordering::SeqCst);
    let line = "PROPFIND /dav/cal/";
    host.says(WRONG);
    for n in 1..=6 {
        asleep();
        let want = if n <= 4 { 401 } else { 503 };
        assert_eq!(host.status(n, line, LOGIN).await, want, "{n}");
    }
    assert!(!host.stamped().await, "a wrong password is no use of it");
    assert_eq!(host.wakes(), 4);
}

#[tokio::test]
async fn who_was_let_in_wakes_it_whenever_they_like() {
    let host = Host::start(Some(DavLimits {
        stranger_wakes_per_hour: 0,
        ..quick()
    }))
    .await;
    let line = "PROPFIND /dav/cal/";
    let asleep = || host.plane.asleep.store(true, Ordering::SeqCst);
    // Anyone gets an answer to `OPTIONS`: it shows nothing.
    assert_eq!(host.status(1, "OPTIONS /dav/cal/", LOGIN).await, 207);
    assert!(!host.stamped().await);
    asleep();
    let answer = host.ask(1, line, LOGIN).await;
    assert!(status(&answer) == 503 && answer.contains("retry-after: 3600"));
    host.plane.asleep.store(false, Ordering::SeqCst);
    assert_eq!(host.status(1, line, LOGIN).await, 207);
    assert!(host.stamped().await);
    for _ in 0..3 {
        asleep();
        assert_eq!(host.status(1, line, LOGIN).await, 207);
        asleep();
        assert_eq!(host.status(2, line, LOGIN).await, 503, "another address");
    }
    assert_eq!(host.wakes(), 3);
}

#[tokio::test]
async fn wrong_passwords_shut_out_their_address_and_nobody_else() {
    let host = Host::start(Some(quick())).await;
    host.says(WRONG);
    // Some of them at the mail ports: it is one count.
    let who = std::net::IpAddr::from([127, 0, 0, 1]).into();
    let now = tokio::time::Instant::now();
    host.standings.wrong_passwords(VM, who, 8, now);
    for n in 8..20 {
        assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 401, "{n}");
    }
    assert!(host.standings.known(VM, who, now).is_err());
    host.says(OK);
    let dialled = host.dialled();
    let answer = host.ask(1, "GET /dav/cal/", LOGIN).await;
    assert!(status(&answer) == 429 && answer.contains("retry-after: "));
    assert_eq!(host.dialled(), dialled);
    assert_eq!(host.status(2, "GET /dav/cal/", LOGIN).await, 207);
}

#[tokio::test]
async fn a_cut_ends_what_is_under_way() {
    let host = Host::start(Some(DavLimits {
        silence: Duration::from_secs(60),
        ..quick()
    }))
    .await;
    let request =
        format!("GET /dav/cal/ HTTP/1.1\r\nHost: {NAME}\r\nConnection: close\r\n{LOGIN}\r\n");
    // One the VM hasn't answered yet, and one in the middle of its answer.
    host.says("");
    let waiting = host.send(1, request.as_bytes()).await;
    until(|| host.seen.lock().unwrap().len() == 1).await;
    assert_eq!(
        host.sessions.conn_count(VM),
        0,
        "it doesn't hold the VM yet"
    );
    host.says("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf");
    let reading = host.send(1, request.as_bytes()).await;
    until(|| host.sessions.conn_count(VM) == 1).await;

    host.plane.shut.store(true, Ordering::SeqCst);
    assert_eq!(host.sessions.cut_vm(VM), 2);
    assert_eq!(status(&rest(waiting).await), 503);
    let half = rest(reading).await;
    assert!(half.ends_with("half") || !half.contains("half"), "{half}");
    host.all_gone().await;
    // And nobody gets on after it, on an old connection either.
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 503);
    assert_eq!(host.dialled(), 2);
}

/// The revocation came between the first look at the name and the slot, so no cut reached it.
#[tokio::test]
async fn the_name_is_asked_again_once_a_cut_reaches_us() {
    let host = Host::start(Some(quick())).await;
    host.plane.shut_after.store(1, Ordering::SeqCst);
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 503);
    assert_eq!(host.plane.finds.load(Ordering::SeqCst), 2);
    assert_eq!(host.dialled(), 0);
}

#[tokio::test]
async fn who_was_let_in_holds_it_from_the_start() {
    let host = Host::start(Some(DavLimits {
        silence: Duration::from_secs(60),
        ..quick()
    }))
    .await;
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 207);
    until(|| host.sessions.conn_count(VM) == 0).await;
    host.says("");
    let request = format!("GET /dav/cal/ HTTP/1.1\r\nHost: {NAME}\r\n{LOGIN}\r\n");
    let _waiting = host.send(1, request.as_bytes()).await;
    until(|| host.sessions.conn_count(VM) == 1).await;
}

#[tokio::test]
async fn an_address_has_so_many_requests_a_minute() {
    let host = Host::start(Some(DavLimits {
        per_minute: 3,
        ..quick()
    }))
    .await;
    for _ in 0..3 {
        assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 207);
    }
    let answer = host.ask(1, "GET /dav/cal/", LOGIN).await;
    assert!(status(&answer) == 429 && answer.contains("retry-after: 60"));
    assert_eq!(host.status(2, "GET /dav/cal/", LOGIN).await, 207);
}

#[tokio::test]
async fn neither_a_wake_nor_a_trickle_goes_on_for_ever() {
    let host = Host::start(Some(DavLimits {
        wake: Duration::from_millis(200),
        whole: Duration::from_millis(600),
        ..quick()
    }))
    .await;
    // Never silent for long, and never done either.
    let promise =
        format!("PUT /dav/cal/x HTTP/1.1\r\nHost: {NAME}\r\n{LOGIN}Content-Length: 99\r\n\r\n");
    let stream = host.send(1, promise.as_bytes()).await;
    let (read, mut write) = stream.into_split();
    let trickle = async {
        while write.write_all(b"x").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let mut first = [0; 12];
    let mut read = read;
    tokio::select! {
        _ = trickle => panic!("closed without an answer"),
        r = read.read_exact(&mut first) => { r.unwrap(); }
        _ = tokio::time::sleep(Duration::from_secs(4)) => panic!("still going"),
    }
    assert_eq!(&first, b"HTTP/1.1 504");
    host.all_gone().await;
    for stuck in [&host.plane.stuck, &host.plane.busy] {
        stuck.store(true, Ordering::SeqCst);
        assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 503);
    }
}

#[tokio::test]
async fn nobody_waits_for_a_silent_side() {
    let host = Host::start(Some(quick())).await;
    host.says("");
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 504);
    // A client that promises a body and doesn't send it.
    let promise = format!(
        "PUT /dav/cal/x HTTP/1.1\r\nHost: {NAME}\r\nConnection: close\r\n{LOGIN}Content-Length: 9\r\n\r\nabc"
    );
    let stream = host.send(1, promise.as_bytes()).await;
    assert_eq!(status(&rest(stream).await), 504);
    // A VM that stops in the middle, and one that never ends its head.
    host.says("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf");
    assert!(host.ask(1, "GET /dav/cal/", LOGIN).await.ends_with("half"));
    host.says(format!("HTTP/1.1 200 OK\r\nX: {}", "x".repeat(200_000)));
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 502);
    host.all_gone().await;
}

/// More than the sockets between them hold, so the proxy is left with it.
#[tokio::test]
async fn a_client_that_doesnt_read_doesnt_keep_the_vm() {
    let host = Host::start(Some(quick())).await;
    let big = 30_000_000;
    host.says(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {big}\r\n\r\n{}",
        "x".repeat(big)
    ));
    let request =
        format!("GET /dav/cal/ HTTP/1.1\r\nHost: {NAME}\r\nConnection: close\r\n{LOGIN}\r\n");
    let _unread = host.send(1, request.as_bytes()).await;
    until(|| host.sessions.conn_count(VM) == 1).await;
    host.all_gone().await;
    // One that does read gets all of it.
    let answer = host.ask(1, "GET /dav/cal/", LOGIN).await;
    assert_eq!(answer.split_once("\r\n\r\n").unwrap().1.len(), big);
}

#[tokio::test]
async fn too_much_or_too_many_is_refused() {
    let host = Host::start(Some(DavLimits {
        open_per_address: 1,
        open_per_vm: 2,
        ..quick()
    }))
    .await;
    let long = format!("{LOGIN}Content-Length: 100001\r\n");
    assert_eq!(host.status(1, "PUT /dav/cal/x", &long).await, 413);
    assert_eq!(host.dialled(), 0);
    let chunk = "x".repeat(100_001);
    let chunked = format!("{LOGIN}Transfer-Encoding: chunked\r\n\r\n186a1\r\n{chunk}\r\n0\r\n");
    assert_eq!(host.status(1, "PUT /dav/cal/x", &chunked).await, 413);
    host.all_gone().await;

    host.says("");
    let request =
        format!("GET /dav/cal/ HTTP/1.1\r\nHost: {NAME}\r\nConnection: close\r\n{LOGIN}\r\n");
    let _one = host.send(1, request.as_bytes()).await;
    until(|| host.open.load(Ordering::SeqCst) == 1).await;
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 503);
    let _two = host.send(2, request.as_bytes()).await;
    until(|| host.open.load(Ordering::SeqCst) == 2).await;
    assert_eq!(host.status(3, "GET /dav/cal/", LOGIN).await, 503);
}

#[tokio::test]
async fn a_client_that_leaves_takes_its_request_along() {
    let host = Host::start(Some(DavLimits {
        silence: Duration::from_secs(60),
        ..quick()
    }))
    .await;
    let request =
        format!("GET /dav/cal/ HTTP/1.1\r\nHost: {NAME}\r\nConnection: close\r\n{LOGIN}\r\n");
    for answer in ["", "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf"] {
        host.says(answer);
        let stream = host.send(1, request.as_bytes()).await;
        until(|| host.open.load(Ordering::SeqCst) == 1).await;
        drop(stream);
        until(|| host.open.load(Ordering::SeqCst) == 0).await;
    }
}

#[tokio::test]
async fn a_hostile_answer_leads_nowhere() {
    let host = Host::start(Some(quick())).await;
    for (answer, want) in [
        ("307 X\r\nLocation: https://evil.example/", 502),
        ("307 X\r\nLocation: /jmap/", 502),
        ("307 X\r\nLocation: /dav/card/", 307),
        ("101 X\r\nUpgrade: x\r\nConnection: upgrade", 502),
        ("200 X\r\nSet-Cookie: a=b; Domain=test.local", 200),
    ] {
        host.says(format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\n\r\n"));
        let answer = host.ask(1, "GET /dav/cal/", LOGIN).await;
        assert_eq!(status(&answer), want, "{answer}");
        let lower = answer.to_ascii_lowercase();
        assert!(
            !lower.contains("cookie") && !lower.contains("evil"),
            "{answer}"
        );
    }
    host.says("no HTTP at all\r\n\r\n");
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 502);
}

/// The VM stopped and another has its address: that one must not see the password.
#[tokio::test]
async fn another_vm_at_the_address_gets_nothing() {
    let host = Host::start(Some(quick())).await;
    // Asked for a stranger's sake, then before connecting, then after.
    host.plane.gone_after.store(2, Ordering::SeqCst);
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 503);
    host.all_gone().await;
    assert_eq!(host.dialled(), 1);
    assert!(host.seen.lock().unwrap().is_empty());
}

/// The same address, but between two starts of the VM it may have been anybody's.
#[tokio::test]
async fn a_vm_started_anew_is_connected_to_anew() {
    let host = Host::start(Some(quick())).await;
    host.plane.replaced_after.store(2, Ordering::SeqCst);
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 207);
    host.all_gone().await;
    assert_eq!(host.dialled(), 2);
    assert_eq!(host.seen.lock().unwrap().len(), 1);
}

/// Whatever each project would still take: one address can't have every place there is.
#[tokio::test]
async fn an_address_has_so_many_at_once_over_all_projects() {
    let host = Host::start(Some(DavLimits {
        silence: Duration::from_secs(60),
        open_per_address_total: 2,
        ..quick()
    }))
    .await;
    host.says("");
    let mut held = Vec::new();
    for name in [NAME, "mbx-0c.mail.test.local"] {
        let request =
            format!("GET /dav/cal/ HTTP/1.1\r\nHost: {name}\r\nConnection: close\r\n{LOGIN}\r\n");
        held.push(host.send(1, request.as_bytes()).await);
    }
    until(|| host.seen.lock().unwrap().len() == 2).await;
    host.says(OK);
    let answer = host.ask(1, "GET /dav/cal/", LOGIN).await;
    assert!(status(&answer) == 429 && answer.contains("retry-after: "));
    assert_eq!(host.dialled(), 2);
    assert_eq!(host.status(2, "GET /dav/cal/", LOGIN).await, 207);
    // Its place is free once the request is over.
    drop(held.pop());
    until(|| host.open.load(Ordering::SeqCst) == 1).await;
    assert_eq!(host.status(1, "GET /dav/cal/", LOGIN).await, 207);
}
