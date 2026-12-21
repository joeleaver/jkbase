//! `jkbase mail approval` (MB2): asking for and administering a project's mail approval, which
//! every kind of managed mail needs first (mail domains, inbound, outbound, later mailboxes).
//! Approve, revoke and queue are platform-operator commands: they need `--admin-token` (or
//! `$JKBASE_ADMIN_TOKEN`).

use clap::Subcommand;
use serde_json::Value;

use super::mail_outbound::{admin_post, project_segment};
use super::{api_json, auth_client, resolve_project_id};

#[derive(Subcommand)]
pub enum ApprovalCommand {
    /// Ask the platform to enable mail for this project. Say what you'd use it for (receiving,
    /// sending, to whom): an operator reads it.
    Request {
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Where this project's mail approval stands
    Status {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: list every request, approval and revocation
    Queue {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: approve a project for mail (or again, after a revoke)
    Approve {
        project: String,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: stop all of a project's mail. Nothing is deleted; approving again restores it.
    Revoke {
        project: String,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

fn print_status(v: &Value) {
    println!(
        "Mail for '{}': {}",
        v["project_id"].as_str().unwrap_or(""),
        v["state"].as_str().unwrap_or("")
    );
    if let Some(t) = v["tenant_id"].as_str() {
        println!("  Owner: {t}");
    }
    for (label, key) in [
        ("Requested", "requested_unix"),
        ("Approved", "approved_unix"),
        ("Revoked", "revoked_unix"),
    ] {
        if let Some(t) = v[key].as_u64() {
            println!("  {label}: {}", super::db::fmt_ms(t.saturating_mul(1000)));
        }
    }
    if let Some(n) = v["request_note"].as_str().filter(|n| !n.is_empty()) {
        println!("  Request: {n}");
    }
    if let Some(n) = v["admin_note"].as_str().filter(|n| !n.is_empty()) {
        println!("  Operator note: {n}");
    }
}

pub(super) async fn run_approval(cmd: ApprovalCommand) -> anyhow::Result<()> {
    match cmd {
        ApprovalCommand::Request { note, project, api } => {
            let id = resolve_project_id(project)?;
            let resp = auth_client()?
                .post(format!("{api}/projects/{id}/mail/approval"))
                .json(&serde_json::json!({ "note": note }))
                .send()
                .await?;
            let v: Value = api_json(resp).await?;
            print_status(&v);
            if v["state"] == "requested" {
                println!("An operator will review the request. No mail is set up until then.");
            }
        }
        ApprovalCommand::Status { project, api } => {
            let id = resolve_project_id(project)?;
            let resp = auth_client()?
                .get(format!("{api}/projects/{id}/mail/approval"))
                .send()
                .await?;
            print_status(&api_json(resp).await?);
        }
        ApprovalCommand::Queue { admin_token, api } => {
            let resp = auth_client()?
                .get(format!("{api}/mail/approvals"))
                .header("X-Admin-Token", &admin_token)
                .send()
                .await?;
            let rows: Vec<Value> = api_json(resp).await?;
            if rows.is_empty() {
                println!("No mail approval requests.");
            }
            for r in &rows {
                print_status(r);
            }
        }
        ApprovalCommand::Approve {
            project,
            note,
            admin_token,
            api,
        } => {
            let p = project_segment(&project)?;
            let v = admin_post(
                &api,
                &format!("/projects/{p}/mail/approval/approve"),
                &admin_token,
                serde_json::json!({ "note": note }),
            )
            .await?;
            print_status(&v);
        }
        ApprovalCommand::Revoke {
            project,
            note,
            admin_token,
            api,
        } => {
            let p = project_segment(&project)?;
            let v = admin_post(
                &api,
                &format!("/projects/{p}/mail/approval/revoke"),
                &admin_token,
                serde_json::json!({ "note": note }),
            )
            .await?;
            print_status(&v);
        }
    }
    Ok(())
}
