//! The mail client ports from the outside: real sockets and TLS, a scripted mail VM behind.

mod harness;

use harness::*;
use jkbase_proxy::WakeError;
use jkbase_proxy::mail_ports::{MailLimits, MailLookup};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Notify;

const IMAP_HELLO: &str = "* OK ready\r\n";
const BYE: &str = "* BYE [UNAVAILABLE] Try again later\r\n";
const BUSY: &str = "421 4.3.2 Try again later\r\n";

#[tokio::test]
async fn an_imap_session_reaches_its_vm_and_no_other_vm_is_kept_awake() {
    let mut h = Host::start(quick(), IMAP_HELLO).await;
    let mut c = h.imaps(NAME).await;
    let from = c.get_ref().0.local_addr().unwrap();
    expect(&mut c, IMAP_HELLO).await;
    let (client, header, mut vm) = soon(h.vm.recv()).await.unwrap();
    assert_eq!(client, from, "the VM learns the client's own address");
    let has = |what: &[u8]| header.windows(what.len()).any(|w| w == what);
    assert!(has(b"TLSv1.3"), "and that it came over TLS");

    c.write_all(b"a1 LOGIN joe pw\r\n").await.unwrap();
    expect(&mut vm, "a1 LOGIN joe pw\r\n").await;
    vm.write_all(b"a1 OK\r\n").await.unwrap();
    expect(&mut c, "a1 OK\r\n").await;

    assert_eq!(h.sessions.conn_count(VM), 1);
    assert_eq!(h.sessions.conn_count("shop"), 0);
    drop(c);
    assert_eq!(rest(&mut vm).await, "");
    drop(vm);
    h.no_sessions().await;
    until(|| h.activity.try_read().is_ok_and(|a| a.contains_key(VM))).await;
    assert_eq!(h.activity.read().await.len(), 1);
}

#[tokio::test]
async fn submission_works_on_both_ports_and_the_client_is_greeted_once() {
    let mut h = Host::start(quick(), "220-vm one\r\n220 vm two\r\n").await;
    let tcp = h.starttls().await;
    assert_eq!(h.wakes(), 0, "nothing is woken before the name is known");
    let mut c = h.secure(tcp, NAME).await.unwrap();
    c.write_all(b"EHLO laptop\r\n").await.unwrap();
    let (_, _, mut vm) = soon(h.vm.recv()).await.unwrap();
    expect(&mut vm, "EHLO laptop\r\n").await;
    vm.write_all(b"250 AUTH PLAIN\r\n").await.unwrap();
    expect(&mut c, "250 AUTH PLAIN\r\n").await;

    // 465 has no greeting of the host's: the VM's is the client's.
    let tcp = TcpStream::connect(h.ports[1]).await.unwrap();
    let mut c = h.secure(tcp, NAME).await.unwrap();
    expect(&mut c, "220-vm one\r\n220 vm two\r\n").await;
}

/// STARTTLS injection, both ways round: with the command in one packet, and after the answer.
#[tokio::test]
async fn nothing_sent_in_the_clear_gets_into_the_session() {
    let mut h = Host::start(quick(), "220 vm\r\n").await;
    let mut c = TcpStream::connect(h.ports[2]).await.unwrap();
    c.write_all(b"EHLO x\r\nSTARTTLS\r\nMAIL FROM:<evil@example.test>\r\n")
        .await
        .unwrap();
    let told = rest(&mut c).await;
    assert!(told.ends_with("250 STARTTLS\r\n"), "{told}");

    let mut c = h.starttls().await;
    c.write_all(b"MAIL FROM:<evil@example.test>\r\n")
        .await
        .unwrap();
    assert!(!rest(&mut c).await.contains("250"));
    assert_eq!(h.wakes(), 0);
    assert!(h.vm.try_recv().is_err());
}

#[tokio::test]
async fn a_malformed_or_endless_prologue_is_closed() {
    let h = Host::start(quick(), "220 vm\r\n").await;
    for bad in [vec![b'x'; 100_000], b"EHLO x\n".to_vec(), vec![0; 600]] {
        let mut c = TcpStream::connect(h.ports[2]).await.unwrap();
        let _ = c.write_all(&bad).await;
        rest(&mut c).await;
    }
    assert_eq!(h.wakes(), 0);
}

/// Silent, or never quite done: over at the deadline on every port.
#[tokio::test]
async fn a_slow_client_is_gone_at_the_deadline() {
    let h = Host::start(quick(), IMAP_HELLO).await;
    let started = Instant::now();
    let mut clients = Vec::new();
    for port in h.ports {
        for drip in [None, Some("NOOP\r\n"), Some("N")] {
            let mut c = TcpStream::connect(port).await.unwrap();
            clients.push(tokio::spawn(async move {
                let mut buf = [0; 256];
                loop {
                    let wait = Duration::from_millis(if drip.is_some() { 100 } else { 5000 });
                    match tokio::time::timeout(wait, c.read(&mut buf)).await {
                        Ok(Ok(0) | Err(_)) => return,
                        Ok(Ok(_)) => {}
                        Err(_) => {
                            if c.write_all(drip.unwrap_or("").as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }));
        }
    }
    for c in clients {
        soon(c).await.unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(h.wakes(), 0);
}

#[tokio::test]
async fn only_a_known_mail_name_wakes_anything() {
    let mut h = Host::start(quick(), IMAP_HELLO).await;
    for name in [
        "mbx-ff.mail.example.test",
        "mail.example.test",
        "shop.example.test",
        "a.b.mail.example.test",
        "mbx-0a.db.example.test",
        "mbx-0a.evil.test",
    ] {
        let mut c = h.imaps(name).await;
        assert_eq!(rest(&mut c).await, "", "{name}: told nothing");
    }
    let tcp = TcpStream::connect(h.ports[0]).await.unwrap();
    let name = NAME.try_into().unwrap();
    let mut c = h.tls_client(&[], false).connect(name, tcp).await.unwrap();
    assert_eq!(rest(&mut c).await, "", "no name");
    assert_eq!(h.wakes(), 0);

    let mut c = h.imaps("mbx-0b.mail.example.test").await;
    assert_eq!(rest(&mut c).await, BYE, "known, closed for now");
    assert_eq!(h.wakes(), 0);

    let mut c = h.imaps("MBX-0A.Mail.Example.Test").await;
    expect(&mut c, IMAP_HELLO).await;
    assert!(h.vm.recv().await.is_some());
}

#[tokio::test]
async fn a_browser_cant_be_pointed_at_a_mail_port() {
    let h = Host::start(quick(), IMAP_HELLO).await;
    for (alpn, ok) in [(&["h2", "http/1.1"][..], false), (&["imap"][..], true)] {
        let tcp = TcpStream::connect(h.ports[0]).await.unwrap();
        let name = NAME.try_into().unwrap();
        let mut got = String::new();
        if let Ok(mut c) = h.tls_client(alpn, true).connect(name, tcp).await {
            let mut buf = [0; 12];
            if soon(c.read_exact(&mut buf)).await.is_ok() {
                got = String::from_utf8(buf.to_vec()).unwrap();
            }
        }
        assert_eq!(got == IMAP_HELLO, ok, "{alpn:?}");
    }
}

#[tokio::test]
async fn sessions_are_capped_per_address_and_per_project() {
    let limits = MailLimits {
        open_per_address: 2,
        open_per_vm: 3,
        ..quick()
    };
    let h = Host::start(limits, IMAP_HELLO).await;
    let mut held = Vec::new();
    for from in [1, 1, 2] {
        let mut c = h.imaps_from(from).await.unwrap();
        expect(&mut c, IMAP_HELLO).await;
        held.push(c);
    }
    // The address has its share; then the project has.
    for from in [1, 3] {
        let mut c = h.imaps_from(from).await.unwrap();
        assert_eq!(rest(&mut c).await, BYE, "127.0.0.{from}");
    }
    assert_eq!(h.wakes(), 3);
    drop(held.pop());
    until(|| h.sessions.conn_count(VM) == 2).await;
    let mut c = h.imaps_from(3).await.unwrap();
    expect(&mut c, IMAP_HELLO).await;
}

/// All at once: the slot is taken before the wake, so a burst can't pass the cap while it waits.
#[tokio::test]
async fn a_burst_during_the_wake_stays_under_the_cap() {
    let limits = MailLimits {
        open_per_vm: 1,
        ..quick()
    };
    let h = Host::start(limits, IMAP_HELLO).await;
    let hold = Arc::new(Notify::new());
    *h.plane.hold_wake.lock().unwrap() = Some(hold.clone());
    let mut first = h.imaps_from(1).await.unwrap();
    until(|| h.wakes() == 1).await;
    assert_eq!(h.sessions.conn_count(VM), 1, "held awake from here on");
    for from in 2..6 {
        let mut c = h.imaps_from(from).await.unwrap();
        assert_eq!(rest(&mut c).await, BYE);
    }
    hold.notify_one();
    expect(&mut first, IMAP_HELLO).await;
    assert_eq!(h.wakes(), 1);
}

#[tokio::test]
async fn the_door_is_closed_to_too_many_in_all_and_too_many_a_minute() {
    let limits = MailLimits {
        open_total: 2,
        ..quick()
    };
    let h = Host::start(limits, IMAP_HELLO).await;
    let mut c = h.imaps_from(1).await.unwrap();
    expect(&mut c, IMAP_HELLO).await;
    // One that hasn't even spoken counts.
    let mut silent = dial_from(2, h.ports[2]).await.unwrap();
    expect(&mut silent, "220 mail").await;
    let mut third = dial_from(3, h.ports[2]).await.unwrap();
    assert_eq!(rest(&mut third).await, "");
    drop(silent);
    let mut again = String::new();
    for _ in 0..200 {
        let mut c = dial_from(3, h.ports[2]).await.unwrap();
        let mut buf = [0; 8];
        if soon(c.read_exact(&mut buf)).await.is_ok() {
            again = String::from_utf8(buf.to_vec()).unwrap();
            break;
        }
    }
    assert_eq!(again, "220 mail");

    let limits = MailLimits {
        new_per_minute: 2,
        ..quick()
    };
    let h = Host::start(limits, IMAP_HELLO).await;
    let mut greeted = 0;
    // The rate is the address's over all three ports.
    for port in [h.ports[2], h.ports[0], h.ports[2], h.ports[2]] {
        let mut c = dial_from(1, port).await.unwrap();
        let mut buf = [0; 4];
        greeted += usize::from(soon(c.read_exact(&mut buf)).await.is_ok());
    }
    assert_eq!(greeted, 1);
    let mut other = dial_from(2, h.ports[2]).await.unwrap();
    expect(&mut other, "220 ").await;
}

/// The client is still there and silent, as an idle mail program is.
#[tokio::test]
async fn a_vm_that_dies_ends_the_session_and_frees_the_slot() {
    let mut h = Host::start(quick(), IMAP_HELLO).await;
    let mut c = h.imaps(NAME).await;
    expect(&mut c, IMAP_HELLO).await;
    let (_, _, vm) = soon(h.vm.recv()).await.unwrap();
    // A reset, not a goodbye.
    vm.set_zero_linger().unwrap();
    drop(vm);
    h.no_sessions().await;
    assert_eq!(rest(&mut c).await, "");
}

#[tokio::test]
async fn a_vm_that_cant_be_had_means_try_again() {
    let h = Host::start(quick(), "554 go away\r\n").await;
    // Not a mail server that takes submissions.
    let tcp = h.starttls().await;
    let mut c = h.secure(tcp, NAME).await.unwrap();
    c.write_all(b"EHLO laptop\r\n").await.unwrap();
    assert_eq!(rest(&mut c).await, BUSY);
    drop(c);
    // Doesn't wake; takes for ever to.
    *h.plane.refuse_wake.lock().unwrap() = Some(WakeError::OverQuota("full".into()));
    assert_eq!(rest(&mut h.imaps(NAME).await).await, BYE);
    *h.plane.hold_wake.lock().unwrap() = Some(Arc::default());
    assert_eq!(rest(&mut h.imaps(NAME).await).await, BYE);
    h.no_sessions().await;
}

#[tokio::test]
async fn a_cut_ends_live_sessions_and_those_on_their_way() {
    let mut h = Host::start(quick(), IMAP_HELLO).await;
    let mut live = h.imaps(NAME).await;
    expect(&mut live, IMAP_HELLO).await;
    let _vm = soon(h.vm.recv()).await.unwrap();
    *h.plane.hold_wake.lock().unwrap() = Some(Arc::default());
    let mut waking = h.imaps(NAME).await;
    until(|| h.wakes() == 2).await;
    assert_eq!(h.sessions.cut_vm(VM), 2);
    assert_eq!(rest(&mut live).await, "");
    assert_eq!(rest(&mut waking).await, "");
    h.no_sessions().await;

    // Closed between the first look and the slot: the cut had nobody to tell yet.
    let mut asked = 0;
    *h.plane.answers.lock().unwrap() = Box::new(move |_| {
        asked += 1;
        if asked == 1 {
            shop()
        } else {
            MailLookup::Unknown
        }
    });
    assert_eq!(rest(&mut h.imaps(NAME).await).await, "");
    // An upgrade of the mail VM begun in between is no reason to say nothing.
    let mut asked = 0;
    *h.plane.answers.lock().unwrap() = Box::new(move |_| {
        asked += 1;
        if asked == 1 {
            shop()
        } else {
            MailLookup::TryAgain
        }
    });
    assert_eq!(rest(&mut h.imaps(NAME).await).await, BYE);
    assert_eq!(h.wakes(), 2);
}

/// The mail disk was put back from a copy: its VM starts at the same address, with its queue on hold.
/// Neither the end of the old VM nor a cut hands a session from before on to it, and what the client
/// goes on sending is lost with the session.
#[tokio::test]
async fn a_session_from_before_a_restore_never_gets_to_the_restored_vm() {
    let mut h = Host::start(quick(), IMAP_HELLO).await;
    let mut unheard = h.imaps(NAME).await;
    expect(&mut unheard, IMAP_HELLO).await;
    let (_, _, old) = soon(h.vm.recv()).await.unwrap();
    let mut cut = h.imaps(NAME).await;
    expect(&mut cut, IMAP_HELLO).await;
    let _old_too = soon(h.vm.recv()).await.unwrap();
    // One goes with its VM, which says nothing any more; the other by the host's cut.
    old.set_zero_linger().unwrap();
    drop(old);
    assert_eq!(rest(&mut unheard).await, "");
    until(|| h.sessions.conn_count(VM) == 1).await;
    assert_eq!(h.sessions.cut_vm(VM), 1);
    assert_eq!(rest(&mut cut).await, "");
    h.no_sessions().await;

    // The hold.
    *h.plane.runs.lock().unwrap() = vm_at("127.0.0.1", 2);
    *h.plane.answers.lock().unwrap() = Box::new(|_| MailLookup::TryAgain);
    let _ = unheard.write_all(b"a1 APPEND Sent {5}\r\n").await;
    let _ = cut.write_all(b"a1 APPEND Sent {5}\r\n").await;
    assert_eq!(rest(&mut h.imaps(NAME).await).await, BYE);
    assert!(h.vm.try_recv().is_err());

    // After it only a new connection gets there, and the first bytes are its own.
    *h.plane.answers.lock().unwrap() = Box::new(|_| shop());
    let _ = unheard.write_all(b"a2 NOOP\r\n").await;
    let _ = cut.write_all(b"a2 NOOP\r\n").await;
    let mut new = h.imaps(NAME).await;
    expect(&mut new, IMAP_HELLO).await;
    let (_, _, mut vm) = soon(h.vm.recv()).await.unwrap();
    new.write_all(b"b1 NOOP\r\n").await.unwrap();
    expect(&mut vm, "b1 NOOP\r\n").await;
    assert!(h.vm.try_recv().is_err());
    assert_eq!(h.wakes(), 3);
}

/// A server upgrade: systemd holds the sockets, the old server stops accepting and ends its
/// sessions within the grace, and who connects in between is served by the new one.
#[tokio::test]
async fn an_upgrade_loses_no_new_connection_and_ends_the_old_in_time() {
    let mut held = Vec::new();
    for _ in 0..3 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        held.push(l);
    }
    let handed = |held: &[std::net::TcpListener]| -> Vec<_> {
        held.iter().map(|l| l.try_clone().unwrap()).collect()
    };
    let mut h = Host::start_on(quick(), IMAP_HELLO, handed(&held)).await;
    let mut idle = h.imaps(NAME).await;
    expect(&mut idle, IMAP_HELLO).await;
    let _vm = soon(h.vm.recv()).await.unwrap();
    let mut in_prologue = TcpStream::connect(h.ports[2]).await.unwrap();
    expect(&mut in_prologue, "220 ").await;

    let t = Instant::now();
    h.shutdown.cancel();
    soon(&mut h.serving).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(rest(&mut idle).await, "");
    assert!(!rest(&mut in_prologue).await.contains("220"));
    h.no_sessions().await;

    // Nobody accepts now; the kernel does.
    let waiting = TcpStream::connect(h.ports[0]).await.unwrap();
    h.serve_on(quick(), handed(&held));
    let mut c = h.secure(waiting, NAME).await.unwrap();
    expect(&mut c, IMAP_HELLO).await;
}

/// Where the VM ran when it was woken: an address of its own, on which nobody listens yet.
const FIRST: &str = "127.0.0.3";

/// A client whose VM is at [`FIRST`] and still refuses connections. The socket is that address's,
/// to listen on when the test says so.
async fn retrying() -> (Host, tokio_rustls::client::TlsStream<TcpStream>, TcpSocket) {
    let limits = MailLimits {
        connect: Duration::from_secs(10),
        ..quick()
    };
    let h = Host::start(limits, IMAP_HELLO).await;
    let port = TcpSocket::new_v4().unwrap();
    let at = format!("{FIRST}:{}", h.vm_port);
    port.bind(at.parse().unwrap()).unwrap();
    *h.plane.runs.lock().unwrap() = vm_at(FIRST, 1);
    let client = h.imaps(NAME).await;
    until(|| h.plane.asked.load(Ordering::SeqCst) == 1).await;
    // It has been refused, more than once.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(h.plane.asked.load(Ordering::SeqCst), 1);
    (h, client, port)
}

async fn next(listener: &TcpListener) -> TcpStream {
    soon(listener.accept()).await.unwrap().0
}

/// The VM came up again elsewhere, and another project's has its address: that one learns nothing,
/// not even who the client is.
#[tokio::test]
async fn another_vm_at_the_address_gets_no_byte() {
    let (mut h, mut c, port) = retrying().await;
    *h.plane.runs.lock().unwrap() = vm_at("127.0.0.1", 2);
    let stranger = port.listen(8).unwrap();
    assert_eq!(rest(&mut next(&stranger).await).await, "");
    // The client gets to its own all the same, by another wake.
    expect(&mut c, IMAP_HELLO).await;
    let (_, _, mut vm) = soon(h.vm.recv()).await.unwrap();
    c.write_all(b"a1 LOGIN joe pw\r\n").await.unwrap();
    expect(&mut vm, "a1 LOGIN joe pw\r\n").await;
    assert_eq!(h.wakes(), 2);
}

/// The address alone doesn't tell: between two starts of the VM it may have been anybody's.
#[tokio::test]
async fn a_vm_started_anew_at_its_address_is_connected_to_anew() {
    let (h, mut c, port) = retrying().await;
    *h.plane.runs.lock().unwrap() = vm_at(FIRST, 2);
    let listener = port.listen(8).unwrap();
    assert_eq!(rest(&mut next(&listener).await).await, "");
    let mut vm = next(&listener).await;
    expect(&mut vm, "\r\n\r\n\0\r\nQUIT\n").await;
    vm.write_all(IMAP_HELLO.as_bytes()).await.unwrap();
    expect(&mut c, IMAP_HELLO).await;
    assert_eq!(h.wakes(), 2);
}

#[tokio::test]
async fn a_vm_that_stopped_meanwhile_means_try_again() {
    let (h, mut c, port) = retrying().await;
    *h.plane.runs.lock().unwrap() = None;
    let stranger = port.listen(8).unwrap();
    assert_eq!(rest(&mut next(&stranger).await).await, "");
    assert_eq!(rest(&mut c).await, BYE);
    assert_eq!(h.wakes(), 1);
    h.no_sessions().await;
}

/// Asking has no time of its own, and a cut meanwhile ends the session before a byte is out.
#[tokio::test]
async fn while_the_vm_is_asked_for_a_cut_still_counts_and_so_does_the_clock() {
    for cut in [true, false] {
        let limits = MailLimits {
            connect: Duration::from_millis(if cut { 10_000 } else { 500 }),
            ..quick()
        };
        let mut h = Host::start(limits, IMAP_HELLO).await;
        h.plane.stuck_at.store(2, Ordering::SeqCst);
        let mut c = h.imaps(NAME).await;
        until(|| h.plane.asked.load(Ordering::SeqCst) == 2).await;
        if cut {
            assert_eq!(h.sessions.cut_vm(VM), 1);
        }
        assert_eq!(rest(&mut c).await, if cut { "" } else { BYE });
        h.no_sessions().await;
        assert!(h.vm.try_recv().is_err());
    }
}

/// Design §4.3: the count is the address's and the project's, over all ports, and costs the VM
/// nothing once it is full.
#[tokio::test]
async fn too_many_wrong_passwords_shut_an_address_out_before_the_wake() {
    let h = Host::start(quick(), IMAP_HELLO).await;
    let wrong = |vm: &str, n: u8, times| {
        let who = std::net::IpAddr::from([127, 0, 0, n]).into();
        h.standings
            .wrong_passwords(vm, who, times, tokio::time::Instant::now());
    };
    wrong(VM, 1, 19);
    wrong("blog.mail", 1, 20);
    wrong(VM, 2, 20);
    let mut open = h.imaps_from(1).await.unwrap();
    expect(&mut open, IMAP_HELLO).await;
    assert_eq!(h.wakes(), 1);

    wrong(VM, 1, 1);
    let mut c = h.imaps_from(1).await.unwrap();
    assert_eq!(rest(&mut c).await, BYE);
    let tcp = dial_from(1, h.ports[1]).await.unwrap();
    let mut c = h.secure(tcp, NAME).await.unwrap();
    assert_eq!(rest(&mut c).await, "421 4.3.2 Try again later\r\n");
    let mut c = h.secure(h.starttls().await, NAME).await.unwrap();
    assert_eq!(rest(&mut c).await, "421 4.3.2 Try again later\r\n");
    assert_eq!(h.wakes(), 1);
    assert_eq!(
        h.sessions.conn_count(VM),
        1,
        "the open one, and no slot for the others"
    );

    let mut c = h.imaps_from(3).await.unwrap();
    expect(&mut c, IMAP_HELLO).await;
}
