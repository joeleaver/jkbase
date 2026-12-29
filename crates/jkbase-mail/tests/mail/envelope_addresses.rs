//! What the edge's SMTP parser makes of a sender, and what `envelope_address` makes of that: it
//! must be read as the same address again, or have no written form at all. The parser in a mail VM
//! is a stricter fork of this one; the agent's process test covers it.

use jkbase_common::mail_address::envelope_address;
use smtp_proto::Request;

fn kept(path: &str) -> Option<String> {
    let line = format!("MAIL FROM:<{path}>\r\n");
    match Request::parse(&mut line.as_bytes().iter()) {
        Ok(Request::Mail { from }) => Some(from.address.into_owned()),
        _ => None,
    }
}

#[test]
fn a_sender_the_edge_keeps_is_read_the_same_again() {
    for path in [
        "ann@else.example",
        "a.b+c=d/e@else.example",
        "root@localhost",
        "a@b_c.example",
        "jos\u{e9}@b\u{fc}cher.example",
        r#""some one"@else.example"#,
        r#""a@b"@else.example"#,
        r#""a..b"@else.example"#,
        r#""a\"b\\c"@else.example"#,
        r#""a, b; c:d"@else.example"#,
        r#""a."@else.example"#,
        r#""a\\"@else.example"#,
    ] {
        let kept_once = kept(path).unwrap_or_else(|| panic!("{path}"));
        let written = envelope_address(&kept_once).unwrap_or_else(|| panic!("{kept_once}"));
        assert_eq!(kept(&written), Some(kept_once), "{written}");
    }
}

/// The parser takes these, and no server would take them from us.
#[test]
fn a_sender_nobody_would_take_has_no_written_form() {
    for path in [
        "a@",
        r#"a@"b c""#,
        r#"a@"b..c""#,
        r#"a@"b;c""#,
        r#"a@"[192.0.2.1]""#,
    ] {
        let kept = kept(path).unwrap_or_else(|| panic!("{path}: refused by the parser now"));
        assert_eq!(envelope_address(&kept), None, "{kept}");
    }
}

/// The edge's parser takes a dot at the end without quotes, a mail VM's doesn't.
#[test]
fn what_only_the_edge_takes_bare_gets_quotes() {
    let kept = kept("a.@else.example").unwrap();
    let written = envelope_address(&kept);
    assert_eq!(written.as_deref(), Some(r#""a."@else.example"#));
}
