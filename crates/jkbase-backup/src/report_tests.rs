use super::*;

fn report() -> KeeperReport {
    let copy = CopyName {
        record: names::new_record(),
        version_id: "v1".into(),
    };
    KeeperReport {
        format: FORMAT,
        seq: 7,
        bucket: "nightly".into(),
        run_unix: 1_766_000_000,
        deletion: Deletion::Blocked(vec!["the listing was cut off".into()]),
        verdicts: vec![Verdict {
            copy: copy.clone(),
            good: false,
            checked_unix: 1_766_000_100,
            why: Some("does not parse".into()),
            newest_may_be_missing: false,
            whole_store: false,
        }],
        gone: FileIds::new([ObjectId::random()]),
        gone_copies: vec![CopyName {
            record: names::CONTROL_STORE.into(),
            version_id: "v9".into(),
        }],
        gone_hourly: FileIds::new([ObjectId::random()]),
        gone_others: vec!["t/a@v1".into()],
        deleting: Versions {
            copies: vec![copy.clone()],
            files: FileIds::new([ObjectId::random()]),
            hourly_files: FileIds::default(),
            others: vec!["o/a b@v1".into()],
        },
        listed: Some(FileIds::new((0..100).map(|_| ObjectId::random()))),
        kept: Some(Kept {
            nightly: Held {
                copies: 1,
                files: 100,
                bytes: 5,
            },
            hourly: Held::default(),
        }),
        alerts: vec![
            Alert::NoNewCopy {
                subject: Subject::ControlStore,
                last_unix: 5,
            },
            Alert::BadCopy {
                subject: Subject::Item(ItemId::random()),
                copy,
            },
        ],
        large_deletion: Some(Email {
            subject: "s".into(),
            body: "b\nc".into(),
        }),
    }
}

#[test]
fn round_trips_under_the_right_key_only() {
    let key = ReportKey::generate();
    let r = report();
    let bytes = r.sign(&key).unwrap();
    let public: ReportVerifier = key.verifier().to_string().parse().unwrap();
    assert_eq!(KeeperReport::verify(&public, &bytes).unwrap(), r);
    let other = ReportKey::generate().verifier();
    assert!(KeeperReport::verify(&other, &bytes).is_err());
}

/// Every byte counts: header, signature and body.
#[test]
fn any_changed_byte_is_refused() {
    let key = ReportKey::generate();
    let mut r = report();
    r.listed = None;
    let bytes = r.sign(&key).unwrap();
    // The whole header, then a sample of the body.
    for i in (0..130).chain((130..bytes.len()).step_by(17)) {
        let mut b = bytes.clone();
        b[i] ^= 1;
        assert!(KeeperReport::verify(&key.verifier(), &b).is_err(), "{i}");
        assert!(KeeperReport::verify(&key.verifier(), &bytes[..i]).is_err());
    }
}

/// A signature over the bare body (some other protocol's) doesn't pass for a report.
#[test]
fn the_signature_is_bound_to_reports() {
    let key = ReportKey::generate();
    let body = serde_json::to_vec(&report()).unwrap();
    let sig = B64.encode(key.0.sign(&body).to_bytes());
    let bytes = [MAGIC, sig.as_bytes(), b"\n", &body].concat();
    assert!(KeeperReport::verify(&key.verifier(), &bytes).is_err());
}

#[test]
fn refuses_what_no_keeper_writes() {
    let key = ReportKey::generate();
    let cases: Vec<fn(&mut KeeperReport)> = vec![
        |r| r.format = 2,
        |r| r.verdicts[0].copy.record = "o/abc".into(),
        |r| r.verdicts[0].copy.record = "r/".into(),
        |r| r.verdicts[0].copy.record = "r/..".into(),
        |r| r.verdicts[0].copy.version_id = String::new(),
        |r| r.verdicts[0].copy.version_id = "a b".into(),
        |r| r.verdicts[0].why = Some("line\nline".into()),
        |r| r.verdicts[0].why = Some("x".repeat(MAX_WHY + 1)),
        |r| r.deleting.copies[0].record = "r/".into(),
        |r| r.gone_others[0] = "a\nb".into(),
        |r| r.deleting.others[0] = "x".repeat(MAX_LINE + 1),
        |r| r.large_deletion.as_mut().unwrap().subject = "a\r\nBcc: x".into(),
    ];
    for (i, f) in cases.into_iter().enumerate() {
        let mut r = report();
        f(&mut r);
        assert!(r.sign(&key).is_err(), "{i}");
        // And signed all the same, it is refused on reading.
        let body = serde_json::to_vec(&r).unwrap();
        let sig = B64.encode(key.0.sign(&signed(&body)).to_bytes());
        let bytes = [MAGIC, sig.as_bytes(), b"\n", &body].concat();
        assert!(KeeperReport::verify(&key.verifier(), &bytes).is_err());
    }
    assert_eq!(clean_why("a\u{1b}[31mé"), "a?[31m?");
}

#[test]
fn file_ids_are_a_sorted_set() {
    let ids: Vec<ObjectId> = (0..50).map(|_| ObjectId::random()).collect();
    let set = FileIds::new(ids.iter().chain(&ids).copied());
    assert_eq!(set.len(), 50);
    assert!(ids.iter().all(|i| set.contains(i)) && !set.contains(&ObjectId::random()));
    let json = serde_json::to_string(&set).unwrap();
    assert_eq!(serde_json::from_str::<FileIds>(&json).unwrap(), set);
    for bytes in [vec![0; 15], [[2u8; 16], [1; 16]].concat(), vec![3; 32]] {
        let json = format!("\"{}\"", B64.encode(bytes));
        assert!(serde_json::from_str::<FileIds>(&json).is_err());
    }
}

#[test]
fn a_key_file_is_read_back_and_must_be_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("signing.key");
    let key = ReportKey::generate();
    std::fs::write(&p, key.to_secret_line().as_bytes()).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(ReportKey::load(&p).unwrap().verifier(), key.verifier());
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(ReportKey::load(&p).is_err());
    // The identity point: every signature check against it can be satisfied.
    let mut weak = [0u8; 32];
    weak[0] = 1;
    assert!(B64.encode(weak).parse::<ReportVerifier>().is_err());
}

/// What was added since the first format may be missing, and then isn't there.
#[test]
fn a_report_without_the_later_fields_is_read() {
    let mut r = report();
    r.gone_hourly = FileIds::default();
    r.gone_others.clear();
    r.deleting = Versions::default();
    let json = serde_json::to_string(&r).unwrap();
    for field in ["gone_hourly", "gone_others", "deleting"] {
        assert!(!json.contains(field), "{field}");
    }
    assert_eq!(serde_json::from_str::<KeeperReport>(&json).unwrap(), r);
}

/// The checks of databases and disks are live, and an older server refuses a field it doesn't
/// know: only a mail copy's verdict may have the new ones.
#[test]
fn a_verdict_is_byte_for_byte_as_before_unless_it_has_a_new_fact() {
    let verdict = |good, why: Option<&str>| Verdict {
        copy: CopyName {
            record: "r/1".into(),
            version_id: "v1".into(),
        },
        good,
        checked_unix: 7,
        why: why.map(String::from),
        newest_may_be_missing: false,
        whole_store: false,
    };
    let copy = r#"{"copy":{"record":"r/1","version_id":"v1"}"#;
    for (v, rest) in [
        (verdict(true, None), r#","good":true,"checked_unix":7}"#),
        (
            verdict(false, Some("torn")),
            r#","good":false,"checked_unix":7,"why":"torn"}"#,
        ),
    ] {
        let before = format!("{copy}{rest}");
        assert_eq!(serde_json::to_string(&v).unwrap(), before);
        // And one without it says no.
        assert_eq!(serde_json::from_str::<Verdict>(&before).unwrap(), v);
    }
    for (missing, whole, rest) in [
        (true, false, r#","newest_may_be_missing":true}"#),
        (false, true, r#","whole_store":true}"#),
        (
            true,
            true,
            r#","newest_may_be_missing":true,"whole_store":true}"#,
        ),
    ] {
        let mut mail = verdict(true, None);
        (mail.newest_may_be_missing, mail.whole_store) = (missing, whole);
        let json = format!(r#"{copy},"good":true,"checked_unix":7{rest}"#);
        assert_eq!(serde_json::to_string(&mail).unwrap(), json);
        assert_eq!(serde_json::from_str::<Verdict>(&json).unwrap(), mail);
    }
}
