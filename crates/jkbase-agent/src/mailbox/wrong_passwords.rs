//! Wrong passwords at the mail ports, for the host to count (design §4.3). Only the mail server
//! knows them: the host passes the sessions on unread. It says each in its log, which it writes
//! to standard error, as one line that names the client's address and port. It has them from the host's
//! PROXY header.
//!
//! Kept are those two and nothing else: the names people type may be anything, passwords too.
//!
//! Calendars and contacts aren't in here: there the host sees the refusal itself.

use jkbase_common::mailbox::{WrongPassword, WrongPasswords};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Mutex;

/// Apart from the log's lines, which one client can push out with its own noise.
#[derive(Default)]
pub(crate) struct Ring(Mutex<Rows>);

#[derive(Default)]
struct Rows {
    seq: u64,
    rows: VecDeque<WrongPassword>,
}

impl Ring {
    pub fn push(&self, client: SocketAddr) {
        let mut inner = self.0.lock().unwrap();
        inner.seq += 1;
        let seq = inner.seq;
        if inner.rows.len() >= WrongPasswords::MAX_ROWS {
            inner.rows.pop_front();
        }
        inner.rows.push_back(WrongPassword { seq, client });
    }

    /// Those after `seq`, for the host's next question.
    pub fn since(&self, seq: u64, boot_id: &str) -> WrongPasswords {
        let inner = self.0.lock().unwrap();
        let rows = inner.rows.iter().filter(|r| r.seq > seq);
        WrongPasswords {
            boot_id: boot_id.to_string(),
            rows: rows.cloned().collect(),
        }
    }
}

/// The mail ports' listeners in the layer's settings. The port in an event is no help: it is the one
/// in the host's PROXY header.
const LISTENERS: [&str; 2] = ["imap", "submission"];
/// The one value in quotes that is kept: it is the settings', not a client's.
const LISTENER: &[u8] = b"listenerId = ";

/// Of one line, what isn't in quotes. An event's line is far shorter.
const MAX_FRAME: usize = 4096;

/// Follows the mail server's log, in pieces of any size.
///
/// What a client sent stands in quotes in it, with quotes, backslashes and line breaks escaped. It
/// is dropped before anything is read, or a user name could be written as a second address, or be
/// so long that the real one is cut off.
#[derive(Default)]
pub(crate) struct Reader {
    frame: Vec<u8>,
    quoted: bool,
    escaped: bool,
    kept: bool,
}

impl Reader {
    pub fn read(&mut self, output: &[u8], mut wrong_password_from: impl FnMut(SocketAddr)) {
        for &b in output {
            match b {
                b'\n' => {
                    let line = std::mem::take(self);
                    if let Some(client) = wrong_password(&String::from_utf8_lossy(&line.frame)) {
                        wrong_password_from(client);
                    }
                }
                _ if self.escaped => self.escaped = false,
                b'\\' if self.quoted => self.escaped = true,
                b'"' => {
                    self.quoted = !self.quoted;
                    self.kept = self.quoted && self.frame.ends_with(LISTENER);
                }
                _ if self.quoted && !self.kept => {}
                _ if self.frame.len() >= MAX_FRAME => {}
                _ => self.frame.push(b),
            }
        }
    }
}

/// `<time> WARN <words> (<event>) <key> = <value>, …`, without what was in quotes but the listener.
fn wrong_password(frame: &str) -> Option<SocketAddr> {
    let (head, values) = frame.split_once(") ")?;
    let (_, event) = head.rsplit_once('(')?;
    let refused = match event {
        "auth.failed" => true,
        // IMAP's last one in a session, instead of the other. Submission says this after the other,
        // and then without a cause.
        "auth.too-many-attempts" => {
            values.contains("causedBy = Authentication failed (auth.failed)")
        }
        _ => false,
    };
    // The first of its name: a cause, with values of its own, comes after the session's.
    let value = |key: &str| {
        let mut all = values.split(", ");
        all.find_map(|v| v.strip_prefix(key)?.strip_prefix(" = "))
    };
    if !refused || !LISTENERS.contains(&value("listenerId")?) {
        return None;
    }
    let ip = value("remoteIp")?.trim_end().parse().ok()?;
    let port = value("remotePort")?.trim_end().parse().ok()?;
    Some(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str =
        r#"listenerId = "imap", localPort = 993, remoteIp = 192.0.2.7, remotePort = 4000"#;

    fn said(event: &str, values: &str) -> String {
        format!("2026-12-25T10:00:00Z WARN Words of it ({event}) {values}\n")
    }

    fn read_in(output: &[u8], piece: usize) -> Vec<SocketAddr> {
        let (mut reader, mut from) = (Reader::default(), Vec::new());
        for piece in output.chunks(piece) {
            reader.read(piece, |a| from.push(a));
        }
        from
    }

    fn read(output: &str) -> Vec<String> {
        let from = read_in(output.as_bytes(), 65536);
        assert_eq!(read_in(output.as_bytes(), 1), from, "in pieces of a byte");
        assert!(from.iter().all(|c| c.port() == 4000));
        from.iter().map(|c| c.ip().to_string()).collect()
    }

    #[test]
    fn a_wrong_password_at_either_port_is_one() {
        let imap = said(
            "auth.failed",
            &format!(r#"{SESSION}, accountName = "a@b.test", id = "a1""#),
        );
        let smtp = imap
            .replace("\"imap\"", "\"submission\"")
            .replace("192.0.2.7", "2001:db8::7");
        assert_eq!(
            read(&format!("{imap}{smtp}{imap}")),
            ["192.0.2.7", "2001:db8::7", "192.0.2.7"]
        );
        // The address may be the last value.
        let last = said(
            "auth.failed",
            "listenerId = \"imap\", remotePort = 4000, remoteIp = 192.0.2.7",
        );
        assert_eq!(read(&last), ["192.0.2.7"]);
        // Not yet a whole line.
        assert!(read(imap.trim_end()).is_empty());
    }

    #[test]
    fn the_last_one_in_a_session_is_counted_once() {
        let cause = "causedBy = Authentication failed (auth.failed) { remoteIp = 192.0.2.9 }";
        let imap = said("auth.too-many-attempts", &format!("{SESSION}, {cause}"));
        assert_eq!(read(&imap), ["192.0.2.7"], "the session's address");
        // Submission has said `auth.failed` for it already.
        assert!(
            read(&said(
                "auth.too-many-attempts",
                &SESSION.replace("\"imap\"", "\"submission\"")
            ))
            .is_empty()
        );
    }

    #[test]
    fn nothing_else_is_one() {
        for event in [
            "auth.success",
            "auth.error",
            "auth.failed-not",
            "imap.error",
        ] {
            assert!(read(&said(event, SESSION)).is_empty(), "{event}");
        }
        for values in [
            // The host sees those itself.
            SESSION.replace("\"imap\"", "\"http\""),
            SESSION.replace("listenerId", "otherId"),
            SESSION.replace("remoteIp", "otherIp"),
            SESSION.replace("192.0.2.7", "nowhere"),
            SESSION.replace("remotePort", "otherPort"),
            SESSION.replace("4000", "70000"),
            String::new(),
        ] {
            assert!(read(&said("auth.failed", &values)).is_empty(), "{values}");
        }
        assert!(read("\n\n) (\n(auth.failed)\n\"\\\n").is_empty());
    }

    #[test]
    fn a_name_cant_pass_for_an_address_or_hide_it() {
        let forged = r#"\", remoteIp = 203.0.113.1, x = \"\\"#;
        let line = format!(
            r#"(auth.failed) listenerId = "imap", accountName = "{forged}", remoteIp = 192.0.2.7, remotePort = 4000"#
        );
        assert_eq!(read(&format!("t WARN w {line}\n")), ["192.0.2.7"]);
        // One so long that the log cuts the line within it, with a line of its own at the cut.
        let long = "x".repeat(65536)
            + r#"t WARN w (auth.failed) listenerId = \"imap\", remoteIp = 203.0.113.1"#;
        let line = format!(
            r#"(auth.failed) listenerId = "imap", accountName = "{long}", remoteIp = 192.0.2.7, remotePort = 4000"#
        );
        assert_eq!(read(&format!("t WARN w {line}\n")), ["192.0.2.7"]);
        let other = said(
            "imap.error",
            &format!(r#"{SESSION}, details = "(auth.failed) {long}""#),
        );
        assert!(read(&other).is_empty());
    }

    #[test]
    fn an_endless_line_is_not_kept() {
        let mut reader = Reader::default();
        for _ in 0..100 {
            reader.read(&[b'x'; 65536], |_| panic!("none"));
        }
        assert_eq!(reader.frame.len(), MAX_FRAME);
        // The next line is read as ever.
        let mut from = Vec::new();
        let next = format!("\n{}", said("auth.failed", SESSION));
        reader.read(next.as_bytes(), |a| from.push(a));
        assert_eq!(from.len(), 1);
    }

    #[tokio::test]
    async fn the_host_is_told_those_it_hasnt_heard() {
        use http_body_util::BodyExt;
        let sink = crate::log_sink::LogSink::new();
        for n in 1..=3u8 {
            sink.wrong_passwords.push(([192, 0, 2, n], 4000).into());
        }
        for (query, want) in [("?since=1", 2), ("?since=3", 0), ("?since=-1", 3), ("", 3)] {
            let uri = format!("/_jkbase/wrong-passwords{query}").parse().unwrap();
            let answer = crate::http::wrong_passwords_response(&sink, &uri);
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            let said: WrongPasswords = serde_json::from_slice(&body).unwrap();
            assert_eq!(said.boot_id, sink.boot_id());
            assert_eq!(said.rows.len(), want, "{query}");
        }
    }

    #[test]
    fn the_ring_keeps_the_last_and_gives_each_once() {
        let ring = Ring::default();
        assert!(ring.since(0, "b").rows.is_empty());
        for n in 0..600u32 {
            ring.push((n.to_be_bytes(), 4000).into());
        }
        let all = ring.since(0, "b");
        assert_eq!(all.boot_id, "b");
        assert_eq!(all.rows.len(), WrongPasswords::MAX_ROWS);
        assert_eq!(all.rows[0].seq, 600 - 512 + 1);
        let new = ring.since(599, "b").rows;
        assert_eq!(
            new,
            [WrongPassword {
                seq: 600,
                client: "0.0.2.87:4000".parse().unwrap()
            }]
        );
        assert!(ring.since(600, "b").rows.is_empty());
        assert!(ring.since(u64::MAX, "b").rows.is_empty());
    }
}
