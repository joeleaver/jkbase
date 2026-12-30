//! What a mail program is told when it sets itself up (docs/managed-mailboxes-design.md §8.6):
//! Thunderbird's autoconfig, Outlook's autodiscover and Apple's profile, written from one set of
//! server names, and the one question among them that comes as XML.
//!
//! **No password is in any of them:** the program asks its owner. Whatever came from outside is
//! escaped, though [`canonical_address`] has been over it.

use jkbase_common::mail_address::canonical_address;
use quick_xml::Reader;
use quick_xml::escape::{escape, resolve_predefined_entity};
use quick_xml::events::Event;
use sha2::{Digest, Sha256};

/// Outlook's own question and answer. Phones ask the same address for ActiveSync, which isn't here.
const OUTLOOK_ANSWER: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";
/// Deeper than any question goes.
const MAX_DEPTH: usize = 8;

/// One server name and how to reach it.
#[derive(Debug, Clone, Copy)]
pub struct Ports {
    pub imaps: u16,
    pub submissions: u16,
    /// STARTTLS.
    pub submission: u16,
    /// Calendars and contacts.
    pub https: u16,
}

pub const PORTS: Ports = Ports {
    imaps: 993,
    submissions: 465,
    submission: 587,
    https: 443,
};

/// The names a program is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailHosts {
    pub imap: String,
    pub smtp: String,
    /// Calendars and contacts.
    pub dav: String,
}

impl MailHosts {
    /// One name for everything.
    pub fn one(host: String) -> Self {
        Self {
            imap: host.clone(),
            smtp: host.clone(),
            dav: host,
        }
    }
}

/// Thunderbird's `config-v1.1.xml` for all of `domain`. The program puts the address in itself.
pub fn autoconfig(domain: &str, hosts: &MailHosts) -> String {
    let domain = escape(domain);
    let server = |tag: &str, kind: &str, host: &str, port: u16, socket: &str| {
        let host = escape(host);
        format!(
            r#"    <{tag} type="{kind}">
      <hostname>{host}</hostname>
      <port>{port}</port>
      <socketType>{socket}</socketType>
      <authentication>password-cleartext</authentication>
      <username>%EMAILADDRESS%</username>
    </{tag}>
"#
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<clientConfig version="1.1">
  <emailProvider id="{domain}">
    <domain>{domain}</domain>
    <displayName>{domain}</displayName>
    <displayShortName>{domain}</displayShortName>
{}{}{}  </emailProvider>
</clientConfig>
"#,
        server("incomingServer", "imap", &hosts.imap, PORTS.imaps, "SSL"),
        server("outgoingServer", "smtp", &hosts.smtp, PORTS.submissions, "SSL"),
        server("outgoingServer", "smtp", &hosts.smtp, PORTS.submission, "STARTTLS"),
    )
}

/// Outlook's settings for `address`.
pub fn autodiscover(address: &str, hosts: &MailHosts) -> String {
    let address = escape(address);
    let protocol = |kind: &str, host: &str, port: u16| {
        let host = escape(host);
        format!(
            "      <Protocol>
        <Type>{kind}</Type>
        <Server>{host}</Server>
        <Port>{port}</Port>
        <DomainRequired>off</DomainRequired>
        <LoginName>{address}</LoginName>
        <SPA>off</SPA>
        <SSL>on</SSL>
        <Encryption>SSL</Encryption>
        <AuthRequired>on</AuthRequired>
      </Protocol>
"
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">
  <Response xmlns="{OUTLOOK_ANSWER}">
    <Account>
      <AccountType>email</AccountType>
      <Action>settings</Action>
{}{}    </Account>
  </Response>
</Autodiscover>
"#,
        protocol("IMAP", &hosts.imap, PORTS.imaps),
        protocol("SMTP", &hosts.smtp, PORTS.submissions),
    )
}

/// The address an autodiscover question is about, in canonical form. `None`: it isn't one, or is
/// for another kind of answer.
///
/// No document type is taken, so there is no entity to expand or fetch: only XML's own five and
/// characters by number are known.
pub fn autodiscover_address(body: &[u8]) -> Option<String> {
    let mut reader = Reader::from_str(std::str::from_utf8(body).ok()?);
    let (mut path, mut address, mut schema) = (Vec::<String>::new(), None, None);
    loop {
        let more = match reader.read_event().ok()? {
            Event::Start(e) => {
                if path.len() == MAX_DEPTH {
                    return None;
                }
                path.push(e.local_name().as_ref().to_owned());
                if let Some(field) = field(&path, &mut address, &mut schema)
                    && field.replace(String::new()).is_some()
                {
                    return None; // asked twice: which one is meant?
                }
                continue;
            }
            Event::End(_) => {
                path.pop();
                continue;
            }
            Event::Text(t) => t.to_string(),
            Event::CData(t) => t.to_string(),
            Event::GeneralRef(r) => match r.resolve_char_ref().ok()? {
                Some(c) => c.to_string(),
                None => resolve_predefined_entity(&r)?.to_string(),
            },
            Event::DocType(_) | Event::PI(_) => return None,
            Event::Decl(_) | Event::Comment(_) | Event::Empty(_) => continue,
            Event::Eof => break,
        };
        if let Some(Some(text)) = field(&path, &mut address, &mut schema) {
            text.push_str(&more);
        }
    }
    if !path.is_empty() || schema.is_some_and(|s| s.trim() != OUTLOOK_ANSWER) {
        return None;
    }
    canonical_address(address?.trim())
}

/// Where the text at `path` belongs, if anywhere.
fn field<'a>(
    path: &[String],
    address: &'a mut Option<String>,
    schema: &'a mut Option<String>,
) -> Option<&'a mut Option<String>> {
    let [root, request, leaf] = path else {
        return None;
    };
    match (root.as_str(), request.as_str(), leaf.as_str()) {
        ("Autodiscover", "Request", "EMailAddress") => Some(address),
        ("Autodiscover", "Request", "AcceptableResponseSchema") => Some(schema),
        _ => None,
    }
}

/// An id that is the same each time for the same mailbox, so that a profile installed again takes
/// the place of the one before.
fn profile_id(platform: &str, address: &str, part: &str) -> String {
    let mut h = Sha256::new();
    for piece in ["jkbase mail profile", platform, address, part] {
        h.update((piece.len() as u64).to_be_bytes());
        h.update(piece);
    }
    let mut b: [u8; 16] = h.finalize()[..16].try_into().expect("32 bytes");
    // RFC 9562: version 8 (whoever makes it says how), variant 10.
    b[6] = b[6] & 0x0f | 0x80;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02X}")).collect();
    let (a, b, c, d, e) = (
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    );
    format!("{a}-{b}-{c}-{d}-{e}")
}

enum Plist<'a> {
    Text(&'a str),
    Number(u16),
    Is(bool),
}

fn dict(entries: &[(&str, Plist)]) -> String {
    let mut out = String::new();
    for (key, value) in entries {
        let value = match value {
            Plist::Text(s) => format!("<string>{}</string>", escape(*s)),
            Plist::Number(n) => format!("<integer>{n}</integer>"),
            Plist::Is(b) => format!("<{b}/>"),
        };
        out.push_str(&format!("<key>{key}</key>{value}\n"));
    }
    out
}

/// Apple's profile (`.mobileconfig`) for `address`: mail, calendars and contacts. Not signed, and
/// the device asks for the password as it installs it.
pub fn apple_profile(platform: &str, address: &str, hosts: &MailHosts) -> String {
    use Plist::{Is, Number, Text};
    let whole = profile_id(platform, address, "profile");
    let base = format!("{platform}.mailbox.{whole}");
    let payload = |part: &str, kind: &str, settings: &[(&str, Plist)]| {
        let (uuid, id) = (
            profile_id(platform, address, part),
            format!("{base}.{part}"),
        );
        let own = dict(&[
            ("PayloadType", Text(kind)),
            ("PayloadVersion", Number(1)),
            ("PayloadIdentifier", Text(&id)),
            ("PayloadUUID", Text(&uuid)),
            ("PayloadDisplayName", Text(address)),
        ]);
        format!("<dict>\n{own}{}</dict>\n", dict(settings))
    };
    let mail = payload(
        "mail",
        "com.apple.mail.managed",
        &[
            ("EmailAccountType", Text("EmailTypeIMAP")),
            ("EmailAccountDescription", Text(address)),
            ("EmailAddress", Text(address)),
            (
                "IncomingMailServerAuthentication",
                Text("EmailAuthPassword"),
            ),
            ("IncomingMailServerHostName", Text(&hosts.imap)),
            ("IncomingMailServerPortNumber", Number(PORTS.imaps)),
            ("IncomingMailServerUseSSL", Is(true)),
            ("IncomingMailServerUsername", Text(address)),
            (
                "OutgoingMailServerAuthentication",
                Text("EmailAuthPassword"),
            ),
            ("OutgoingMailServerHostName", Text(&hosts.smtp)),
            ("OutgoingMailServerPortNumber", Number(PORTS.submissions)),
            ("OutgoingMailServerUseSSL", Is(true)),
            ("OutgoingMailServerUsername", Text(address)),
            ("OutgoingPasswordSameAsIncomingPassword", Is(true)),
        ],
    );
    let calendars = payload(
        "calendars",
        "com.apple.caldav.account",
        &[
            ("CalDAVAccountDescription", Text(address)),
            ("CalDAVHostName", Text(&hosts.dav)),
            ("CalDAVPort", Number(PORTS.https)),
            ("CalDAVUseSSL", Is(true)),
            ("CalDAVUsername", Text(address)),
        ],
    );
    let contacts = payload(
        "contacts",
        "com.apple.carddav.account",
        &[
            ("CardDAVAccountDescription", Text(address)),
            ("CardDAVHostName", Text(&hosts.dav)),
            ("CardDAVPort", Number(PORTS.https)),
            ("CardDAVUseSSL", Is(true)),
            ("CardDAVUsername", Text(address)),
        ],
    );
    let about = dict(&[
        ("PayloadType", Text("Configuration")),
        ("PayloadVersion", Number(1)),
        ("PayloadIdentifier", Text(&base)),
        ("PayloadUUID", Text(&whole)),
        ("PayloadDisplayName", Text(address)),
        (
            "PayloadDescription",
            Text("Mail, calendars and contacts. Your device asks for the mailbox's password."),
        ),
    ]);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
{about}<key>PayloadContent</key>
<array>
{mail}{calendars}{contacts}</array>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
#[path = "client_setup_tests.rs"]
mod tests;
