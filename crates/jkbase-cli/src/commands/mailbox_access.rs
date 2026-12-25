//! `jkbase mail mailbox password|invite|settings`: who gets into a mailbox, and with what.
//! A new password or link is printed once and kept nowhere, here or on the server.

use clap::Subcommand;
use serde_json::{Value, json};

use super::mailbox::{At, address_segment, date, text};
use super::{api_json, auth_client};

#[derive(Subcommand)]
pub enum PasswordCommand {
    /// Make an app password for a mailbox and show it, this once
    Add {
        address: String,
        /// What it is for, such as "Jo's phone"
        #[arg(long)]
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// List a mailbox's app passwords by name, never the passwords themselves, and its open setup
    /// link
    List {
        address: String,
        #[command(flatten)]
        at: At,
    },
    /// Revoke an app password: from then on nobody signs in with it. All mail programs of the
    /// project are cut off, and connect again by themselves
    #[command(name = "rm", alias = "remove")]
    Remove {
        address: String,
        /// Its tag, from `jkbase mail mailbox password list`
        tag: String,
        #[command(flatten)]
        at: At,
    },
}

/// A tag as a URL path segment. Checked, not escaped: a real one has nothing to escape.
fn tag_segment(tag: &str) -> anyhow::Result<&str> {
    let tag = tag.trim();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    if tag.is_empty() || !tag.bytes().all(plain) {
        anyhow::bail!(
            "'{tag}' is not an app password's tag; `jkbase mail mailbox password list` shows them"
        );
    }
    Ok(tag)
}

fn password_line(p: &Value) -> String {
    let made = date(&p["created_unix"]).unwrap_or_default();
    let lost = match text(p, "state") {
        "lost" => "  (the mail server no longer has it: make a new one)",
        _ => "",
    };
    format!(
        "{}  [{}]  {}  made {made}{lost}",
        text(p, "tag"),
        text(p, "state"),
        text(p, "name")
    )
}

/// `null` if none is open.
fn open_link_line(address: &str, link: &Value) -> Option<String> {
    let made = date(&link["created_unix"])?;
    let until = date(&link["expires_unix"])?;
    Some(format!(
        "A setup link is open: made {made}, works once until {until}. To cancel it:\n\
         jkbase mail mailbox invite {address} --cancel"
    ))
}

fn server_line(what: &str, s: &Value) -> String {
    let security = match text(s, "security") {
        "tls" => "SSL/TLS",
        "starttls" => "STARTTLS",
        other => other,
    };
    format!(
        "{what}  {}  port {}  {security}",
        text(s, "host"),
        s["port"]
    )
}

fn settings_lines(s: &Value) -> String {
    [
        server_line("Incoming (IMAP)", &s["imap"]),
        server_line("Outgoing (SMTP)", &s["smtp"]),
        server_line("  or, if it can't do that", &s["smtp_starttls"]),
    ]
    .join("\n")
}

fn new_password_lines(p: &Value) -> String {
    format!(
        "App password \"{}\" ({}). It is shown this once; nobody can look it up later.\n\n\
         User name  {}\nPassword   {}\n\n{}",
        text(p, "name"),
        text(p, "tag"),
        text(p, "address"),
        text(p, "password"),
        settings_lines(&p["settings"])
    )
}

pub(super) async fn run_password(cmd: PasswordCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    let of = |at: At, address: &str, more: &str| -> anyhow::Result<String> {
        at.url(&format!(
            "mailboxes/{}/passwords{more}",
            address_segment(address)?
        ))
    };
    match cmd {
        PasswordCommand::Add { address, name, at } => {
            let req = client
                .post(of(at, &address, "")?)
                .json(&json!({ "name": name }));
            let made: Value = api_json(req.send().await?).await?;
            println!("{}", new_password_lines(&made));
        }
        PasswordCommand::List { address, at } => {
            let mailbox = at.url(&format!("mailboxes/{}", address_segment(&address)?))?;
            let get = |what| client.get(format!("{mailbox}/{what}")).send();
            let l: Vec<Value> = api_json(get("passwords").await?).await?;
            if l.is_empty() {
                println!("No app passwords.");
            }
            for p in &l {
                println!("{}", password_line(p));
            }
            let link: Value = api_json(get("setup-link").await?).await?;
            if let Some(line) = open_link_line(address.trim(), &link) {
                println!("{line}");
            }
        }
        PasswordCommand::Remove { address, tag, at } => {
            let url = of(at, &address, &format!("/{}", tag_segment(&tag)?))?;
            let _: Value = api_json(client.delete(url).send().await?).await?;
            println!("Revoked. Nobody signs in with it any more.");
        }
    }
    Ok(())
}

pub(super) async fn run_invite(address: &str, cancel: bool, at: At) -> anyhow::Result<()> {
    let url = at.url(&format!(
        "mailboxes/{}/setup-link",
        address_segment(address)?
    ))?;
    let client = auth_client()?;
    if cancel {
        let _: Value = api_json(client.delete(url).send().await?).await?;
        println!("Cancelled. The setup link for {address} no longer works.");
        return Ok(());
    }
    let link: Value = api_json(client.post(url).send().await?).await?;
    println!("{}\n", text(&link, "url"));
    let until = date(&link["expires_unix"]).unwrap_or_default();
    println!(
        "Send this to whoever is to have {address}, and to nobody else: whoever opens it first"
    );
    println!("gets a password. It works once, until {until}; an earlier link no longer does.");
    Ok(())
}

pub(super) async fn run_settings(at: At) -> anyhow::Result<()> {
    let s: Value = api_json(
        auth_client()?
            .get(at.url("client-settings")?)
            .send()
            .await?,
    )
    .await?;
    println!("{}", settings_lines(&s));
    println!("The user name is the mailbox's address, the password an app password of it:");
    println!("jkbase mail mailbox password add <ADDRESS> --name <WHAT FOR>");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_cannot_leave_its_path_segment() {
        assert_eq!(tag_segment(" pw-0a1b ").unwrap(), "pw-0a1b");
        for t in ["", "..", "a/b", "a?b", "a%2fb", "a b", "é"] {
            assert!(tag_segment(t).is_err(), "{t}");
        }
    }

    #[test]
    fn a_new_password_as_printed() {
        let server = |port, security| json!({"host": "mbx-0a.mail.x.example", "port": port, "security": security});
        let p = json!({
            "tag": "pw-1", "name": "phone", "address": "jo@x.example", "password": "s3cret",
            "settings": {"imap": server(993, "tls"), "smtp": server(465, "tls"),
                "smtp_starttls": server(587, "starttls")},
        });
        assert_eq!(
            new_password_lines(&p),
            "App password \"phone\" (pw-1). It is shown this once; nobody can look it up later.\n\n\
             User name  jo@x.example\nPassword   s3cret\n\n\
             Incoming (IMAP)  mbx-0a.mail.x.example  port 993  SSL/TLS\n\
             Outgoing (SMTP)  mbx-0a.mail.x.example  port 465  SSL/TLS\n  \
             or, if it can't do that  mbx-0a.mail.x.example  port 587  STARTTLS"
        );
    }

    #[test]
    fn an_open_link_says_until_when_and_how_to_cancel_it() {
        let link = json!({"created_unix": 0, "expires_unix": 604800});
        let line = open_link_line("jo@x.example", &link).unwrap();
        let (made, until) = (date(&json!(0)).unwrap(), date(&json!(604800)).unwrap());
        assert!(line.contains(&format!("made {made}, works once until {until}")));
        assert!(line.ends_with("mailbox invite jo@x.example --cancel"));
        assert_eq!(open_link_line("jo@x.example", &Value::Null), None);
    }

    #[test]
    fn a_lost_password_says_what_to_do() {
        let p = |state| json!({"tag": "pw-1", "name": "phone", "state": state, "created_unix": 0});
        assert!(password_line(&p("active")).starts_with("pw-1  [active]  phone  made "));
        assert!(password_line(&p("lost")).ends_with("make a new one)"));
    }
}
