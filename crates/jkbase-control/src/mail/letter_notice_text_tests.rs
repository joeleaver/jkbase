use super::*;

const JO: &str = "jo@a.example";

fn notice(why: LetterFailure, said: Option<&str>) -> LetterNotice {
    LetterNotice {
        id: "lfn_1".into(),
        mailbox: "mb_1".into(),
        recipient: "x@d.example".into(),
        from: "sales@a.example".into(),
        written_unix: 1_800_000_000,
        at_unix: 1_800_086_400,
        why,
        said: said.map(Into::into),
        more: 0,
    }
}

fn text(n: &LetterNotice) -> String {
    let text = String::from_utf8(message(n, JO).unwrap()).unwrap();
    // As every mail program takes it: whole lines, plain characters, none too long.
    assert!(text.ends_with("\r\n"));
    for line in text.trim_end_matches("\r\n").split("\r\n") {
        assert!(line.len() < 998, "{line}");
        assert!(line.bytes().all(|b| (b' '..=b'~').contains(&b)), "{line:?}");
    }
    text
}

#[test]
fn a_whole_notice() {
    let said = "smtp; 550 5.1.1 no such user here, and we would like to tell you at some length";
    let is = text(&notice(LetterFailure::Bounced, Some(said)));
    let should = "X-Jkbase-Auth: pass\r\n\
        Date: Sat, 16 Jan 2027 08:00:00 +0000\r\n\
        From: Mail delivery <postmaster@a.example>\r\n\
        To: <jo@a.example>\r\n\
        Subject: Your letter to x@d.example wasn't delivered\r\n\
        Message-ID: <lfn_1.0@a.example>\r\n\
        Auto-Submitted: auto-replied\r\n\
        MIME-Version: 1.0\r\n\
        Content-Type: text/plain; charset=us-ascii\r\n\
        Content-Transfer-Encoding: 7bit\r\n\
        \r\n\
        Your letter to x@d.example wasn't delivered.\r\n\
        \r\n\
        The recipient's mail server refused it.\r\n\
        \r\n\
        You wrote it as sales@a.example on 15 January 2027 at 08:00 UTC.\r\n\
        \r\n\
        If you sent it to other people too, this is about this one recipient\r\n\
        only.\r\n\
        \r\n\
        What the other mail server said, in its own words:\r\n\
        \r\n\
        smtp; 550 5.1.1 no such user here, and we would like to tell you at some\r\n\
        length\r\n";
    assert_eq!(is, should);
}

#[test]
fn every_failure_has_its_words() {
    use LetterFailure::*;
    for (why, said, has) in [
        (NotSent, Some("expired"), "for a whole day"),
        (NotSent, Some("spool_body_lost"), "our fault"),
        (NotSent, Some("HTTP413"), "The reason: HTTP413."),
        (NotSent, None, "We don't know the reason."),
        (Bounced, None, "refused it."),
        (SentBack, None, "may also be an"),
        (Rejected, None, "virus"),
        (TakenOff, None, "check the address."),
        (Unsure, None, "may not have been sent"),
        (Unknown, None, "may not have been sent"),
    ] {
        let is = text(&notice(why, said));
        assert!(is.contains(has), "{why:?}: {is}");
        assert!(!is.contains("its own words"), "{is}");
    }
}

/// The store has made them plain already; this doesn't rely on it.
#[test]
fn nothing_in_a_row_gets_out_of_its_place() {
    let evil = "a\r\nBcc: v@d.example\r\n\r\n<b>\u{202e}\0";
    let mut n = notice(LetterFailure::Bounced, Some(evil));
    (n.recipient, n.from, n.id) = (evil.into(), evil.into(), evil.into());
    let is = text(&n);
    let (head, _) = is.split_once("\r\n\r\n").unwrap();
    assert_eq!(head.lines().count(), 10, "{head}");
    assert!(!is.contains("\r\nBcc:"), "{is}");
    // One word that goes on for ever is one line.
    n = notice(LetterFailure::Bounced, Some(&"x".repeat(300)));
    text(&n);
    assert!(message(&n, "no address").is_none());
}

#[test]
fn a_count_that_grew_is_another_message() {
    let mut n = notice(LetterFailure::Unknown, None);
    n.more = 1;
    let one = text(&n);
    assert!(one.contains("Subject: 1 more letter of yours failed\r\n"));
    n.more = 7;
    let seven = text(&n);
    assert!(seven.contains("7 more letters of yours failed, counted by recipient."));
    let id = |t: &str| {
        t.lines()
            .find(|l| l.starts_with("Message-ID"))
            .unwrap()
            .to_string()
    };
    assert_ne!(id(&one), id(&seven));
}
