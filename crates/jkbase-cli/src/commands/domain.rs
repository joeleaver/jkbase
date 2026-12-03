//! `jkbase domain`: attach, verify, list and remove subdomains, custom domains and wildcards.

use anyhow::Context;
use clap::Subcommand;

use super::{api_json, auth_client, resolve_project_id};

#[derive(Subcommand)]
pub enum DomainCommand {
    /// Attach a subdomain (`docs`), custom domain (`docs.example.com`) or wildcard
    /// (`'*.play.example.com'` — quote it so the shell doesn't glob)
    Add {
        domain: String,
        /// Bind this domain to a specific site within the project
        #[arg(long)]
        site: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Verify ownership of a custom/wildcard domain (after adding its DNS records)
    Verify {
        domain: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// List attached domains and their status
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Remove an attached domain
    Rm {
        domain: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

/// The DNS records a wildcard needs: the ownership TXT on the base, the traffic record
/// for `*.<base>`, and (TLS servers) the `_acme-challenge` CNAME that lets the platform
/// answer DNS-01 for the wildcard cert — which must stay in place for renewals.
fn print_wildcard_records(host: &str, verification: &serde_json::Value, acme: &serde_json::Value) {
    println!("Create these DNS records, then run `jkbase domain verify '{host}'`:");
    println!(
        "  {}  TXT    {}",
        verification["record"].as_str().unwrap_or(""),
        verification["value"].as_str().unwrap_or("")
    );
    if !acme.is_null() {
        println!(
            "  {}  CNAME  {}   (keep it: renewals use it)",
            acme["record"].as_str().unwrap_or(""),
            acme["cname"].as_str().unwrap_or("")
        );
    }
    println!(
        "  {host}  A/AAAA the jkbase server's IP (or CNAME to your <project> host on the platform)"
    );
    println!(
        "A wildcard covers exactly one label (a.<base>, not a.b.<base>); exact domains win over it."
    );
}

pub(super) async fn run_domain(cmd: DomainCommand) -> anyhow::Result<()> {
    match cmd {
        DomainCommand::Add {
            domain,
            site,
            project,
            api,
        } => {
            let project_id = resolve_project_id(project)?;
            let client = auth_client()?;
            let resp = client
                .post(format!("{api}/projects/{project_id}/domains"))
                .json(&serde_json::json!({ "domain": domain, "site": site }))
                .send()
                .await
                .context("failed to connect to API")?;
            let body: serde_json::Value = api_json(resp).await?;
            let host = body["host"].as_str().unwrap_or(&domain);
            let status = body["status"].as_str().unwrap_or("");
            if let Some(note) = body["note"].as_str() {
                println!("Note: {note}");
            }
            if let Some(v) = body.get("verification").filter(|v| !v.is_null()) {
                println!("Domain '{host}' added (pending verification).");
                if body["kind"] == "wildcard" {
                    print_wildcard_records(host, v, &body["acme_challenge"]);
                } else {
                    println!("Add this DNS record, then run `jkbase domain verify {host}`:");
                    println!(
                        "  {}  TXT  {}",
                        v["record"].as_str().unwrap_or(""),
                        v["value"].as_str().unwrap_or("")
                    );
                }
            } else {
                println!("Domain '{host}' added ({status}).");
            }
            Ok(())
        }
        DomainCommand::Verify {
            domain,
            project,
            api,
        } => {
            let project_id = resolve_project_id(project)?;
            let client = auth_client()?;
            let resp = client
                .post(format!(
                    "{api}/projects/{project_id}/domains/{domain}/verify"
                ))
                .send()
                .await
                .context("failed to connect to API")?;
            let body: serde_json::Value = api_json(resp).await?;
            let host = body["host"].as_str().unwrap_or(&domain);
            if body["kind"] == "wildcard" && body["tls"] == "provisioning" {
                println!(
                    "Domain '{host}' verified; its HTTPS certificate is being issued \
                     (status stays pending until it is — check `jkbase domain list`)."
                );
            } else {
                println!(
                    "Domain '{host}' is now {}.",
                    body["status"].as_str().unwrap_or("active")
                );
            }
            Ok(())
        }
        DomainCommand::List { project, api } => {
            let project_id = resolve_project_id(project)?;
            let client = auth_client()?;
            let resp = client
                .get(format!("{api}/projects/{project_id}/domains"))
                .send()
                .await
                .context("failed to connect to API")?;
            let domains: Vec<serde_json::Value> = api_json(resp).await?;
            if domains.is_empty() {
                println!("No domains attached to project '{project_id}'");
                return Ok(());
            }
            for d in &domains {
                let site = d["site"]
                    .as_str()
                    .map(|s| format!(" -> site {s}"))
                    .unwrap_or_default();
                let tls = d["tls"]
                    .as_str()
                    .map(|t| format!(" (https {t})"))
                    .unwrap_or_default();
                println!(
                    "  {:<28} {:<8} {}{}{}",
                    d["host"].as_str().unwrap_or(""),
                    d["status"].as_str().unwrap_or(""),
                    d["kind"].as_str().unwrap_or(""),
                    site,
                    tls
                );
                if let Some(err) = d["tls_error"].as_str() {
                    println!("      {err}");
                }
            }
            Ok(())
        }
        DomainCommand::Rm {
            domain,
            project,
            api,
        } => {
            let project_id = resolve_project_id(project)?;
            let client = auth_client()?;
            let resp = client
                .delete(format!("{api}/projects/{project_id}/domains/{domain}"))
                .send()
                .await
                .context("failed to connect to API")?;
            if resp.status().is_success() {
                println!("Removed domain '{domain}' from '{project_id}'");
                Ok(())
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                anyhow::bail!(
                    "failed to remove domain: {}",
                    body["error"].as_str().unwrap_or("unknown error")
                );
            }
        }
    }
}
