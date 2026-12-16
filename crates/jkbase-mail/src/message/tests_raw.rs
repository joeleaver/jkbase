//! §8 policy tests for raw sends: the strict header parser and the normalisation (P0-MAIL-2).

use super::tests::{MID, NOW, invalid_msg, req};
use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

const BODY: &str = "MIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nhello\r\n";

fn raw_req(msg: &[u8]) -> SendRequest {
    req(json!({ "to": ["rcpt@x.example"], "raw": STANDARD.encode(msg) }))
}

fn run(msg: &str) -> Result<Prepared, MessageError> {
    prepare(&raw_req(msg.as_bytes()), MID, NOW)
}

fn ok(msg: &str) -> Prepared {
    run(msg).unwrap_or_else(|e| panic!("expected Ok, got {e}"))
}

fn out(p: &Prepared) -> String {
    String::from_utf8(p.bytes.clone()).unwrap()
}

fn msg(headers: &str) -> String {
    format!("{headers}{BODY}")
}

#[test]
fn raw_minimal_round_trip() {
    let m = msg("From: Acme <noreply@acme.example>\r\nTo: a@x.example\r\nSubject: hi\r\n");
    let p = ok(&m);
    assert_eq!(p.from, "noreply@acme.example");
    assert_eq!(p.sender, None);
    assert_eq!(p.recipients, vec!["rcpt@x.example"]);
    let o = out(&p);
    assert!(
        o.starts_with("From: Acme <noreply@acme.example>\r\nTo: a@x.example\r\nSubject: hi\r\n")
    );
    assert!(o.contains("Message-ID: <01jk7example@acme.example>\r\n"));
    assert!(o.contains("Date: Mon, 15 Dec 2025 12:00:00 +0000\r\n"));
    assert!(o.ends_with("\r\n\r\nhello\r\n"));
}

#[test]
fn raw_keeps_one_well_formed_message_id_and_date() {
    let m = msg(
        "Date: Tue, 1 Dec 2026 00:00:00 +0000\r\nFrom: a@acme.example\r\nMessage-ID: <x.1@acme.example>\r\n",
    );
    let o = out(&ok(&m));
    assert_eq!(o.matches("Message-ID:").count(), 1);
    assert!(o.contains("Message-ID: <x.1@acme.example>\r\n"));
    assert_eq!(o.matches("Date:").count(), 1);
    assert!(o.starts_with("Date: Tue, 1 Dec 2026"));
}

#[test]
fn raw_replaces_bad_or_duplicate_message_ids() {
    for mids in [
        "Message-ID: not-an-id\r\n",
        "Message-ID: <a@b.example> <c@d.example>\r\n",
        "Message-ID: <a@b.example>\r\nmessage-id: <c@d.example>\r\n",
        "Message-ID: <a b@c.example>\r\n",
    ] {
        let o = out(&ok(&msg(&format!("From: a@acme.example\r\n{mids}"))));
        let lower = o.to_ascii_lowercase();
        assert_eq!(lower.matches("message-id:").count(), 1, "{mids:?}\n{o}");
        assert!(
            o.contains("Message-ID: <01jk7example@acme.example>\r\n"),
            "{mids:?}"
        );
    }
}

#[test]
fn raw_body_passes_through_unchanged() {
    // A body with bare LFs, a header-looking line and non-UTF-8 bytes is the tenant's business.
    let mut m = b"From: a@acme.example\r\n\r\n".to_vec();
    let body: &[u8] = b"line1\nX-SES-TENANT: evil\r\nFrom: x@evil.example\r\n\xff\xfe\r\n";
    m.extend_from_slice(body);
    let p = prepare(&raw_req(&m), MID, NOW).unwrap();
    assert!(p.bytes.ends_with(body));
    assert_eq!(p.from, "a@acme.example");
}

#[test]
fn raw_from_rules() {
    // Exactly one From, one mailbox.
    let e = invalid_msg(run(&msg("To: a@x.example\r\n")));
    assert!(e.contains("no From"), "{e}");
    let e = invalid_msg(run(&msg(
        "From: a@acme.example\r\nFROM: b@acme.example\r\n",
    )));
    assert!(e.contains("more than one From"), "{e}");
    for (from, want) in [
        ("a@acme.example, b@acme.example", "more than one mailbox"),
        (
            "A <a@acme.example>, B <b@acme.example>",
            "more than one mailbox",
        ),
        ("team: a@acme.example;", "group syntax"),
        ("undisclosed-recipients:;", "group syntax"),
        ("a@acme.example (Acme)", "comment"),
        ("=?utf-8?q?a?=@acme.example", "encoded-word"),
        ("<@relay.example:a@acme.example>", "route"),
        ("", "empty"),
    ] {
        let e = invalid_msg(run(&msg(&format!("From: {from}\r\n"))));
        assert!(
            e.starts_with("raw: From") && e.contains(want),
            "{from:?}: {e}"
        );
        // The error names the header, never its value.
        assert!(from.is_empty() || !e.contains(from), "{e}");
    }
}

#[test]
fn raw_display_name_is_never_the_address() {
    let p = ok(&msg("From: \"a@good.example\" <x@evil.example>\r\n"));
    assert_eq!(p.from, "x@evil.example");
    let p = ok(&msg(
        "From: =?utf-8?q?a=40good.example?= <x@evil.example>\r\n",
    ));
    assert_eq!(p.from, "x@evil.example");
}

#[test]
fn raw_folded_from_is_unfolded_for_parsing() {
    let p = ok(&msg("From: Acme\r\n <noreply@acme.example>\r\n"));
    assert_eq!(p.from, "noreply@acme.example");
    assert!(out(&p).starts_with("From: Acme\r\n <noreply@acme.example>\r\n"));
    // A second mailbox hidden on a continuation line is still a second mailbox.
    let e = invalid_msg(run(&msg("From: a@acme.example,\r\n b@evil.example\r\n")));
    assert!(e.contains("more than one mailbox"), "{e}");
}

#[test]
fn raw_non_ascii_from_refused() {
    let m = b"From: Caf\xc3\xa9 <a@acme.example>\r\n\r\n";
    let e = invalid_msg(prepare(&raw_req(m), MID, NOW));
    assert!(e.contains("non-ASCII"), "{e}");
    let m = b"From: \xff <a@acme.example>\r\n\r\n";
    assert!(prepare(&raw_req(m), MID, NOW).is_err());
}

#[test]
fn raw_sender_rules() {
    let p = ok(&msg(
        "From: a@acme.example\r\nSender: Ops <ops@acme.example>\r\n",
    ));
    assert_eq!(p.sender.as_deref(), Some("ops@acme.example"));
    let e = invalid_msg(run(&msg(
        "From: a@acme.example\r\nSender: s@acme.example\r\nsender: t@evil.example\r\n",
    )));
    assert!(e.contains("more than one Sender"), "{e}");
    let e = invalid_msg(run(&msg(
        "From: a@acme.example\r\nSender: s@acme.example, t@evil.example\r\n",
    )));
    assert!(e.starts_with("raw: Sender"), "{e}");
}

#[test]
fn raw_strips_provider_control_and_envelope_headers() {
    let m = msg(concat!(
        "X-SES-TENANT: prj-other-tx\r\n",
        "From: a@acme.example\r\n",
        "x-ses-configuration-set: prj-other-tx\r\n",
        "X-SES-MESSAGE-TAGS: a=b\r\n",
        "X-Ses-Source-Arn: arn:aws:ses:x\r\n",
        "Bcc: hidden@secret.example\r\n",
        "BCC: other@secret.example\r\n",
        "Return-Path: <bounce@evil.example>\r\n",
        "Jkbase-Mail-From: x@evil.example\r\n",
        "DKIM-Signature: v=1; d=acme.example; b=abc\r\n",
        "X-SESSION: kept\r\n",
        "Subject: hi\r\n",
    ));
    let o = out(&ok(&m));
    let lower = o.to_ascii_lowercase();
    for gone in [
        "x-ses-",
        "bcc",
        "secret.example",
        "return-path",
        "jkbase-",
        "dkim-signature",
        "prj-other",
    ] {
        assert!(!lower.contains(gone), "{gone} must be absent:\n{o}");
    }
    // `X-SESSION` isn't `X-SES-*`.
    assert!(o.contains("X-SESSION: kept\r\n"));
    assert!(o.starts_with("From: a@acme.example\r\nX-SESSION: kept\r\nSubject: hi\r\n"));
}

#[test]
fn raw_folded_stripped_header_leaves_no_orphan_line() {
    let m = msg(concat!(
        "From: a@acme.example\r\n",
        "X-SES-MESSAGE-TAGS: a=b,\r\n",
        " c=d,\r\n",
        "\tX-SES-TENANT: prj-other-tx\r\n",
        "Subject: hi\r\n",
    ));
    let o = out(&ok(&m));
    assert!(
        o.starts_with("From: a@acme.example\r\nSubject: hi\r\n"),
        "{o}"
    );
    assert!(!o.to_ascii_lowercase().contains("x-ses"));
    assert!(!o.contains("c=d"));
    assert!(!o.contains("prj-other"));
}

#[test]
fn raw_framing_refusals() {
    for (m, want) in [
        ("From: a@acme.example\nSubject: x\r\n\r\nbody", "bare LF"),
        ("From: a@acme.example\r\nSubject: x\n\r\nbody", "bare LF"),
        ("From: a@acme.example\rSubject: x\r\n\r\nbody", "bare CR"),
        ("From: a@acme.example\r\n\nbody", "bare LF"),
        ("From : a@acme.example\r\n\r\n", "malformed"),
        ("From\t: a@acme.example\r\n\r\n", "malformed"),
        ("From: a@acme.example\r\nX Foo: y\r\n\r\n", "malformed"),
        ("From: a@acme.example\r\n: y\r\n\r\n", "malformed"),
        ("From: a@acme.example\r\nno colon here\r\n\r\n", "no colon"),
        (" From: a@acme.example\r\n\r\n", "continuation"),
        (
            "From: a@acme.example\r\nSubject: x\r\n \r\nX-SES-TENANT: t\r\n\r\n",
            "blank",
        ),
        ("From: a@acme.example\r\nSubject: x\r\n\t\r\n\r\n", "blank"),
        ("From: a@acme.example", "not terminated"),
        ("From: a@acme.example\r\nSubject: x", "not terminated"),
        ("\r\nbody only", "no headers"),
        ("", "no headers"),
        ("From: a@acme.example\r\nX-A: a\0b\r\n\r\n", "NUL"),
    ] {
        let e = invalid_msg(run(m));
        assert!(e.contains(want), "{m:?}: {e}");
    }
    // Non-ASCII in a header name.
    let e = invalid_msg(prepare(
        &raw_req(b"From: a@acme.example\r\nX-\xc3\xa9: v\r\n\r\n"),
        MID,
        NOW,
    ));
    assert!(e.contains("malformed"), "{e}");
}

#[test]
fn raw_line_length_limit() {
    let ok_line = format!("X-Long: {}\r\n", "v".repeat(998 - 8));
    assert!(run(&msg(&format!("From: a@acme.example\r\n{ok_line}"))).is_ok());
    let long = format!("X-Long: {}\r\n", "v".repeat(998 - 7));
    let e = invalid_msg(run(&msg(&format!("From: a@acme.example\r\n{long}"))));
    assert!(e.contains("998"), "{e}");
    // A long continuation line counts too.
    let long_cont = format!("X-Long: a\r\n {}\r\n", "v".repeat(998));
    assert!(run(&msg(&format!("From: a@acme.example\r\n{long_cont}"))).is_err());
}

#[test]
fn raw_no_body_handling() {
    // Ends with the blank line: empty body.
    let p = ok("From: a@acme.example\r\nSubject: x\r\n\r\n");
    assert!(out(&p).ends_with("\r\n\r\n"));
    // Headers end at EOF after a CRLF: accepted, and the blank line is added.
    let p = ok("From: a@acme.example\r\nSubject: x\r\n");
    let o = out(&p);
    assert!(o.ends_with("+0000\r\n\r\n"), "{o:?}");
    assert_eq!(o.matches("\r\n\r\n").count(), 1);
}

#[test]
fn raw_is_exclusive_with_built_fields() {
    let raw = STANDARD.encode(msg("From: a@acme.example\r\n"));
    for (k, v) in [
        ("from", json!("a@acme.example")),
        ("cc", json!(["c@x.example"])),
        ("bcc", json!(["c@x.example"])),
        ("reply_to", json!("r@x.example")),
        ("subject", json!("s")),
        ("text", json!("t")),
        ("html", json!("h")),
        ("headers", json!({"X-A": "b"})),
    ] {
        let mut v2 = json!({ "to": ["r@x.example"], "raw": raw });
        v2[k] = v;
        let e = invalid_msg(prepare(&req(v2), MID, NOW));
        assert!(e.contains(k) && e.contains("raw"), "{k}: {e}");
    }
    // `stream` is carried, not message content.
    let r = req(json!({ "to": ["r@x.example"], "raw": raw, "stream": "transactional" }));
    assert!(prepare(&r, MID, NOW).is_ok());
}

#[test]
fn raw_needs_envelope_recipients() {
    let raw = STANDARD.encode(msg("From: a@acme.example\r\nTo: h@x.example\r\n"));
    let e = invalid_msg(prepare(&req(json!({ "raw": raw })), MID, NOW));
    assert!(e.contains("to"), "{e}");
    // Header To is never read as the envelope.
    let p = prepare(
        &req(json!({ "to": ["E <e@y.example>", "E@Y.example"], "raw": raw })),
        MID,
        NOW,
    )
    .unwrap();
    assert_eq!(p.recipients, vec!["e@y.example"]);
    let many: Vec<String> = (0..51).map(|i| format!("r{i}@x.example")).collect();
    let e = invalid_msg(prepare(&req(json!({ "to": many, "raw": raw })), MID, NOW));
    assert!(e.contains("recipients"), "{e}");
    let e = invalid_msg(prepare(
        &req(json!({ "to": ["nope"], "raw": raw })),
        MID,
        NOW,
    ));
    assert!(e.starts_with("to[0]:"), "{e}");
}

#[test]
fn raw_base64_handling() {
    let enc = STANDARD.encode(msg("From: a@acme.example\r\n"));
    let r = req(json!({ "to": ["r@x.example"], "raw": format!("\n  {enc}\r\n ") }));
    assert!(prepare(&r, MID, NOW).is_ok());
    for bad in ["!!!!", "Zm9v YmFy", "Zm9vYg"] {
        let r = req(json!({ "to": ["r@x.example"], "raw": bad }));
        assert!(
            invalid_msg(prepare(&r, MID, NOW)).contains("base64"),
            "{bad}"
        );
    }
}

#[test]
fn raw_too_large() {
    // Refused from the encoded length alone, before decoding.
    let huge = "A".repeat((MAX_MESSAGE_BYTES as usize / 3 + 1) * 4);
    let r = req(json!({ "to": ["r@x.example"], "raw": huge }));
    assert!(matches!(prepare(&r, MID, NOW), Err(MessageError::TooLarge)));
    // Exactly at the cap decoded, but our added Message-ID/Date push it over.
    let head = "From: a@acme.example\r\n\r\n";
    let mut m = head.as_bytes().to_vec();
    m.resize(MAX_MESSAGE_BYTES as usize, b'x');
    assert!(matches!(
        prepare(&raw_req(&m), MID, NOW),
        Err(MessageError::TooLarge)
    ));
}

const HEAD: &str = "From: Acme <noreply@acme.example>\r\nTo: a@x.example\r\nSubject: hi\r\n";

fn submitted(extra: &str) -> Result<(Prepared, Directives), MessageError> {
    let m = msg(&format!("{HEAD}{extra}"));
    prepare_submission(m.as_bytes(), &["rcpt@x.example".to_string()], MID, NOW)
}

/// SMTP: our directive fields name stream and list, trimmed, and never reach the provider.
#[test]
fn submission_reads_and_strips_directives() {
    let (p, d) =
        submitted("Jkbase-Mail-Stream:  marketing \r\njkbase-mail-list: news\r\n").unwrap();
    assert_eq!(d.stream.as_deref(), Some("marketing"));
    assert_eq!(d.list.as_deref(), Some("news"));
    assert!(!out(&p).to_ascii_lowercase().contains("jkbase-mail"));
    assert_eq!(submitted("").unwrap().1, Directives::default());
}

/// SMTP: a directive given twice is refused, not resolved either way.
#[test]
fn submission_refuses_a_twice_given_directive() {
    let r = submitted("Jkbase-Mail-Stream: transactional\r\nJkbase-Mail-Stream: marketing\r\n");
    assert!(matches!(r, Err(MessageError::Invalid(_))), "{r:?}");
}

/// The API names stream and list in its own fields: in a raw send our header fields are only
/// stripped, however many there are.
#[test]
fn api_raw_only_strips_directives() {
    let m = msg(&format!(
        "{HEAD}Jkbase-Mail-Stream: a\r\nJkbase-Mail-Stream: b\r\n"
    ));
    let p = ok(&m);
    assert!(!out(&p).to_ascii_lowercase().contains("jkbase-mail"));
}
