//! `jkbase mail mailboxes server-name`: readable names for the mail servers
//! (docs/managed-mailboxes-design.md §4.1).

use clap::Subcommand;
use serde_json::{Value, json};

use super::mailbox::{At, text};
use super::{api_json, auth_client};

#[derive(Subcommand)]
pub enum ServerNameCommand {
    /// Give the mail servers a readable name on a verified mail domain of this project, such as
    /// mail.example.com, and show the DNS record it needs. The name they have always works too
    Set {
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// The servers' names, and how far each has got
    List {
        #[command(flatten)]
        at: At,
    },
    /// Look the name up in DNS now, and try again for its certificate
    Check {
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// Take a name away. Mail programs set up with it stop working. If it was ever in use it stays
    /// reserved for this project
    #[command(name = "rm", alias = "remove")]
    Remove {
        name: String,
        /// Give it up for good: whoever has the domain can then use it, and gets the passwords that
        /// old mail programs still send to it
        #[arg(long)]
        release: bool,
        #[command(flatten)]
        at: At,
    },
}

/// A name as a URL path segment. Checked, not escaped: a real one has nothing to escape.
fn name_segment(name: &str) -> anyhow::Result<&str> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
    let good = name.contains('.') && !name.starts_with('.') && name.bytes().all(plain);
    anyhow::ensure!(
        good,
        "'{name}' is not a server name such as mail.example.com"
    );
    Ok(name)
}

fn name_lines(n: &Value) -> String {
    let mut out = text(n, "name").to_string();
    if let Some(smtp) = n["smtp_name"].as_str() {
        out += &format!(" (sending: {smtp})");
    }
    let state = text(n, "state").replace('_', " ");
    out += &format!("\n  {state}: {}", text(n, "detail"));
    let r = &n["record"];
    if r.is_object() {
        let (name, kind, value) = (text(r, "name"), text(r, "type"), text(r, "value"));
        out += &format!("\n  DNS record: {name} {kind} {value}");
    }
    out
}

pub(super) async fn run_server_name(cmd: ServerNameCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    match cmd {
        ServerNameCommand::Set { name, at } => {
            let req = client.post(at.url("server-names")?);
            let n: Value = api_json(req.json(&json!({ "name": name })).send().await?).await?;
            println!("{}", name_lines(&n));
            if text(&n, "state") != "ready" {
                println!(
                    "It is checked every few minutes; until it is ready, mail programs are told the name they have now."
                );
            }
        }
        ServerNameCommand::Check { name, at } => {
            let path = format!("server-names/{}/check", name_segment(&name)?);
            println!(
                "{}",
                name_lines(&api_json(client.post(at.url(&path)?).send().await?).await?)
            );
        }
        ServerNameCommand::List { at } => {
            let all: Value = api_json(client.get(at.url("server-names")?).send().await?).await?;
            println!("{}\n  always works", text(&all, "default"));
            for n in all["names"].as_array().into_iter().flatten() {
                println!("{}", name_lines(n));
            }
        }
        ServerNameCommand::Remove { name, release, at } => {
            let path = format!("server-names/{}?release={release}", name_segment(&name)?);
            let done: Value = api_json(client.delete(at.url(&path)?).send().await?).await?;
            match done["kept"] == true {
                true => println!("Removed {name}. It stays reserved for this project."),
                false => println!("Removed {name}. It is free."),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_shows_its_state_and_the_record_it_needs() {
        let n = json!({"name": "mail.a.example", "state": "dns_missing", "detail": "no address",
            "record": {"name": "mail.a.example", "type": "CNAME", "value": "mbx-1.mail.b.example"}});
        let want = "mail.a.example\n  dns missing: no address\n  \
                    DNS record: mail.a.example CNAME mbx-1.mail.b.example";
        assert_eq!(name_lines(&n), want);
        assert!(name_segment("a.example/../plane").is_err());
    }
}
