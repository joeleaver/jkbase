//! `jkbase mail mailboxes|mailbox|admin`: managed mailboxes (docs/managed-mailboxes-design.md §10).

use clap::{Args, Subcommand};
use jkbase_common::backup::printable;
use serde_json::{Value, json};

use super::mailbox_access::{PasswordCommand, run_invite, run_password, run_settings};
use super::mailbox_export::run_export;
use super::mailbox_held::{HeldCommand, run_held};
use super::mailbox_disks::{give_up_disk, restore_lines};
use super::mailbox_off::{run_delete, run_disable};
use super::mailbox_restored::{plane_state, run_admin_restored, run_drop_queue, run_restored};
use super::mailbox_server_name::{ServerNameCommand, run_server_name};
use super::mailbox_upgrade::{Which, last_upgrade, run_upgrade};
use super::mail_outbound::{admin_post, project_segment};
use super::usage::fmt_bytes;
use super::{api_json, auth_client, resolve_project_id};

/// Which project, on which server.
#[derive(Args)]
pub struct At {
    #[arg(long)]
    project: Option<String>,
    #[arg(long, default_value = "https://api.jkbase.app")]
    api: String,
}

impl At {
    pub(super) fn url(self, path: &str) -> anyhow::Result<String> {
        let (api, id) = self.of()?;
        Ok(format!("{api}/projects/{id}/mail/{path}"))
    }

    /// The server, and the project's id.
    pub(super) fn of(self) -> anyhow::Result<(String, String)> {
        Ok((self.api, resolve_project_id(self.project)?))
    }

    #[cfg(test)]
    pub(super) fn new(api: &str, project: &str) -> Self {
        At {
            project: Some(project.into()),
            api: api.into(),
        }
    }
}

/// The operator's token, sent along only when asked. With it the commands that have the flag work on
/// any project, for its owner; a mailbox can have the names on the platform's own domain that only an
/// operator gives (postmaster, admin, …); and the first mailbox of the whole platform can be made,
/// and a project's mailboxes switched on before that one.
#[derive(Args)]
pub struct AsOperator {
    /// Act as the platform's operator too: to set mail up for a project that isn't yours (--project),
    /// to give an official name on the platform's own domain, to make the platform's first mailbox
    /// (after it no older jkbase starts there), or to switch on a project's mailboxes before that one
    #[arg(long, requires = "admin_token")]
    as_operator: bool,
    #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
}

impl AsOperator {
    /// What the next command needs too, to work on project `id` in the same way.
    pub(super) fn again(&self, id: &str) -> String {
        match self.as_operator {
            true => format!(" --project {id} --as-operator"),
            false => String::new(),
        }
    }

    pub(super) fn on(self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.admin_token {
            Some(t) if self.as_operator => req.header("X-Admin-Token", t),
            _ => req,
        }
    }
}

#[derive(Subcommand)]
pub enum MailboxesCommand {
    /// Give this project mailboxes (an operator approves its mail first: jkbase mail approval).
    /// Until the platform has its first mailbox, only an operator can (--as-operator)
    Enable {
        #[command(flatten)]
        operator: AsOperator,
        #[command(flatten)]
        at: At,
    },
    /// Switch this project's mailboxes off. Deletes nothing: enable brings everything back. Until
    /// then nobody can read or send mail, and mail that arrives is put off
    Disable {
        #[command(flatten)]
        at: At,
    },
    /// Delete ALL mail of this project for good: its mailboxes, their letters and their passwords.
    /// Only once they are switched off. The project, its website and its mail domains stay
    Delete {
        /// The project's name, instead of typing it when asked
        #[arg(long, value_name = "PROJECT")]
        confirm: Option<String>,
        #[command(flatten)]
        at: At,
    },
    /// Whether this project has mailboxes, and how many it can have
    Status {
        #[command(flatten)]
        operator: AsOperator,
        #[command(flatten)]
        at: At,
    },
    /// What the last restore of this project's mail from a copy changed: the waiting letters that were
    /// cancelled, and the mailboxes that were made again
    Restored {
        #[command(flatten)]
        at: At,
    },
    /// A readable name for the mail servers, such as mail.example.com
    ServerName {
        #[command(subcommand)]
        command: ServerNameCommand,
    },
}

#[derive(Subcommand)]
pub enum MailboxCommand {
    /// List mailboxes with their aliases, use and state
    List {
        #[command(flatten)]
        operator: AsOperator,
        #[command(flatten)]
        at: At,
    },
    /// Add a mailbox on a verified mail domain of this project
    Add {
        address: String,
        /// How much mail it can hold, such as 512M or 5G
        #[arg(long, value_parser = parse_size)]
        quota: Option<u64>,
        #[command(flatten)]
        operator: AsOperator,
        #[command(flatten)]
        at: At,
    },
    /// Change a mailbox's quota or aliases. Adding postmaster@ or abuse@ moves it here.
    Set {
        address: String,
        #[arg(long, value_parser = parse_size)]
        quota: Option<u64>,
        #[arg(long, value_name = "ADDRESS")]
        add_alias: Vec<String>,
        #[arg(long, value_name = "ADDRESS")]
        remove_alias: Vec<String>,
        #[command(flatten)]
        operator: AsOperator,
        #[command(flatten)]
        at: At,
    },
    /// Stop sign-in; mail still arrives
    Suspend {
        address: String,
        #[command(flatten)]
        at: At,
    },
    /// Allow sign-in again
    Resume {
        address: String,
        #[command(flatten)]
        at: At,
    },
    /// Delete a mailbox: mail to it is refused at once, and after 30 days its mail is destroyed
    #[command(name = "rm", alias = "remove")]
    Remove {
        address: String,
        #[command(flatten)]
        at: At,
    },
    /// Bring back a mailbox deleted less than 30 days ago
    Undelete {
        address: String,
        #[command(flatten)]
        at: At,
    },
    /// App passwords: one for each mail program that signs in to a mailbox
    #[command(subcommand)]
    Password(PasswordCommand),
    /// Make a link for whoever is to have the mailbox: it shows them one app password, once
    Invite {
        address: String,
        /// End the open link instead: nobody gets a password with it any more
        #[arg(long)]
        cancel: bool,
        #[command(flatten)]
        at: At,
    },
    /// Copy a mailbox's letters, calendars and contacts into a bucket of this project, as one tar
    /// archive. The mailbox gets a letter that says it was exported
    Export {
        address: String,
        /// Without it: how far the last export is
        #[arg(long)]
        bucket: Option<String>,
        #[command(flatten)]
        at: At,
    },
    /// Mail that waits because it couldn't be delivered: see it, have it tried again, delete it
    #[command(subcommand)]
    Held(HeldCommand),
    /// The server names and ports to enter in a mail program
    Settings {
        #[command(flatten)]
        at: At,
    },
    /// Who changed which mailbox, newest first
    Log {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[command(flatten)]
        at: At,
    },
}

/// Platform operators only.
#[derive(Subcommand)]
pub enum MailAdminCommand {
    /// Every project with mailboxes
    Planes {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// How many mailboxes a project can have
    Limits {
        project: String,
        #[arg(long)]
        mailboxes: usize,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Upgrade mail servers to the version this server has, one after the other: first the project
    /// with mail on the platform's own domain; the first that isn't upgraded ends it. Run again, it
    /// skips those that have that version. Each is out of reach while its mail disk is copied
    Upgrade {
        #[command(flatten)]
        which: Which,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Delete a mail disk that a restore replaced, or an upgrade's copy it kept: for good. All mail that
    /// came between the restored copy and the restore is only there. `planes` shows the names
    GiveUpDisk {
        project: String,
        /// Its name, as `planes` shows it
        disk: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// How the last restore of a project's mail stands: why it isn't through, and what it changed
    Restored {
        project: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Delete every letter that waits in the queue of a restored mail disk, also those to the project's own
    /// mailboxes: for good. Only after the steps of the restore failed; the owner is shown it
    DropRestoredQueue {
        project: String,
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Which project has mail on the platform's own domain, and its DNS records
    PlatformDomain {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Give one project mail on the platform's own domain: it can then write as the platform.
    /// Install the start check on the server first (docs/start-check.md)
    GrantPlatformDomain {
        project: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Take the platform's own domain back from a project; its signing keys are destroyed
    WithdrawPlatformDomain {
        project: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

/// `512M`, `2G`, or MiB if there is no unit.
fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let unit = |t: &&str| t.ends_with(['g', 'm']);
    let t = t.strip_suffix("ib").or(t.strip_suffix('b')).filter(unit).unwrap_or(&t);
    let (n, shift) = match t.as_bytes().last() {
        Some(b'g') => (&t[..t.len() - 1], 30),
        Some(b'm') => (&t[..t.len() - 1], 20),
        _ => (t, 20),
    };
    n.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| format!("'{s}' is not a size such as 512M or 5G"))
}

/// An address as a URL path segment. Checked, not escaped: a mailbox's has nothing to escape.
pub(super) fn address_segment(address: &str) -> anyhow::Result<String> {
    let a = address.trim().to_ascii_lowercase();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    match a.split_once('@') {
        Some((l, d)) if !l.is_empty() && !d.is_empty() && l.bytes().chain(d.bytes()).all(plain) => {
            Ok(a)
        }
        _ => anyhow::bail!("'{address}' is not a mailbox's address"),
    }
}

pub(super) fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

pub(super) fn date(v: &Value) -> Option<String> {
    v.as_u64().map(|s| super::db::fmt_ms(s.saturating_mul(1000)))
}

fn mailbox_lines(m: &Value) -> String {
    let size = |k: &str| fmt_bytes(m[k].as_u64().unwrap_or(0));
    let pending = if m["pending"] == true { ", pending" } else { "" };
    let mut out = format!(
        "{}  [{}{pending}]  {} of {}",
        text(m, "address"),
        text(m, "state"),
        size("used_bytes"),
        size("quota_bytes")
    );
    if let Some(d) = date(&m["purge_unix"]) {
        out.push_str(&format!("\n  its mail is destroyed after {d}"));
    }
    for a in m["aliases"].as_array().into_iter().flatten() {
        out.push_str(&format!("\n  also {}", a.as_str().unwrap_or("")));
    }
    out
}

fn print_plane(v: &Value) {
    println!("Mailboxes: at most {}, {}", v["max_mailboxes"], plane_state(v));
}

pub(super) async fn run_mailboxes(cmd: MailboxesCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    let req = match cmd {
        MailboxesCommand::Enable { operator, at } => operator.on(client.post(at.url("plane")?)),
        MailboxesCommand::Status { operator, at } => operator.on(client.get(at.url("plane")?)),
        MailboxesCommand::Disable { at } => return run_disable(&client, at).await,
        MailboxesCommand::Delete { confirm, at } => {
            return run_delete(&client, at, confirm, &mut std::io::stdin().lock()).await;
        }
        MailboxesCommand::Restored { at } => return run_restored(at).await,
        MailboxesCommand::ServerName { command } => return run_server_name(command).await,
    };
    print_plane(&api_json(req.send().await?).await?);
    Ok(())
}

pub(super) async fn run_mailbox(cmd: MailboxCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    let one = |at: At, address: &str, more: &str| -> anyhow::Result<String> {
        at.url(&format!("mailboxes/{}{more}", address_segment(address)?))
    };
    let req = match cmd {
        MailboxCommand::List { operator, at } => {
            let req = operator.on(client.get(at.url("mailboxes")?));
            let l: Vec<Value> = api_json(req.send().await?).await?;
            if l.is_empty() {
                println!("No mailboxes.");
            }
            for m in &l {
                println!("{}", mailbox_lines(m));
            }
            return Ok(());
        }
        MailboxCommand::Password(c) => return run_password(c).await,
        MailboxCommand::Invite { address, cancel, at } => return run_invite(&address, cancel, at).await,
        MailboxCommand::Export { address, bucket, at } => {
            return run_export(&address, bucket, at).await;
        }
        MailboxCommand::Held(c) => return run_held(c).await,
        MailboxCommand::Settings { at } => return run_settings(at).await,
        MailboxCommand::Log { limit, at } => {
            let req = client.get(at.url("changes")?).query(&[("limit", limit)]);
            let l: Vec<Value> = api_json(req.send().await?).await?;
            for e in &l {
                let at = date(&e["at_unix"]).unwrap_or_default();
                let (what, address) = (text(e, "what"), text(e, "address"));
                // A lost letter's sender is in it: a stranger's text.
                let detail = printable(text(e, "detail"));
                let letters = match e["count"].as_u64().unwrap_or(0) {
                    0 => String::new(),
                    1 => "1 letter: ".into(),
                    n => format!("{n} letters, the last: "),
                };
                println!("{at}  {what:<8} {address}  {letters}{detail}  ({})", text(e, "who"));
            }
            return Ok(());
        }
        MailboxCommand::Add {
            address,
            quota,
            operator,
            at,
        } => operator
            .on(client.post(at.url("mailboxes")?))
            .json(&json!({ "address": address.trim(), "quota_bytes": quota })),
        MailboxCommand::Set {
            address,
            quota,
            add_alias,
            remove_alias,
            operator,
            at,
        } => {
            if quota.is_none() && add_alias.is_empty() && remove_alias.is_empty() {
                anyhow::bail!("nothing to change: give --quota, --add-alias or --remove-alias");
            }
            let req = client.patch(one(at, &address, "")?);
            operator.on(req).json(&json!({
                "quota_bytes": quota,
                "add_aliases": add_alias,
                "remove_aliases": remove_alias,
            }))
        }
        MailboxCommand::Suspend { address, at } => client
            .patch(one(at, &address, "")?)
            .json(&json!({ "suspended": true })),
        MailboxCommand::Resume { address, at } => client
            .patch(one(at, &address, "")?)
            .json(&json!({ "suspended": false })),
        MailboxCommand::Remove { address, at } => client.delete(one(at, &address, "")?),
        MailboxCommand::Undelete { address, at } => client.post(one(at, &address, "/restore")?),
    };
    let m: Value = api_json(req.send().await?).await?;
    println!("{}", mailbox_lines(&m));
    Ok(())
}

fn print_admin(p: &Value) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    println!("{}", admin_lines(p, now.map_or(0, |d| d.as_secs())));
}

fn admin_lines(p: &Value, now: u64) -> String {
    let mut out = format!(
        "{}  [{}]  {} of {} mailboxes  owner {}  {}",
        text(p, "project_id"),
        text(p, "state"),
        p["mailboxes"].as_u64().map_or("?".into(), |n| n.to_string()),
        p["max_mailboxes"],
        text(p, "tenant_id"),
        text(p, "mbx_id")
    );
    if let Some(why) = p["failure"].as_str() {
        // It may quote what the project's own machine said.
        out += &format!("\n    failed: {}", printable(why));
    }
    if let Some(line) = last_upgrade(p) {
        out += &format!("\n    {line}");
    }
    // Left out by an older server, and before there is a disk.
    if let Some(b) = p.get("backup").filter(|b| !b.is_null()) {
        let lines = serde_json::from_value(b.clone()).map(|b| super::backup_mail::lines(&b, now));
        let lines = lines.unwrap_or_else(|_| vec!["UNKNOWN: this program can't read the answer".into()]);
        out += &format!("\n    copies: {}", lines.join("\n      "));
    }
    out += &restore_lines(p);
    out
}

fn budget_line(b: &Value) -> String {
    let mut line = format!(
        "Memory for mail VMs: {} of {} MiB reserved, {} MiB each",
        b["reserved_mib"], b["budget_mib"], b["per_project_mib"]
    );
    if b["deleted_mib"].as_u64().is_some_and(|n| n > 0) {
        line += &format!(" ({} MiB by deleted ones, until their VMs are gone)", b["deleted_mib"]);
    }
    line
}

const PLATFORM_DOMAIN: &str = "/admin/mail/platform-domain";

fn print_platform_domain(v: &Value) {
    println!("Held by {} (owner {})", text(v, "project_id"), text(v, "tenant_id"));
    super::mail::print_domain(v);
}

pub(super) async fn run_mail_admin(cmd: MailAdminCommand) -> anyhow::Result<()> {
    match cmd {
        MailAdminCommand::Planes { admin_token, api } => {
            let req = auth_client()?.get(format!("{api}/admin/mail/planes"));
            let token = admin_token.as_str();
            let resp = req.header("X-Admin-Token", token).send().await?;
            let l: Vec<Value> = api_json(resp).await?;
            if l.is_empty() {
                println!("No project has mailboxes.");
            }
            l.iter().for_each(print_admin);
            let req = auth_client()?.get(format!("{api}/admin/mail/budget"));
            let resp = req.header("X-Admin-Token", token).send().await?;
            // A server from before the budget has none to show.
            if resp.status() != reqwest::StatusCode::NOT_FOUND {
                println!("{}", budget_line(&api_json(resp).await?));
            }
        }
        MailAdminCommand::GiveUpDisk { project, disk, admin_token, api } => {
            println!("{}", give_up_disk(&api, &admin_token, &project, &disk).await?)
        }
        MailAdminCommand::Restored { project, admin_token, api } => {
            run_admin_restored(&api, &admin_token, &project).await?
        }
        MailAdminCommand::DropRestoredQueue { project, yes, admin_token, api } => {
            run_drop_queue(&api, &admin_token, &project, yes).await?
        }
        MailAdminCommand::Limits {
            project,
            mailboxes,
            admin_token,
            api,
        } => {
            let path = format!("/admin/mail/planes/{}/limits", project_segment(&project)?);
            let body = json!({ "max_mailboxes": mailboxes });
            print_admin(&admin_post(&api, &path, &admin_token, body).await?);
        }
        MailAdminCommand::Upgrade {
            which,
            admin_token,
            api,
        } => run_upgrade(which, &admin_token, &api).await?,
        MailAdminCommand::PlatformDomain { admin_token, api } => {
            let req = auth_client()?.get(format!("{api}{PLATFORM_DOMAIN}"));
            let resp = req.header("X-Admin-Token", admin_token).send().await?;
            print_platform_domain(&api_json(resp).await?);
        }
        MailAdminCommand::GrantPlatformDomain {
            project,
            admin_token,
            api,
        } => {
            let body = json!({ "project": project_segment(&project)? });
            let v = admin_post(&api, PLATFORM_DOMAIN, &admin_token, body).await?;
            print_platform_domain(&v);
            let domain = text(&v, "domain");
            println!("\nAdd the records, then: jkbase mail domain verify {domain} --project {project}");
        }
        MailAdminCommand::WithdrawPlatformDomain {
            project,
            admin_token,
            api,
        } => {
            let path = format!("{api}{PLATFORM_DOMAIN}/{}", project_segment(&project)?);
            let req = auth_client()?.delete(path);
            let resp = req.header("X-Admin-Token", admin_token).send().await?;
            if !resp.status().is_success() {
                api_json::<Value>(resp).await?;
            }
            println!("'{project}' no longer has the platform's domain. Delete its DNS records now.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (s, want) in [("512M", 512 << 20), ("2G", 2 << 30), ("2gib", 2 << 30), ("700", 700 << 20)] {
            assert_eq!(parse_size(s), Ok(want), "{s}");
        }
        for s in ["", "G", "-1G", "1.5G", "2T", "512B", "99999999999999G"] {
            assert!(parse_size(s).is_err(), "{s}");
        }
    }

    #[test]
    fn an_address_cannot_leave_its_path_segment() {
        assert_eq!(address_segment(" Jo.B@X.example ").unwrap(), "jo.b@x.example");
        for a in ["", "jo", "@x.example", "jo@", "a/b@x", "a@x/../y", "a?b@x", "a@b@c", "a%2f@x"] {
            assert!(address_segment(a).is_err(), "{a}");
        }
    }

    #[test]
    fn the_budget_as_printed() {
        let b = |deleted| json!({"budget_mib": 6400, "reserved_mib": 1280, "deleted_mib": deleted, "per_project_mib": 640});
        let line = "Memory for mail VMs: 1280 of 6400 MiB reserved, 640 MiB each";
        assert_eq!(budget_line(&b(0)), line);
        assert_eq!(
            budget_line(&b(640)),
            format!("{line} (640 MiB by deleted ones, until their VMs are gone)")
        );
    }

    /// Also from a server that knows nothing of upgrades.
    #[test]
    fn a_plane_as_printed() {
        let mut p = json!({
            "project_id": "a", "state": "failed", "mailboxes": 1, "max_mailboxes": 5,
            "tenant_id": "t1", "mbx_id": "m1", "failure": "no\u{1b}[2J disk",
        });
        let lines = "a  [failed]  1 of 5 mailboxes  owner t1  m1\n    failed: no\\u{1b}[2J disk";
        assert_eq!(admin_lines(&p, 9), lines);
        p["upgrade"] = json!({"step": "went_back", "begun_unix": 0, "why": "no room", "refused": true});
        let last = admin_lines(&p, 9).replace(lines, "");
        assert!(last.starts_with("\n    upgrade of 1970-01-01"), "{last}");
        assert!(last.contains("no room") && last.lines().count() == 2, "{last}");
        // Why a copy failed, and what is lost by it.
        p["upgrade"] = Value::Null;
        p["backup"] = json!({"state": "no-copy", "since_unix": 0, "last_copy": null, "last_checked": null,
            "newer_copy_bad": false, "late": true, "last_attempt": {"at_unix": 0, "failed": "no-room"}});
        let copies = admin_lines(&p, 7200);
        for said in ["copies: NO good copy yet", "ALL mail is lost", "LATE", "2 hours ago, failed: the server had no room"] {
            assert!(copies.contains(said), "{said}: {copies}");
        }
        p["backup"] = json!("else");
        assert!(admin_lines(&p, 9).contains("copies: UNKNOWN"));
    }

    #[test]
    fn a_mailbox_as_printed() {
        let m = json!({
            "address": "jo@x.example", "aliases": ["abuse@x.example"], "state": "active",
            "pending": true, "quota_bytes": 2u64 << 30, "used_bytes": 0,
        });
        assert_eq!(
            mailbox_lines(&m),
            "jo@x.example  [active, pending]  0 B of 2.00 GiB\n  also abuse@x.example"
        );
    }

    /// The operator's token goes along only when asked, though it may be in the environment.
    #[test]
    fn the_operators_token_is_sent_only_when_asked() {
        let sent = |as_operator| {
            let op = AsOperator {
                as_operator,
                admin_token: Some("adm".into()),
            };
            let req = op.on(reqwest::Client::new().get("http://localhost/"));
            req.build().unwrap().headers().contains_key("X-Admin-Token")
        };
        assert!(sent(true) && !sent(false));
    }
}
