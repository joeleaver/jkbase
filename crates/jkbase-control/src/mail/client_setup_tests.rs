use super::*;

const HOST: &str = "mbx-1.mail.jkbase.test";

fn at_host() -> MailHosts {
    MailHosts::one(HOST.into())
}

/// The text of every element, by its path; it must be well-formed.
fn read(xml: &str) -> Vec<(String, String)> {
    let mut reader = Reader::from_str(xml);
    let (mut path, mut out) = (Vec::<String>::new(), Vec::new());
    loop {
        match reader.read_event().unwrap() {
            Event::Start(e) => path.push(e.name().as_ref().to_owned()),
            Event::Empty(e) => {
                let name = e.name().as_ref().to_owned();
                out.push((path.join("/"), name));
            }
            Event::End(_) => {
                path.pop();
            }
            Event::Text(t) if !t.trim().is_empty() => {
                out.push((path.join("/"), t.to_string()));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    assert!(path.is_empty());
    out
}

fn all<'a>(read: &'a [(String, String)], leaf: &str) -> Vec<&'a str> {
    let at = |p: &String| p.rsplit('/').next() == Some(leaf);
    let found = read.iter().filter(|(p, _)| at(p));
    found.map(|(_, v)| v.as_str()).collect()
}

fn question(address: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006">
  <Request><EMailAddress>{address}</EMailAddress>
  <AcceptableResponseSchema>{OUTLOOK_ANSWER}</AcceptableResponseSchema></Request>
</Autodiscover>"#
    )
}

fn asks(xml: &str) -> Option<String> {
    autodiscover_address(xml.as_bytes())
}

#[test]
fn thunderbird_is_told_the_servers_with_tls_and_no_address() {
    let xml = read(&autoconfig("a.example", &at_host()));
    assert_eq!(all(&xml, "domain"), ["a.example"]);
    assert_eq!(all(&xml, "hostname"), [HOST; 3]);
    assert_eq!(all(&xml, "port"), ["993", "465", "587"]);
    assert_eq!(all(&xml, "socketType"), ["SSL", "SSL", "STARTTLS"]);
    assert_eq!(all(&xml, "username"), ["%EMAILADDRESS%"; 3]);
}

#[test]
fn outlook_is_told_the_servers_with_tls() {
    let xml = read(&autodiscover("jo@a.example", &at_host()));
    assert_eq!(all(&xml, "Type"), ["IMAP", "SMTP"]);
    assert_eq!(all(&xml, "Server"), [HOST; 2]);
    assert_eq!(all(&xml, "Port"), ["993", "465"]);
    assert_eq!(all(&xml, "SSL"), ["on"; 2]);
    assert_eq!(all(&xml, "LoginName"), ["jo@a.example"; 2]);
}

#[test]
fn an_address_stays_text() {
    // `&` and `'` may be in a local part.
    let address = "a&b'c@a.example";
    for xml in [
        autodiscover(address, &at_host()),
        apple_profile("jkbase.test", address, &at_host()),
    ] {
        assert!(xml.contains("a&amp;b&apos;c@a.example"), "{xml}");
        assert!(!xml.contains(address));
    }
}

#[test]
fn the_question_is_read_as_outlook_and_others_write_it() {
    let jo = Some("jo@a.example".to_string());
    assert_eq!(asks(&question("Jo@A.example")), jo);
    assert_eq!(asks(&question(" jo&#64;a.example\n")), jo);
    let amp = asks(&question("a&amp;b@a.example"));
    assert_eq!(amp.as_deref(), Some("a&b@a.example"));
    // With a prefix, and without saying which answer it takes.
    let prefixed = "<x:Autodiscover xmlns:x='u'><x:Request><x:EMailAddress>jo@a.example\
                    </x:EMailAddress></x:Request></x:Autodiscover>";
    assert_eq!(asks(prefixed), jo);
}

#[test]
fn an_address_in_cdata_or_across_line_ends_is_read() {
    let jo = Some("jo@a.example".to_string());
    assert_eq!(asks(&question("<![CDATA[jo@a.example]]>")), jo);
    assert_eq!(asks(&question("\r\n\tjo@a.example\r\n")), jo);
}

#[test]
fn a_broken_entity_or_reference_refuses_the_question() {
    for text in [
        "&",
        "&amp",
        "&;",
        "&nope;",
        "&#0;",
        "&#xFFFE;",
        "&#65535;",
        "&#x110000;",
    ] {
        let q =
            question("jo@a.example").replacen("<Request>", &format!("<a>{text}</a><Request>"), 1);
        assert_eq!(asks(&q), None, "{text}");
    }
}

#[test]
fn no_entity_is_expanded_or_fetched() {
    let with = |doctype: &str| {
        let q = question("&e;@a.example");
        q.replacen("<Autodiscover", &format!("{doctype}<Autodiscover"), 1)
    };
    for doctype in [
        "",
        "<!DOCTYPE a [<!ENTITY e 'jo'>]>",
        "<!DOCTYPE a [<!ENTITY e SYSTEM 'file:///etc/hostname'>]>",
        "<!DOCTYPE a SYSTEM 'http://192.0.2.1/a.dtd'>",
    ] {
        assert_eq!(asks(&with(doctype)), None, "{doctype}");
    }
    // Not even where no entity is used.
    let plain = question("jo@a.example").replacen("<Auto", "<!DOCTYPE a><Auto", 1);
    assert_eq!(asks(&plain), None);
}

#[test]
fn what_is_no_question_is_refused() {
    let twice = question("jo@a.example").replace(
        "<Request>",
        "<Request><EMailAddress>x@b.example</EMailAddress>",
    );
    let phone = question("jo@a.example").replace(OUTLOOK_ANSWER, "mobilesync/responseschema/2006");
    let cut = question("jo@a.example").replace("</Autodiscover>", "");
    let deep = "<a>".repeat(4000);
    for bad in [
        "",
        "{}",
        "<a/>",
        &question(""),
        &question("jo"),
        &question("jo@a.example<b>c</b>").replace("</b>", ""),
        &twice,
        &phone,
        &cut,
        &deep,
    ] {
        assert_eq!(asks(bad), None, "{bad:.80}");
    }
    assert_eq!(autodiscover_address(b"\xff\xfe<\0"), None);
}

#[test]
fn the_profile_covers_mail_calendars_and_contacts_without_a_password() {
    let text = apple_profile("jkbase.test", "jo@a.example", &at_host());
    // Its document type is Apple's, by name.
    let xml = read(&text);
    let keys = all(&xml, "key");
    let value = |key: &str| {
        let i = xml.iter().position(|(_, v)| v == key).unwrap();
        xml[i + 1].1.as_str()
    };
    for (host, port, tls, number) in [
        (
            "IncomingMailServerHostName",
            "IncomingMailServerPortNumber",
            "IncomingMailServerUseSSL",
            "993",
        ),
        (
            "OutgoingMailServerHostName",
            "OutgoingMailServerPortNumber",
            "OutgoingMailServerUseSSL",
            "465",
        ),
        ("CalDAVHostName", "CalDAVPort", "CalDAVUseSSL", "443"),
        ("CardDAVHostName", "CardDAVPort", "CardDAVUseSSL", "443"),
    ] {
        assert_eq!(
            (value(host), value(port), value(tls)),
            (HOST, number, "true")
        );
    }
    let password = |k: &&&str| k.contains("Password");
    assert_eq!(
        keys.iter().filter(password).collect::<Vec<_>>(),
        [&"OutgoingPasswordSameAsIncomingPassword"]
    );
}

#[test]
fn a_profile_replaces_only_the_same_mailboxs() {
    let ids = |address: &str| {
        let text = apple_profile("jkbase.test", address, &at_host());
        let xml = read(&text);
        let mut out = Vec::new();
        for pair in xml.windows(2) {
            if pair[0].1 == "PayloadUUID" || pair[0].1 == "PayloadIdentifier" {
                out.push(pair[1].1.clone());
            }
        }
        out
    };
    let jo = ids("jo@a.example");
    assert_eq!(jo, ids("jo@a.example"));
    let mut each = [jo, ids("al@a.example")].concat();
    each.sort();
    each.dedup();
    assert_eq!(each.len(), 16, "four parts, two ids, two mailboxes");
}
