//! On a paused clock: waiting costs nothing and the deadlines are exact.

use super::*;
use std::pin::Pin;
use std::sync::atomic::AtomicU32;
use std::task::{Context, Poll};
use tokio::io::{DuplexStream, ReadBuf, duplex};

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

    // Nor does what the VM tells of its own accord make it wait for more.
    let mut r = start();
    pass(&mut r.client, &mut r.vm, b"a1 IDLE\r\n").await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    pass(&mut r.vm, &mut r.client, b"* 5 EXISTS\r\n").await;
    r.drain.cancel();
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Drained);
    about(took, 60.5);

    // A message on its way: it is finished if that takes a moment...
    let mut r = start();
    r.drain.cancel();
    for _ in 0..10 {
        tokio::time::sleep(100 * MS).await;
        pass(&mut r.client, &mut r.vm, b"part of a message").await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    pass(&mut r.vm, &mut r.client, b"250 Stored\r\n").await;
    let (end, took, _) = r.relay.await.unwrap();
    assert_eq!(end, End::Drained);
    about(took, 3.0);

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

/// The VM is silent while it stores a message: cut then, the client would send it all again. The
/// time for the answer runs from the upgrade, however long ago the message ended.
#[tokio::test(start_paused = true)]
async fn an_upgrade_waits_for_the_answer_to_a_message() {
    for before in [0, 3200, 60_000] {
        let mut r = start();
        pass(&mut r.client, &mut r.vm, b"the end\r\n.\r\n").await;
        tokio::time::sleep(before * MS).await;
        r.drain.cancel();
        tokio::time::sleep(2900 * MS).await;
        pass(&mut r.vm, &mut r.client, b"250 Stored\r\n").await;
        let (end, took, _) = r.relay.await.unwrap();
        assert_eq!(end, End::Drained);
        about(took, f64::from(before) / 1000.0 + 3.0);
    }
}

/// Commands sent in one go: the reply to the first is not the answer to the message.
#[tokio::test(start_paused = true)]
async fn an_earlier_reply_isnt_taken_for_the_answer() {
    for before in [0, 2500] {
        let mut r = start();
        tokio::time::sleep(Duration::from_secs(60)).await;
        pass(&mut r.client, &mut r.vm, b"MAIL, RCPT, BDAT LAST").await;
        pass(&mut r.vm, &mut r.client, b"250 Sender ok\r\n").await;
        tokio::time::sleep(before * MS).await;
        r.drain.cancel();
        tokio::time::sleep(2900 * MS).await;
        pass(&mut r.vm, &mut r.client, b"250 Stored\r\n").await;
        assert_eq!(r.relay.await.unwrap().0, End::Drained);
    }
}

/// The answer has left the VM, but the client is slow to take it: it still gets all of it.
#[tokio::test(start_paused = true)]
async fn an_upgrade_doesnt_cut_an_answer_in_half() {
    let (mut client, a) = duplex(16);
    let (mut vm, b) = duplex(64 * 1024);
    let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
    let d = drain.clone();
    let relay = tokio::spawn(async move {
        let limits = MailLimits::default();
        relay(a, b, &limits, &cut, &d, || std::future::ready(())).await
    });
    pass(&mut client, &mut vm, b"DATA").await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    vm.write_all(&[1; 100]).await.unwrap();
    // The relay has it in hand by then.
    tokio::time::sleep(MS).await;
    drain.cancel();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut got = Vec::new();
    client.read_to_end(&mut got).await.unwrap();
    assert_eq!(got.len(), 100);
    assert_eq!(relay.await.unwrap(), End::Drained);
}

/// A client whose TLS can't be closed, because it takes no more bytes.
struct NeverCloses(DuplexStream);

impl AsyncRead for NeverCloses {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for NeverCloses {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_that_cant_be_closed_doesnt_keep_its_slot() {
    let (_client, a) = duplex(1024);
    let (vm, b) = duplex(1024);
    drop(vm);
    let (cut, drain) = (CancellationToken::new(), CancellationToken::new());
    let (t, limits) = (Instant::now(), MailLimits::default());
    let stamp = || std::future::ready(());
    let end = relay(NeverCloses(a), b, &limits, &cut, &drain, stamp).await;
    assert_eq!(end, End::Stalled);
    // `linger`, then the goodbye.
    about(t.elapsed(), 6.0);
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
