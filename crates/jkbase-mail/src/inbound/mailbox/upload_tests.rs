//! Against a socket whose other end sees the bytes.

use super::*;
use crate::inbound::policy::{DELIVER_TIMEOUT, InboundPolicy, UdsInboundPolicy};
use crate::policy::PolicyError;
use jkbase_common::mail_inbound::{DeliverMeta, DeliverResponse, MailboxTarget};
use std::io::Write as _;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{Duration, Instant};

fn meta() -> DeliverMeta {
    DeliverMeta {
        in_id: "in_01".into(),
        project_id: "p".into(),
        recipient: "a@b.test".into(),
        envelope_from: String::new(),
        auth_results: "mx; none".into(),
        remote_ip: "192.0.2.1".into(),
        body_sha256: "00".into(),
        mailbox: Some(MailboxTarget {
            mbx_id: "mbx-1".into(),
            mailbox_id: "mb-1".into(),
        }),
        body_lost: false,
    }
}

struct Wire {
    dir: tempfile::TempDir,
    listener: UnixListener,
    policy: UdsInboundPolicy,
}

fn wire() -> Wire {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    Wire {
        listener: UnixListener::bind(&sock).unwrap(),
        policy: UdsInboundPolicy::new(sock),
        dir,
    }
}

impl Wire {
    fn file(&self, bytes: &[u8]) -> std::path::PathBuf {
        let path = self.dir.path().join("in_01");
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

/// The request's head, up to its blank line, and the length it promises.
async fn head(c: &mut UnixStream) -> (String, usize) {
    let mut got = Vec::new();
    while !got.ends_with(b"\r\n\r\n") {
        got.push(c.read_u8().await.unwrap());
    }
    let text = String::from_utf8(got).unwrap();
    let n = promised(&text);
    (text, n)
}

fn promised(head: &str) -> usize {
    let (_, n) = head.split_once("content-length: ").unwrap();
    n.lines().next().unwrap().parse().unwrap()
}

fn message(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn a_message_arrives_whole_with_its_length_said_first() {
    for len in [0, 1, PIECE - 1, PIECE, PIECE + 1, 10 * PIECE + 7] {
        let w = wire();
        let sent = message(len);
        let m = Spooled::open(&w.file(&sent), len as u64).await.unwrap();
        let trouble = m.trouble();
        let server = async {
            let (mut c, _) = w.listener.accept().await.unwrap();
            let (text, n) = head(&mut c).await;
            assert!(!text.contains("transfer-encoding"), "{text}");
            let mut body = vec![0; n];
            c.read_exact(&mut body).await.unwrap();
            let answer = "HTTP/1.1 200 OK\r\ncontent-length: 23\r\n\r\n{\"outcome\":\"delivered\"}";
            c.write_all(answer.as_bytes()).await.unwrap();
            body
        };
        let meta = meta();
        let (said, body) = tokio::join!(w.policy.deliver_spooled(&meta, m), server);
        assert_eq!(said.unwrap(), DeliverResponse::Delivered, "{len}");
        assert_eq!(body, crate::inbound::policy::deliver_body(&meta, &sent));
        assert!(trouble.get().is_none());
    }
}

/// The server never gets as many bytes as it was promised, so it can't take what it has for whole.
/// If the file fails before the connection first writes, it gets nothing, not even the head.
#[tokio::test]
async fn a_file_that_changes_breaks_the_request_off() {
    let len = 5 * PIECE;
    type Change = fn(&mut std::fs::File);
    let shorter: Change = |f| f.set_len(4 * PIECE as u64 + 9).unwrap();
    let empty: Change = |f| f.set_len(0).unwrap();
    let longer: Change = |f| f.write_all(b"x").unwrap();
    for (what, change) in [("shorter", shorter), ("empty", empty), ("longer", longer)] {
        let w = wire();
        let path = w.file(&message(len));
        let m = Spooled::open(&path, len as u64).await.unwrap();
        let trouble = m.trouble();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        change(&mut f);
        let server = async {
            let (mut c, _) = w.listener.accept().await.unwrap();
            let mut all = Vec::new();
            let _ = c.read_to_end(&mut all).await;
            all
        };
        let meta = meta();
        let (said, all) = tokio::join!(w.policy.deliver_spooled(&meta, m), server);
        assert!(matches!(said, Err(PolicyError::Retryable(_))), "{what}");
        if let Some(end) = all.windows(4).position(|w| w == b"\r\n\r\n") {
            let promised = promised(std::str::from_utf8(&all[..end]).unwrap());
            let got = all.len() - end - 4;
            assert!(got < promised, "{what}: {got} of {promised}");
        }
        assert!(trouble.get().is_some(), "{what}");
    }
}

#[tokio::test]
async fn a_file_of_another_length_is_not_opened() {
    let w = wire();
    let path = w.file(b"abc");
    for size in [0, 2, 4] {
        let e = Spooled::open(&path, size).await.err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}

/// A server that stops reading stops the file being read, until the one time limit cuts it all.
#[tokio::test(start_paused = true)]
async fn a_server_that_stops_reading_costs_no_memory_and_is_cut() {
    let w = wire();
    let len = 16 << 20;
    let m = Spooled::open(&w.file(&message(len)), len as u64)
        .await
        .unwrap();
    // The same open file, so the same place in it.
    let mut place = m.file.try_clone().await.unwrap();
    let began = Instant::now();
    let server = async {
        let (mut c, _) = w.listener.accept().await.unwrap();
        head(&mut c).await;
        tokio::time::sleep(DELIVER_TIMEOUT - Duration::from_secs(1)).await;
        let read = place.stream_position().await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut rest = Vec::new();
        let _ = c.read_to_end(&mut rest).await;
        (read, rest.len())
    };
    let meta = meta();
    let (said, (read, got)) = tokio::join!(w.policy.deliver_spooled(&meta, m), server);
    assert!(matches!(said, Err(PolicyError::Retryable(_))));
    assert!(began.elapsed() < DELIVER_TIMEOUT + Duration::from_secs(5));
    assert!(read < 2 << 20, "{read} bytes read of the file");
    assert!(got < 2 << 20, "the connection ended with the call");
}
