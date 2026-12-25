use super::*;

/// App mail's requests are, byte for byte, what an older server takes, which refuses fields it
/// doesn't know; and an older edge's are read here.
#[test]
fn app_mail_looks_the_same_on_the_wire() {
    fn same<T: Serialize + serde::de::DeserializeOwned>(old: &str) -> T {
        let v: T = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&v).unwrap(), old);
        v
    }
    let to = r#"{"project_id":"p","recipient":"a@b.test"}"#;
    let r: InboundReserveRequest = same(&format!(r#"{{"in_id":"in_1","recipients":[{to}]}}"#));
    assert_eq!((r.size, &r.recipients[0].mailbox), (None, &None));
    same::<AcceptedReport>(&format!(
        r#"{{"in_id":"in_1","envelope_from":"","remote_ip":"192.0.2.1","size":1,"recipients":[{to}],"received_unix":2}}"#
    ));
    same::<InboundReleaseRequest>(r#"{"in_id":"in_1"}"#);
    same::<DeliverMeta>(
        r#"{"in_id":"in_1","project_id":"p","recipient":"a@b.test","envelope_from":"","auth_results":"x","remote_ip":"192.0.2.1","body_sha256":"00"}"#,
    );
    same::<RcptResponse>(
        r#"{"result":"accept","project_id":"p","domain":"b.test","max_size":1,"queued_bytes_max":2,"tenant":"t"}"#,
    );
}

/// What an edge or server without mailboxes makes of the new words: nothing it could act on.
#[test]
fn an_older_build_cannot_misread_a_mailboxs() {
    #[derive(Debug, Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum OldRcpt {
        Accept { project_id: String },
        Reject { reason: String },
    }
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct OldRecipient {
        project_id: String,
        recipient: String,
    }
    let mailbox = MailboxTarget {
        mbx_id: "mbx-1".into(),
        mailbox_id: "mb-1".into(),
    };
    let take = RcptResponse::Mailbox {
        project_id: "p".into(),
        tenant: "t".into(),
        mailbox: mailbox.clone(),
        address: "a@b.test".into(),
        max_size: 1,
        room: 2,
        queued_bytes_max: 4,
        mailbox_queued_bytes_max: 1,
    };
    let text = serde_json::to_string(&take).unwrap();
    assert!(serde_json::from_str::<OldRcpt>(&text).is_err(), "{text}");
    assert_eq!(serde_json::from_str::<RcptResponse>(&text).unwrap(), take);
    let to = AcceptedRecipient {
        project_id: "p".into(),
        recipient: "a@b.test".into(),
        mailbox: Some(mailbox),
    };
    let text = serde_json::to_string(&to).unwrap();
    assert!(
        serde_json::from_str::<OldRecipient>(&text).is_err(),
        "{text}"
    );
    assert_eq!(
        serde_json::from_str::<AcceptedRecipient>(&text).unwrap(),
        to
    );
}

#[test]
fn envelope_senders_the_ledger_takes() {
    for ok in ["", "a@b.test", "\"a b\"@b.test", "ü@bücher.test"] {
        assert!(valid_envelope_from(ok), "{ok:?}");
    }
    let long = format!("{}@b.test", "a".repeat(MAX_ENVELOPE_FROM));
    let bad = [
        "nobody",
        "a@b.test\r\nX: y",
        "a\0@b.test",
        "<a@b.test>",
        "a@b\u{85}.test",
    ];
    for bad in bad.iter().copied().chain([long.as_str()]) {
        assert!(!valid_envelope_from(bad), "{bad:?}");
    }
}

fn fields<'a>(sha: &'a str, ts: u64) -> SignedFields<'a> {
    SignedFields {
        id: "in_1",
        timestamp: ts,
        envelope_from: "a@b.example",
        recipient: "support@acme.example",
        auth_results: "mx.jkbase.app; spf=pass smtp.mailfrom=b.example",
        remote_ip: "192.0.2.1",
        body_sha256: sha,
    }
}

#[test]
fn header_values_are_printable_ascii_and_round_trip() {
    for s in [
        "support@acme.example",
        "ünï@exämple.de",
        "a%b@x",
        "a\x7f@x",
        "q\"x y\"@x",
    ] {
        let v = header_value(s);
        assert!(v.bytes().all(|b| (0x20..0x7f).contains(&b)), "{v}");
        assert_eq!(decode_header_value(&v).as_deref(), Some(s));
    }
    assert_eq!(header_value("support@acme.example"), "support@acme.example");
    assert_eq!(header_value("ü@x"), "%C3%BC@x");
    assert_eq!(header_value(" a b "), "%20a b%20");
    assert_eq!(decode_header_value("%20a b%20").as_deref(), Some(" a b "));
    assert_eq!(decode_header_value("%zz"), None);
    assert_eq!(decode_header_value("%C3"), None, "not UTF-8");
    let f = |from| SignedFields {
        id: "in_00",
        timestamp: 1,
        envelope_from: from,
        recipient: "a@x",
        auth_results: "mx; none",
        remote_ip: "192.0.2.1",
        body_sha256: "00",
    };
    assert!(canonical(&f("ü@x")).is_none(), "raw UTF-8 is never signed");
    assert!(canonical(&f("a\x7f@x")).is_none());
    assert!(canonical(&f(&header_value("ü@x"))).is_some());
}

#[test]
fn sign_verify_and_tamper() {
    let body = b"Subject: hi\r\n\r\nhello\r\n";
    let sha = sha256_hex(body);
    let f = fields(&sha, 1_000);
    let sig = sign(b"k", &f).unwrap();
    assert!(verify(b"k", &f, body, &sig, 1_100));
    assert!(!verify(b"other", &f, body, &sig, 1_100), "wrong key");
    assert!(!verify(b"k", &f, b"tampered", &sig, 1_100), "body changed");
    assert!(
        !verify(b"k", &f, body, &sig, 1_000 + MAX_SIGNATURE_AGE_SECS + 1),
        "stale"
    );
    let mut g = f;
    g.recipient = "other@acme.example";
    assert!(!verify(b"k", &g, body, &sig, 1_100), "header changed");
    let mut g = f;
    g.auth_results = "mx.jkbase.app; dkim=pass";
    assert!(!verify(b"k", &g, body, &sig, 1_100), "auth results changed");
    assert!(!verify(b"k", &f, body, "v1=zz", 1_100));
    assert!(!verify(b"k", &f, body, &sig.replace("v1=", "v2="), 1_100));
}

#[test]
fn newlines_cant_shift_fields() {
    let sha = sha256_hex(b"");
    let mut f = fields(&sha, 1);
    f.envelope_from = "a@b\nsupport@acme.example";
    assert!(canonical(&f).is_none());
    assert!(sign(b"k", &f).is_none());
}

#[test]
fn wire_shapes() {
    let r = RcptResponse::Reject {
        reason: RcptReject::UnknownDomain,
    };
    let j = serde_json::to_value(&r).unwrap();
    assert_eq!(j["result"], "reject");
    assert_eq!(j["reason"], "unknown_domain");
    let p = RcptResponse::Platform {
        action: PlatformRcpt::Unsubscribe { token: "t".into() },
        max_size: MAX_PLATFORM_MESSAGE_BYTES,
    };
    let j = serde_json::to_value(&p).unwrap();
    assert_eq!(
        (&j["result"], &j["action"]["kind"]),
        (&"platform".into(), &"unsubscribe".into())
    );
    assert_eq!(serde_json::from_value::<RcptResponse>(j).unwrap(), p);
}

/// Either side may be the older one while the two are replaced. An app's answers are the same to
/// the byte, and `soon` is only ever a hint: without it a copy waits longer, and that is all.
#[test]
fn an_older_edge_or_server_reads_a_retry_all_the_same() {
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "outcome", rename_all = "snake_case")]
    enum Old {
        Retry { reason: String },
    }
    let old = r#"{"outcome":"retry","reason":"x"}"#;
    let plain = DeliverResponse::retry("x");
    assert_eq!(serde_json::to_string(&plain).unwrap(), old);
    assert_eq!(serde_json::from_str::<DeliverResponse>(old).unwrap(), plain);
    let soon = DeliverResponse::Retry {
        reason: "x".into(),
        soon: true,
    };
    let text = serde_json::to_string(&soon).unwrap();
    let want = Old::Retry { reason: "x".into() };
    assert_eq!(serde_json::from_str::<Old>(&text).unwrap(), want);
    assert_eq!(
        serde_json::from_str::<DeliverResponse>(&text).unwrap(),
        soon
    );
}

/// What an edge or server from before lost messages makes of the word for one: no answer that
/// lets go of a copy, and no message taken for another.
#[test]
fn an_older_build_loses_nothing_over_a_lost_message() {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct OldMeta {
        in_id: String,
        project_id: String,
        recipient: String,
        envelope_from: String,
        auth_results: String,
        remote_ip: String,
        body_sha256: String,
        mailbox: Option<MailboxTarget>,
    }
    #[derive(Debug, Deserialize)]
    #[serde(tag = "outcome", rename_all = "snake_case")]
    enum OldAnswer {
        Delivered,
        Deleted,
        Purged,
    }
    let mut meta = DeliverMeta {
        in_id: "in_1".into(),
        project_id: "p".into(),
        recipient: "a@b.test".into(),
        envelope_from: String::new(),
        auth_results: "x".into(),
        remote_ip: "192.0.2.1".into(),
        body_sha256: "00".into(),
        mailbox: Some(MailboxTarget {
            mbx_id: "mbx-1".into(),
            mailbox_id: "mb-1".into(),
        }),
        body_lost: false,
    };
    let text = serde_json::to_string(&meta).unwrap();
    assert!(serde_json::from_str::<OldMeta>(&text).is_ok(), "{text}");
    meta.body_lost = true;
    let text = serde_json::to_string(&meta).unwrap();
    assert!(serde_json::from_str::<OldMeta>(&text).is_err(), "{text}");
    let lost = serde_json::to_string(&DeliverResponse::Lost).unwrap();
    assert!(serde_json::from_str::<OldAnswer>(&lost).is_err());
}
