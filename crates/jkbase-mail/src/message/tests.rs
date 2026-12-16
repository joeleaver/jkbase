//! §8 policy tests for the mailbox parser and JSON sends. Raw sends are in `tests_raw.rs`.

use super::address::{AddrError, Names, parse_mailbox};
use super::*;
use serde_json::json;

pub(super) const MID: &str = "01jk7example";
pub(super) const NOW: u64 = 1_765_800_000;

pub(super) fn req(v: serde_json::Value) -> SendRequest {
    serde_json::from_value(v).expect("request deserialises")
}

pub(super) fn invalid_msg(r: Result<Prepared, MessageError>) -> String {
    match r {
        Err(MessageError::Invalid(m)) => m,
        Err(MessageError::TooLarge) => panic!("expected Invalid, got TooLarge"),
        Ok(_) => panic!("expected Invalid, got Ok"),
    }
}

/// Headers of a built message (everything before the first blank line), as text.
pub(super) fn head(p: &Prepared) -> String {
    let s = String::from_utf8_lossy(&p.bytes);
    s.split("\r\n\r\n").next().unwrap().to_string()
}

fn mb(s: &str) -> Result<String, AddrError> {
    parse_mailbox(s, Names::AsciiOnly).map(|m| m.addr)
}

fn base() -> serde_json::Value {
    json!({
        "from": "Acme <noreply@acme.example>",
        "to": ["a@x.example"],
        "subject": "hi",
        "text": "hello",
    })
}

fn with(f: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) -> SendRequest {
    let mut v = base();
    f(v.as_object_mut().unwrap());
    req(v)
}

// ---- mailbox parser ----

#[test]
fn mailbox_accepts_the_plain_shapes() {
    assert_eq!(mb("a@b.example").unwrap(), "a@b.example");
    assert_eq!(
        mb("  a.b+c@sub.b.example\t").unwrap(),
        "a.b+c@sub.b.example"
    );
    assert_eq!(mb("<a@b.example>").unwrap(), "a@b.example");
    assert_eq!(mb("Acme Inc. <a@b.example>").unwrap(), "a@b.example");
    assert_eq!(mb("\"Acme, <Inc>\" <a@b.example>").unwrap(), "a@b.example");
    // A quoted dot-atom is that dot-atom: one spelling for suppression and events to compare.
    assert_eq!(mb("\"A.b\"@b.example").unwrap(), "A.b@b.example");
    assert_eq!(mb("Name <\"a\"@b.example>").unwrap(), "a@b.example");
    assert_eq!(
        mb("=?utf-8?q?Caf=C3=A9?= <a@b.example>").unwrap(),
        "a@b.example"
    );
    let m = parse_mailbox("  Acme   Corp  <a@b.example>", Names::AsciiOnly).unwrap();
    assert_eq!(m.name.as_deref(), Some("Acme Corp"));
    let m = parse_mailbox(r#""Q \"x\"" <a@b.example>"#, Names::AsciiOnly).unwrap();
    assert_eq!(m.name.as_deref(), Some("Q \"x\""));
}

#[test]
fn display_name_is_never_the_address() {
    // P0-MAIL-2: the angle-addr wins, whatever the name looks like.
    assert_eq!(
        mb("\"a@good.example\" <x@evil.example>").unwrap(),
        "x@evil.example"
    );
    // Unquoted, an `@` in the phrase isn't a phrase at all.
    assert_eq!(
        mb("a@good.example <x@evil.example>"),
        Err(AddrError::BadDisplayName)
    );
}

#[test]
fn mailbox_refusals() {
    use AddrError::*;
    let cases: &[(&str, AddrError)] = &[
        ("", Empty),
        ("   ", Empty),
        ("a@b.example\r\nBcc: x@y.example", Control),
        ("a@b.example\n", Control),
        ("a\0@b.example", Control),
        ("Caf\u{e9} <a@b.example>", NonAscii),
        ("a@b.example (comment)", Comment),
        ("(c) a@b.example", Comment),
        ("Name <a@b.example> (c)", Comment),
        ("friends: a@b.example;", Group),
        ("friends:;", Group),
        ("a@b.example, c@d.example", Multiple),
        ("<a@b.example> <c@d.example>", Multiple),
        ("<@relay.example:a@b.example>", Route),
        ("<@relay.example,@r2.example:a@b.example>", Multiple),
        ("=?utf-8?q?a?=@evil.example", EncodedWord),
        ("Name <=?utf-8?b?YQ==?=@evil.example>", EncodedWord),
        ("<=?utf-8?q?a=40evil.example?=>", Malformed),
        ("@b.example", Empty),
        ("a@", Empty),
        ("a", Malformed),
        ("<>", Empty),
        ("a..b@b.example", BadLocal),
        (".a@b.example", BadLocal),
        ("\"\"@b.example", BadLocal),
        // Quoted content that isn't a dot-atom has no canonical form to compare.
        ("\"a b\"@b.example", BadLocal),
        ("\"a..b\"@b.example", BadLocal),
        ("\"a@c\"@b.example", BadLocal),
        ("a@b.example.", BadDomain),
        // LDH, but not a hostname IDNA (and so the server) accepts.
        ("a@ab--c.example", BadDomain),
        ("a@xn--zz.example", BadDomain),
        ("a@b@c.example", BadDomain),
        ("a@localhost", BadDomain),
        ("a@-b.example", BadDomain),
        ("a@b-.example", BadDomain),
        ("a@b..example", BadDomain),
        ("a@[192.0.2.1]", BadDomain),
        ("a@b_c.example", BadDomain),
        ("Name <a@b.example", Malformed),
        ("Name a@b.example>", Malformed),
        ("Name <a@b.example>x", Malformed),
        ("\"unterminated <a@b.example>", Malformed),
        ("Na\"me\" <a@b.example>", BadDisplayName),
    ];
    for (s, want) in cases {
        assert_eq!(mb(s), Err(*want), "{s:?}");
    }
}

#[test]
fn length_limits() {
    let l64 = "a".repeat(64);
    assert!(mb(&format!("{l64}@b.example")).is_ok());
    assert_eq!(mb(&format!("a{l64}@b.example")), Err(AddrError::BadLocal));
    let label63 = "b".repeat(63);
    assert!(mb(&format!("a@{label63}.example")).is_ok());
    assert_eq!(
        mb(&format!("a@b{label63}.example")),
        Err(AddrError::BadDomain)
    );
    // 4 × 63 + 3 dots = 255 > 253.
    let long = [label63.as_str(); 4].join(".");
    assert_eq!(mb(&format!("a@{long}")), Err(AddrError::BadDomain));
}

#[test]
fn utf8_names_only_where_allowed() {
    let m = parse_mailbox("Café Ünï <a@b.example>", Names::Utf8).unwrap();
    assert_eq!(m.name.as_deref(), Some("Café Ünï"));
    assert_eq!(
        parse_mailbox("a@café.example", Names::Utf8),
        Err(AddrError::NonAscii)
    );
    assert_eq!(
        parse_mailbox("\"é\"@b.example", Names::Utf8),
        Err(AddrError::NonAscii)
    );
}

// ---- JSON sends ----

#[test]
fn json_builds_a_message() {
    let p = prepare(&req(base()), MID, NOW).unwrap();
    assert_eq!(p.from, "noreply@acme.example");
    assert_eq!(p.sender, None);
    assert_eq!(p.recipients, vec!["a@x.example"]);
    let h = head(&p);
    assert!(
        h.contains("From: \"Acme\" <noreply@acme.example>")
            || h.contains("From: Acme <noreply@acme.example>"),
        "{h}"
    );
    assert!(h.contains("Message-ID: <01jk7example@acme.example>"), "{h}");
    assert!(h.contains("Date: Mon, 15 Dec 2025 12:00:00 +0000"), "{h}");
    assert!(h.contains("Subject: hi"));
    assert!(h.contains("Content-Type: text/plain"));
    for line in h.split("\r\n") {
        assert!(!line.is_empty());
    }
    // Every line break is CRLF.
    assert!(!p.bytes.windows(2).any(|w| w[1] == b'\n' && w[0] != b'\r'));
}

#[test]
fn json_text_and_html_is_multipart_alternative() {
    let p = prepare(
        &with(|m| {
            m.insert("html".into(), json!("<p>hello</p>"));
        }),
        MID,
        NOW,
    )
    .unwrap();
    assert!(head(&p).contains("multipart/alternative"));
    let only_html = with(|m| {
        m.remove("text");
        m.insert("html".into(), json!("<p>x</p>"));
    });
    assert!(head(&prepare(&only_html, MID, NOW).unwrap()).contains("text/html"));
}

#[test]
fn json_required_fields() {
    let no_body = with(|m| {
        m.remove("text");
    });
    assert!(invalid_msg(prepare(&no_body, MID, NOW)).contains("text or html"));
    let no_subject = with(|m| {
        m.remove("subject");
    });
    assert!(invalid_msg(prepare(&no_subject, MID, NOW)).contains("subject"));
    let no_from = with(|m| {
        m.remove("from");
    });
    assert!(invalid_msg(prepare(&no_from, MID, NOW)).contains("from"));
    let no_rcpt = with(|m| {
        m.insert("to".into(), json!([]));
    });
    assert!(invalid_msg(prepare(&no_rcpt, MID, NOW)).contains("recipients"));
}

#[test]
fn json_unknown_fields_refused() {
    let mut v = base();
    v["Bcc"] = json!(["x@y.example"]);
    assert!(serde_json::from_value::<SendRequest>(v).is_err());
}

#[test]
fn json_header_injection_refused() {
    let r = with(|m| {
        m.insert("subject".into(), json!("a\r\nBcc: x@y.example"));
    });
    let e = invalid_msg(prepare(&r, MID, NOW));
    assert!(e.starts_with("subject:"), "{e}");
    assert!(!e.contains("x@y"), "error must not echo the value: {e}");
    for bad in ["a\nb", "a\rb", "a\0b"] {
        let r = with(|m| {
            m.insert("subject".into(), json!(bad));
        });
        assert!(prepare(&r, MID, NOW).is_err(), "{bad:?}");
    }
    for field in ["from", "reply_to"] {
        let r = with(|m| {
            m.insert(
                field.into(),
                json!("A <a@acme.example>\r\nBcc: x@y.example"),
            );
        });
        assert!(invalid_msg(prepare(&r, MID, NOW)).starts_with(field));
    }
    let r = with(|m| {
        m.insert("from".into(), json!("\"A\r\nB\" <a@acme.example>"));
    });
    assert!(prepare(&r, MID, NOW).is_err());
    let r = with(|m| {
        m.insert("headers".into(), json!({"X-Tag": "a\r\nBcc: x@y.example"}));
    });
    let e = invalid_msg(prepare(&r, MID, NOW));
    assert!(e.contains("X-Tag") && !e.contains("x@y"), "{e}");
}

#[test]
fn json_from_must_be_one_mailbox() {
    for bad in [
        "a@acme.example, b@acme.example",
        "team: a@acme.example;",
        "a@acme.example (x)",
        "=?utf-8?q?a?=@acme.example",
    ] {
        let r = with(|m| {
            m.insert("from".into(), json!(bad));
        });
        assert!(
            invalid_msg(prepare(&r, MID, NOW)).starts_with("from:"),
            "{bad}"
        );
    }
    let r = with(|m| {
        m.insert("from".into(), json!("\"a@good.example\" <x@evil.example>"));
    });
    assert_eq!(prepare(&r, MID, NOW).unwrap().from, "x@evil.example");
}

#[test]
fn json_bcc_is_envelope_only() {
    let r = with(|m| {
        m.insert("cc".into(), json!(["C <c@x.example>"]));
        m.insert("bcc".into(), json!(["hidden@secret.example"]));
    });
    let p = prepare(&r, MID, NOW).unwrap();
    assert_eq!(
        p.recipients,
        vec!["a@x.example", "c@x.example", "hidden@secret.example"]
    );
    let all = String::from_utf8_lossy(&p.bytes).to_ascii_lowercase();
    assert!(!all.contains("bcc"));
    assert!(!all.contains("hidden@secret.example"));
    assert!(head(&p).contains("Cc: "));
}

#[test]
fn json_recipients_dedup_and_cap() {
    let r = with(|m| {
        m.insert("to".into(), json!(["A@X.example", "Other <a@x.EXAMPLE>"]));
        m.insert(
            "bcc".into(),
            json!(["a@x.example", "b@x.example", "\"a\"@x.example"]),
        );
    });
    assert_eq!(
        prepare(&r, MID, NOW).unwrap().recipients,
        vec!["A@X.example", "b@x.example"]
    );

    let fifty: Vec<String> = (0..50).map(|i| format!("r{i}@x.example")).collect();
    let r = with(|m| {
        m.insert("to".into(), json!(fifty));
    });
    assert_eq!(prepare(&r, MID, NOW).unwrap().recipients.len(), 50);
    // 50 distinct plus duplicates of them is still 50.
    let r = with(|m| {
        m.insert("to".into(), json!(fifty));
        m.insert("cc".into(), json!(["R0@X.EXAMPLE"]));
    });
    assert!(prepare(&r, MID, NOW).is_ok());
    let r = with(|m| {
        m.insert("to".into(), json!(fifty));
        m.insert("bcc".into(), json!(["r50@x.example"]));
    });
    assert!(invalid_msg(prepare(&r, MID, NOW)).contains("recipients"));
}

#[test]
fn json_bad_recipient_names_the_index_only() {
    let r = with(|m| {
        m.insert("cc".into(), json!(["ok@x.example", "secret-value"]));
    });
    let e = invalid_msg(prepare(&r, MID, NOW));
    assert!(
        e.starts_with("cc[1]:") && !e.contains("secret-value"),
        "{e}"
    );
}

#[test]
fn custom_headers_allowed_and_written() {
    let r = with(|m| {
        m.insert(
            "headers".into(),
            json!({"X-Campaign": "spring", "In-Reply-To": "<a@b.example>"}),
        );
    });
    let h = head(&prepare(&r, MID, NOW).unwrap());
    assert!(h.contains("X-Campaign: spring"), "{h}");
    assert!(h.contains("In-Reply-To: <a@b.example>"), "{h}");
}

#[test]
fn custom_headers_reserved_names_refused() {
    for name in [
        "From",
        "sender",
        "TO",
        "Cc",
        "bcc",
        "Reply-To",
        "Subject",
        "Date",
        "Message-ID",
        "MIME-Version",
        "Return-Path",
        "Received",
        "DKIM-Signature",
        "Authentication-Results",
        "List-Unsubscribe",
        "List-Unsubscribe-Post",
        "Content-Type",
        "content-transfer-encoding",
        "ARC-Seal",
        "arc-message-signature",
        "X-SES-TENANT",
        "x-ses-configuration-set",
        "X-SES-MESSAGE-TAGS",
        "Jkbase-Mail-From",
        "jkbase-anything",
    ] {
        let r = with(|m| {
            m.insert("headers".into(), json!({ name: "v" }));
        });
        let e = invalid_msg(prepare(&r, MID, NOW));
        assert!(e.contains("may not be set"), "{name}: {e}");
    }
}

#[test]
fn custom_header_name_charset_and_limits() {
    let long = "X".repeat(77);
    for name in [
        "",
        "X Foo",
        "X:Foo",
        "X_Foo",
        "Xé",
        "X-Foo\r\nBcc",
        long.as_str(),
    ] {
        let r = with(|m| {
            m.insert("headers".into(), json!({ name: "v" }));
        });
        let e = invalid_msg(prepare(&r, MID, NOW));
        assert!(e.contains("header name is invalid"), "{name:?}: {e}");
        assert!(
            name.is_empty() || !e.contains(name),
            "invalid names are not echoed: {e}"
        );
    }
    let ok76 = "X".repeat(76);
    let r = with(|m| {
        m.insert("headers".into(), json!({ ok76: "v" }));
    });
    assert!(prepare(&r, MID, NOW).is_ok());

    let r = with(|m| {
        m.insert("headers".into(), json!({"X-Long": "v".repeat(999)}));
    });
    assert!(invalid_msg(prepare(&r, MID, NOW)).contains("998"));
    // 998 is allowed, and the builder folds/encodes it so no output line exceeds 998.
    let r = with(|m| {
        m.insert("headers".into(), json!({"X-Long": "v".repeat(998)}));
    });
    let p = prepare(&r, MID, NOW).unwrap();
    assert!(p.bytes.split(|&b| b == b'\n').all(|l| l.len() <= 1000));

    let fifty: serde_json::Map<_, _> = (0..50).map(|i| (format!("X-H{i}"), json!("v"))).collect();
    let r = with(|m| {
        m.insert("headers".into(), json!(fifty));
    });
    assert!(prepare(&r, MID, NOW).is_ok());
    let fifty_one: serde_json::Map<_, _> =
        (0..51).map(|i| (format!("X-H{i}"), json!("v"))).collect();
    let r = with(|m| {
        m.insert("headers".into(), json!(fifty_one));
    });
    assert!(invalid_msg(prepare(&r, MID, NOW)).contains("at most 50"));
}

#[test]
fn json_utf8_display_name_is_encoded() {
    let r = with(|m| {
        m.insert("from".into(), json!("Café <noreply@acme.example>"));
    });
    let p = prepare(&r, MID, NOW).unwrap();
    assert!(p.bytes.is_ascii(), "the builder RFC 2047-encodes non-ASCII");
    assert!(head(&p).contains("=?utf-8?"));
}

#[test]
fn json_too_large() {
    let big = "a".repeat(MAX_MESSAGE_BYTES as usize + 1);
    let r = with(|m| {
        m.insert("text".into(), json!(big));
    });
    assert!(matches!(prepare(&r, MID, NOW), Err(MessageError::TooLarge)));
    // Under the cap raw, over it once encoded/headed: the final check catches it.
    let near = "a".repeat(MAX_MESSAGE_BYTES as usize - 10);
    let r = with(|m| {
        m.insert("text".into(), json!(near));
    });
    assert!(matches!(prepare(&r, MID, NOW), Err(MessageError::TooLarge)));
}

#[test]
fn bad_msg_id_is_refused() {
    assert!(prepare(&req(base()), "a b", NOW).is_err());
    assert!(prepare(&req(base()), "a>", NOW).is_err());
}
