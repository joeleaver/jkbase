//! `jkbase mail`: managed mail (docs/managed-mail-design.md): the project's mail approval
//! ([`super::mail_approval`], needed before anything else), sending domains (with their DKIM
//! keys) and mail keys (M1); outbound approval, the suppression list and the log (M2,
//! [`super::mail_outbound`]). Apps send over HTTPS at `mail.{domain}/v1/send` with a mail key.

use clap::Subcommand;
use serde_json::Value;

use super::mail_approval::{ApprovalCommand, run_approval};
use super::mail_outbound::{OutboundCommand, SuppressionCommand, run_log, run_outbound, run_suppression};
use super::mailbox::{AsOperator, MailAdminCommand, MailboxCommand, MailboxesCommand, run_mail_admin, run_mailbox, run_mailboxes};
use super::{api_json, auth_client, resolve_project_id};

#[derive(Subcommand)]
pub enum MailCommand {
    /// Mail approval: every kind of mail needs an operator's approval of the project first
    #[command(subcommand)]
    Approval(ApprovalCommand),
    /// Manage the domains this project sends mail from
    #[command(subcommand)]
    Domain(MailDomainCommand),
    /// Manage mail keys (the `jkmk_` bearer your app sends mail with)
    #[command(subcommand)]
    Key(MailKeyCommand),
    /// Outbound approval and status (sending needs an operator's approval first)
    #[command(subcommand)]
    Outbound(OutboundCommand),
    /// The addresses this project won't send to
    #[command(subcommand)]
    Suppression(SuppressionCommand),
    /// Give this project mailboxes people can read their mail in
    #[command(subcommand)]
    Mailboxes(MailboxesCommand),
    /// Manage this project's mailboxes and their aliases
    #[command(subcommand)]
    Mailbox(MailboxCommand),
    /// Platform operators: every project's mailboxes
    #[command(subcommand)]
    Admin(MailAdminCommand),
    /// Recent sends: envelope, state and provider outcomes (never content)
    Log {
        /// Only sends that failed
        #[arg(long)]
        failed: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

#[derive(Subcommand)]
pub enum MailDomainCommand {
    /// Add a sending domain. It must already be a verified custom domain of this project.
    Add {
        domain: String,
        #[command(flatten)]
        operator: AsOperator,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// List sending domains with their status and DNS records
    List {
        #[command(flatten)]
        operator: AsOperator,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Check the domain's DNS records; on success the domain is verified and its DKIM key minted
    Verify {
        domain: String,
        #[command(flatten)]
        operator: AsOperator,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Rotate the domain's DKIM key (no DNS change needed: both selectors are CNAMEd already)
    Rotate {
        domain: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Stop sending from a domain (its DKIM keys are deleted)
    #[command(alias = "rm")]
    Remove {
        domain: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

#[derive(Subcommand)]
pub enum MailKeyCommand {
    /// Create a mail key (the secret is shown ONCE)
    Create {
        /// Optional label (e.g. web-backend)
        #[arg(long, default_value = "")]
        label: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// List mail keys (ids + labels; secrets are never shown)
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Revoke a mail key
    #[command(alias = "rm")]
    Revoke {
        key_id: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

pub(super) async fn run_mail(cmd: MailCommand) -> anyhow::Result<()> {
    match cmd {
        MailCommand::Approval(c) => run_approval(c).await,
        MailCommand::Domain(c) => run_domain(c).await,
        MailCommand::Key(c) => run_key(c).await,
        MailCommand::Outbound(c) => run_outbound(c).await,
        MailCommand::Suppression(c) => run_suppression(c).await,
        MailCommand::Mailboxes(c) => run_mailboxes(c).await,
        MailCommand::Mailbox(c) => run_mailbox(c).await,
        MailCommand::Admin(c) => run_mail_admin(c).await,
        MailCommand::Log { failed, limit, project, api } => run_log(project, failed, limit, api).await,
    }
}

/// A domain as a URL path segment. Domains are LDH names, so anything else is refused here rather
/// than spliced into the path.
fn domain_segment(domain: &str) -> anyhow::Result<String> {
    let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if d.is_empty() || !d.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') {
        anyhow::bail!("'{domain}' is not a valid domain name");
    }
    Ok(d)
}

fn print_records(records: &Value) {
    for r in records.as_array().into_iter().flatten() {
        let opt = if r["required"].as_bool() == Some(false) { " (optional)" } else { "" };
        println!(
            "    {:<5} {}  →  {}{opt}",
            r["type"].as_str().unwrap_or(""),
            r["name"].as_str().unwrap_or(""),
            r["value"].as_str().unwrap_or("")
        );
    }
}

pub(super) fn print_domain(d: &Value) {
    println!("{}  [{}]", d["domain"].as_str().unwrap_or(""), d["status"].as_str().unwrap_or(""));
    if let Some(active) = d["dkim"]["active_selector"].as_str() {
        let mut line = format!("  DKIM: signing with {active}");
        if let Some(p) = d["dkim"]["pending"]["selector"].as_str() {
            line.push_str(&format!(", rotating to {p}"));
        }
        println!("{line}");
    }
    println!("  DNS records to add at your DNS provider:");
    print_records(&d["records"]);
}

async fn run_domain(cmd: MailDomainCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    match cmd {
        MailDomainCommand::Add { domain, operator, project, api } => {
            let id = resolve_project_id(project)?;
            let again = operator.again(&id);
            let resp = operator
                .on(client.post(format!("{api}/projects/{id}/mail/domains")))
                .json(&serde_json::json!({ "domain": domain }))
                .send()
                .await?;
            let d: Value = api_json(resp).await?;
            print_domain(&d);
            let domain = d["domain"].as_str().unwrap_or(&domain);
            println!("\nThen run: jkbase mail domain verify {domain}{again}");
        }
        MailDomainCommand::List { operator, project, api } => {
            let id = resolve_project_id(project)?;
            let req = client.get(format!("{api}/projects/{id}/mail/domains"));
            let resp = operator.on(req).send().await?;
            let list: Vec<Value> = api_json(resp).await?;
            if list.is_empty() {
                println!("No mail domains for project '{id}'.");
            }
            for d in &list {
                print_domain(d);
            }
        }
        MailDomainCommand::Verify { domain, operator, project, api } => {
            let id = resolve_project_id(project)?;
            let seg = domain_segment(&domain)?;
            let resp = operator
                .on(client.post(format!("{api}/projects/{id}/mail/domains/{seg}/verify")))
                .send()
                .await?;
            let v: Value = api_json(resp).await?;
            for c in v["checks"].as_array().into_iter().flatten() {
                // For mail programs only: the domain is verified without them.
                let opt = if c["type"] == "SRV" { " (optional)" } else { "" };
                println!(
                    "  {:<13} {} {}  →  {}{opt}",
                    c["result"].as_str().unwrap_or(""),
                    c["type"].as_str().unwrap_or(""),
                    c["name"].as_str().unwrap_or(""),
                    c["expected"].as_str().unwrap_or("")
                );
            }
            match v["status"].as_str() {
                Some("verified") => println!("'{seg}' is verified."),
                Some(s) => println!("'{seg}' is {s}: add the missing records and run verify again."),
                None => {}
            }
        }
        MailDomainCommand::Rotate { domain, project, api } => {
            let id = resolve_project_id(project)?;
            let seg = domain_segment(&domain)?;
            let resp = client
                .post(format!("{api}/projects/{id}/mail/domains/{seg}/rotate"))
                .send()
                .await?;
            let d: Value = api_json(resp).await?;
            println!(
                "Started DKIM rotation for '{seg}': the new key signs once its DNS record has been \
                 visible for an hour; the old one is retired a week later."
            );
            print_domain(&d);
        }
        MailDomainCommand::Remove { domain, project, api } => {
            let id = resolve_project_id(project)?;
            let seg = domain_segment(&domain)?;
            let resp = client
                .delete(format!("{api}/projects/{id}/mail/domains/{seg}"))
                .send()
                .await?;
            if !resp.status().is_success() {
                api_json::<Value>(resp).await?;
            }
            println!("Removed mail domain '{seg}'. You can delete its DNS records now.");
        }
    }
    Ok(())
}

async fn run_key(cmd: MailKeyCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    match cmd {
        MailKeyCommand::Create { label, project, api } => {
            let id = resolve_project_id(project)?;
            let resp = client
                .post(format!("{api}/projects/{id}/mail/keys"))
                .json(&serde_json::json!({ "label": label }))
                .send()
                .await?;
            let k: Value = api_json(resp).await?;
            println!("Created mail key {}", k["key_id"].as_str().unwrap_or(""));
            println!("  Secret (shown once, store it now): {}", k["secret"].as_str().unwrap_or(""));
        }
        MailKeyCommand::List { project, api } => {
            let id = resolve_project_id(project)?;
            let resp = client.get(format!("{api}/projects/{id}/mail/keys")).send().await?;
            let keys: Vec<Value> = api_json(resp).await?;
            if keys.is_empty() {
                println!("No mail keys for project '{id}'.");
            }
            for k in &keys {
                println!("  {}  {}", k["key_id"].as_str().unwrap_or(""), k["label"].as_str().unwrap_or(""));
            }
        }
        MailKeyCommand::Revoke { key_id, project, api } => {
            let id = resolve_project_id(project)?;
            if key_id.is_empty() || !key_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                anyhow::bail!("'{key_id}' is not a mail key id");
            }
            let resp = client
                .delete(format!("{api}/projects/{id}/mail/keys/{key_id}"))
                .send()
                .await?;
            if !resp.status().is_success() {
                api_json::<Value>(resp).await?;
            }
            println!("Revoked mail key {key_id}.");
        }
    }
    Ok(())
}
