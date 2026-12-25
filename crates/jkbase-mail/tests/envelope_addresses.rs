//! What the SMTP parser makes of a sender, and what `envelope_address` makes of that: a mail VM,
//! which has the same parser, must read the same address again, or refuse it at the edge already.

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
