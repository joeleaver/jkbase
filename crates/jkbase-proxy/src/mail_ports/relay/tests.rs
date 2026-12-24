//! On a paused clock: waiting costs nothing and the deadlines are exact.

use super::*;
use std::sync::atomic::AtomicU32;
use tokio::io::{DuplexStream, duplex};

struct Run {
    client: DuplexStream,
    vm: DuplexStream,
    cut: CancellationToken,
    drain: CancellationToken,
    relay: tokio::task::JoinHandle<(End, Duration, u32)>,
}

fn start() -> Run {
    let (client, a) = duplex(64 * 1024);
    let (vm, b) = duplex(64 * 1024);
    let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
    let (c, d) = (cut.clone(), drain.clone());
    let relay = tokio::spawn(async move {
        let (t, stamps) = (Instant::now(), AtomicU32::new(0));
        let stamp = || {
            stamps.fetch_add(1, Ordering::Relaxed);
            std::future::ready(())
        };
        let end = relay(a, b, &MailLimits::default(), &c, &d, stamp).await;
        (end, t.elapsed(), stamps.into_inner())
    });
    Run {
        client,
        vm,
        cut,
        drain,
        relay,
    }
}

async fn pass(from: &mut DuplexStream, to: &mut DuplexStream, what: &[u8]) {
    from.write_all(what).await.unwrap();
    let mut got = vec![0; what.len()];
    to.read_exact(&mut got).await.unwrap();
    assert_eq!(got, what);
}

const MS: Duration = Duration::from_millis(1);

fn about(took: Duration, secs: f64) {
    let off = (took.as_secs_f64() - secs).abs();
    assert!(off < 0.05, "took {took:?}, not {secs} s");
}

#[tokio::test(start_paused = true)]
async fn bytes_go_both_ways_until_both_sides_close() {
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"a1 IDLE\r\n").await;
    pass(&mut r.vm, &mut r.client, b"+ idling\r\n").await;
    // More than one buffer, whole.
    pass(&mut r.client, &mut r.vm, &[7; 50_000]).await;
    drop((r.client, r.vm));
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Closed);
    about(took, 0.0);
}

/// The VM is gone and the client says nothing: its slot is free soon all the same.
#[tokio::test(start_paused = true)]
async fn a_silent_client_doesnt_outlive_the_vm() {
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"x").await;
    drop(r.vm);
    let mut rest = Vec::new();
    r.client.read_to_end(&mut rest).await.unwrap();
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Closed);
    assert!(took <= Duration::from_millis(5100), "{took:?}");
}

/// A client that has closed its half still gets the rest of the answer, however long that takes
/// as long as it keeps coming.
#[tokio::test(start_paused = true)]
async fn a_half_closed_client_gets_its_answer() {
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"QUIT\r\n").await;
    r.client.shutdown().await.unwrap();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(4)).await;
        pass(&mut r.vm, &mut r.client, b"221 Bye\r\n").await;
    }
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Closed);
    about(took, 25.0);
}

#[tokio::test(start_paused = true)]
async fn silence_ends_it_after_what_imap_allows() {
    let mut r = start();
    // IDLE is asked anew at least every 29 minutes.
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(29 * 60)).await;
        pass(&mut r.client, &mut r.vm, b"DONE\r\n").await;
    }
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Idle);
    about(took, ((3 * 29 + 35) * 60) as f64);
}

#[tokio::test(start_paused = true)]
async fn a_cut_ends_it_at_once() {
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"x").await;
    r.cut.cancel();
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Cut);
    about(took, 0.0);
    assert_eq!(r.client.read(&mut [0; 8]).await.unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_upgrade_ends_a_quiet_session_at_once_and_a_busy_one_soon() {
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"a1 IDLE\r\n").await;
    pass(&mut r.vm, &mut r.client, b"+ idling\r\n").await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    r.drain.cancel();
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Drained);
    about(took, 60.0);

    // A message on its way: it is finished if that takes a moment...
    let mut r = start();
    r.drain.cancel();
    for _ in 0..10 {
        tokio::time::sleep(100 * MS).await;
        pass(&mut r.client, &mut r.vm, b"part of a message").await;
    }
    // The VM is silent while it stores it: cut now, the client would send it all again.
    tokio::time::sleep(Duration::from_secs(1)).await;
    pass(&mut r.vm, &mut r.client, b"250 Stored\r\n").await;
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Drained);
    about(took, 2.5);

    // ...but nobody holds the upgrade up.
    let mut r = start();
    r.drain.cancel();
    while !r.relay.is_finished() {
        let _ = r.client.write_all(b"more").await;
        let _ = r.vm.read(&mut [0; 64]).await;
        tokio::time::sleep(100 * MS).await;
    }
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Drained);
    about(took, 3.0);
}

/// The VM has hung up, and the client doesn't read what it was still sent: neither the host's
/// buffers nor the VM's end may keep the slot.
#[tokio::test(start_paused = true)]
async fn a_client_that_stops_reading_doesnt_keep_its_slot() {
    for (sent, takes) in [(60_000, 60.0), (10, 5.0)] {
        let (_client, a) = duplex(16);
        let (mut vm, b) = duplex(64 * 1024);
        vm.write_all(&vec![1; sent]).await.unwrap();
        drop(vm);
        let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
        let (t, limits) = (Instant::now(), MailLimits::default());
        let end = relay(a, b, &limits, &cut, &drain, || std::future::ready(())).await;
        let want = if sent > 16 { End::Stalled } else { End::Closed };
        assert_eq!(end, want, "{sent}");
        about(t.elapsed(), takes);
    }
}

/// Slow isn't stopped: every buffer it takes gives it the whole time again.
#[tokio::test(start_paused = true)]
async fn a_client_that_reads_slowly_gets_everything() {
    let (mut client, a) = duplex(4096);
    let (mut vm, b) = duplex(64 * 1024);
    vm.write_all(&[1; 60_000]).await.unwrap();
    drop(vm);
    let relay = tokio::spawn(async move {
        let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
        let limits = MailLimits::default();
        relay(a, b, &limits, &cut, &drain, || std::future::ready(())).await
    });
    let mut got = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        match client.read(&mut [0; 4096]).await.unwrap() {
            0 => break,
            n => got += n,
        }
    }
    assert_eq!(got, 60_000);
    drop(client);
    assert_eq!(relay.await.unwrap(), End::Closed);
}

/// A peer that takes nothing more can't hold the goodbye up.
#[tokio::test(start_paused = true)]
async fn a_stuck_peer_doesnt_delay_the_end() {
    let (_client, a) = duplex(16);
    let (mut vm, b) = duplex(64 * 1024);
    vm.write_all(&[1; 60_000]).await.unwrap();
    let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
    drain.cancel();
    let t = Instant::now();
    let limits = MailLimits::default();
    let end = relay(a, b, &limits, &cut, &drain, || std::future::ready(())).await;
    assert_eq!(end, End::Drained);
    assert!(t.elapsed() <= Duration::from_secs(4), "{:?}", t.elapsed());
}

#[tokio::test(start_paused = true)]
async fn only_traffic_counts_as_activity() {
    let mut r = start();
    tokio::time::sleep(Duration::from_secs(100)).await;
    // Many bytes within one interval: one stamp.
    for _ in 0..10 {
        pass(&mut r.client, &mut r.vm, b"x").await;
        tokio::time::sleep(MS).await;
    }
    tokio::time::sleep(Duration::from_secs(300)).await;
    r.cut.cancel();
    assert_eq!(r.relay.await.unwrap().2, 1);
}
