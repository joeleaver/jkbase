use super::*;

fn named(head: &str) -> Named {
    Named::find(head.as_bytes(), |id| Some(id.to_string()))
}

/// Every id that has a pair gets `new` in its place.
fn with(head: &str, pairs: &[(&str, &str)]) -> Option<String> {
    let other = |id: &str| {
        let pair = pairs.iter().find(|(old, _)| *old == id);
        pair.map(|(_, new)| new.to_string())
    };
    let out = named(head).replaced(head.as_bytes(), other)?;
    Some(String::from_utf8(out).unwrap())
}

#[test]
fn only_the_ids_in_the_two_fields_change() {
    let head = "Message-ID: <a@b>\r\nIn-Reply-To: <a@b>\r\nX-In-Reply-To: <a@b>\r\n\
                references:\t<x@y>\r\n <a@b>  <a@b.c>\r\n\t<c@d> (a@b)\r\nSubject: <a@b>\r\n\
                IN-REPLY-TO : <a@b>\r\n";
    let want = "Message-ID: <a@b>\r\nIn-Reply-To: <new@z>\r\nX-In-Reply-To: <a@b>\r\n\
                references:\t<x@y>\r\n <new@z>  <a@b.c>\r\n\t<2@z> (a@b)\r\nSubject: <a@b>\r\n\
                IN-REPLY-TO : <new@z>\r\n";
    let pairs = [("a@b", "new@z"), ("c@d", "2@z")];
    assert_eq!(with(head, &pairs).as_deref(), Some(want));
    // Nothing known, nothing new, nothing there: the same bytes.
    assert_eq!(with(head, &[("q@r", "new@z")]), None);
    assert_eq!(with(head, &[("a@b", "a@b")]), None);
    for none in ["", "\r\n", "Subject: <a@b>\r\n", "In-Reply-To:\r\n"] {
        assert!(named(none).ids.is_empty(), "{none:?}");
    }
}

/// What isn't an id between brackets on one line is left alone, and what is, beside it, isn't.
#[test]
fn malformed_ids_stay() {
    let long = format!("<{}@b>", "a".repeat(MAX_LETTER_ID));
    for bad in [
        "<a\r\n @b>",
        "<a@\rb>",
        "<a@\nb>",
        "<a @b>",
        "<\"a b\"@c>",
        "<a@\u{e4}>",
        "<a@\0b>",
        "<ab>",
        "<>",
        "<",
        ">",
        "a@b",
        &long,
    ] {
        let head = format!("References: {bad} <a@b> {bad}\r\n");
        assert_eq!(named(&head).ids, ["a@b"], "{bad:?}");
        let want = format!("References: {bad} <c@d> {bad}\r\n");
        assert_eq!(with(&head, &[("a@b", "c@d")]), Some(want), "{bad:?}");
    }
    // Bytes that aren't text at all.
    let head = b"References: <\xff@b> <a@b>\xfe\r\n";
    let n = Named::find(head, |id| Some(id.into()));
    let new = n.replaced(head, |_| Some("c@d".into())).unwrap();
    assert_eq!(new, b"References: <\xff@b> <c@d>\xfe\r\n");
}

/// A bare CR or LF ends no line here, so nothing after it is a field of its own.
#[test]
fn a_bare_line_end_starts_no_field() {
    for bare in ["\r", "\n"] {
        let head = format!("Subject: x{bare}In-Reply-To: <a@b>\r\n");
        assert!(named(&head).ids.is_empty(), "{bare:?}");
        let head = format!("In-Reply-To: <a@b>{bare}Subject: <a@b>\r\n");
        let want = format!("In-Reply-To: <c@d>{bare}Subject: <c@d>\r\n");
        assert_eq!(with(&head, &[("a@b", "c@d")]), Some(want), "{bare:?}");
    }
}

/// An answer that could end its brackets or its line isn't put in.
#[test]
fn an_answer_that_is_no_id_isnt_used() {
    let head = "In-Reply-To: <a@b>\r\n";
    for bad in ["c@d>\r\nBcc: <x@y", "c@d\r\n", "c@d>", "c d@e", "", "cd"] {
        assert_eq!(with(head, &[("a@b", bad)]), None, "{bad:?}");
    }
}

/// `In-Reply-To` first, then the nearest: the last of `References`.
#[test]
fn at_most_fifty_are_asked_about() {
    let ids = |of: &str, n: usize| -> String {
        let ids = (0..n).map(|i| format!("\r\n <{i}@{of}>"));
        ids.collect()
    };
    let head = format!(
        "References:{}\r\nReferences:{}\r\nIn-Reply-To: <r@r>\r\n",
        ids("one", 5000),
        ids("two", 30)
    );
    let n = named(&head);
    assert_eq!(n.ids.len(), MAX_LETTER_IDS);
    assert_eq!(n.ids[..2], ["r@r", "29@two"]);
    assert_eq!(n.ids[30..32], ["0@two", "4999@one"]);
    assert_eq!(n.ids[49], "4981@one");
    // The same one over and over is asked about once, and replaced a bounded number of times.
    let head = format!("References:{}\r\n", "\r\n <a@b>".repeat(5000));
    assert_eq!(named(&head).ids, ["a@b"]);
    let new = with(&head, &[("a@b", "c@d")]).unwrap();
    assert_eq!(new.matches("<c@d>").count(), MAX_PLACES);
    assert!(new.ends_with("<c@d>\r\n"));
}

#[test]
fn no_line_grows_past_its_limit() {
    let new = format!("{}@z", "n".repeat(60));
    let grown = new.len() - 3;
    // The first makes it exactly as long as it may be, and then the second has no room.
    for (room, want) in [(grown, 1), (grown - 1, 0), (2 * grown, 2)] {
        let fill = "x".repeat(MAX_LINE - room - "References: <a@b> <a@b> ".len());
        let line = format!("References: <a@b> <a@b> {fill}\r\n");
        let head = format!("In-Reply-To: <a@b>\r\n{line} <a@b>\r\n");
        let out = with(&head, &[("a@b", &new)]).unwrap();
        let lines: Vec<&str> = out.split("\r\n").collect();
        assert_eq!(lines[0], format!("In-Reply-To: <{new}>"));
        assert_eq!(lines[1].matches(&new).count(), want, "{room}");
        assert!(lines[1].len() <= MAX_LINE);
        assert_eq!(lines[2], format!(" <{new}>"));
    }
    // One that was too long before may get shorter.
    let long = format!("References: <{new}> {}\r\n", "x".repeat(MAX_LINE));
    let want = long.replace(&new, "a@b");
    assert_eq!(with(&long, &[(&new, "a@b")]), Some(want));
}

#[test]
fn the_providers_ids() {
    for (region, id) in [
        ("ca-central-1", "010d-1@ca-central-1.amazonses.com"),
        ("us-east-1", "010d-1@email.amazonses.com"),
    ] {
        assert_eq!(format!("010d-1@{}", provider_host(region)), id);
        assert_eq!(provider_part(id).as_deref(), Some("010d-1"));
    }
    let upper = provider_part("Ab-1@EU-WEST-1.AmazonSES.com");
    assert_eq!(upper.as_deref(), Some("Ab-1"));
    for other in [
        "a@b",
        "a@xamazonses.com",
        "a@ca-central-1.amazonses.com.evil.example",
        "a@b@email.amazonses.com",
        "a:b@email.amazonses.com",
        "a@\u{e4}mazonses.com",
        "@email.amazonses.com",
    ] {
        assert_eq!(provider_part(other), None, "{other}");
    }
}

#[test]
fn where_the_header_ends() {
    assert_eq!(head_len(b"A: b\r\n\r\nIn-Reply-To: <a@b>\r\n\r\n"), Some(6));
    assert_eq!(head_len(b"A: b\r\nC: d\r\n"), None);
    assert_eq!(head_len(b""), None);
}
