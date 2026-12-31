//! `jkbase mail outbound|suppression|log` (M2): asking for and administering outbound approval
//! (D11), the suppression list, and the delivery log. Approve, pause and `suppression lift` are
//! platform-operator commands: they need `--admin-token` (or `$JKBASE_ADMIN_TOKEN`).

use clap::Subcommand;
use serde_json::Value;

use super::mailbox::AsOperator;
use super::{api_json, auth_client, resolve_project_id};

#[derive(Subcommand)]
pub enum OutboundCommand {
    /// Ask the platform to approve sending from this project. Say what you send, to whom, and
    /// how recipients opted in: an operator reads it.
    Request {
        #[arg(long, default_value = "")]
        note: String,
        #[command(flatten)]
        operator: AsOperator,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Approval, pauses, today's cap and the reputation window
    Status {
        #[command(flatten)]
        operator: AsOperator,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: list every request and approval
    Queue {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: approve a project's request
    Approve {
        project: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: pause a project's sending (one stream with --stream)
    Pause {
        project: String,
        #[arg(long)]
        stream: Option<String>,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: lift a pause (lifting a reputation-gate pause restarts warm-up)
    Unpause {
        project: String,
        #[arg(long)]
        stream: Option<String>,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: the platform-wide switch (`on` stops all outbound mail)
    GlobalPause {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

#[derive(Subcommand)]
pub enum SuppressionCommand {
    /// Addresses this project won't send to (hard bounces, complaints)
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Make an address that bounced mailable again. Another hard bounce or complaint suppresses it
    /// again. An address that complained stays suppressed unless a platform operator lifts it.
    #[command(alias = "rm")]
    Remove {
        address: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Operator: lift any suppression, complaints included
    Lift {
        project: String,
        address: String,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

fn stream_arg(stream: Option<String>) -> anyhow::Result<Value> {
    match stream.as_deref() {
        None => Ok(Value::Null),
        Some(s @ ("transactional" | "marketing" | "personal")) => Ok(s.into()),
        Some(s) => anyhow::bail!("unknown stream '{s}' (transactional, marketing or personal)"),
    }
}

/// A project slug as a path segment (operator commands take it verbatim).
pub(super) fn project_segment(p: &str) -> anyhow::Result<&str> {
    if p.is_empty()
        || !p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        anyhow::bail!("'{p}' is not a project id");
    }
    Ok(p)
}

fn print_status(v: &Value) {
    println!(
        "Outbound for '{}': {}",
        v["project_id"].as_str().unwrap_or(""),
        v["state"].as_str().unwrap_or("")
    );
    if v["mail_approved"] == false {
        println!(
            "  MAIL IS NOT APPROVED for this project: nothing sends until an operator approves it."
        );
    }
    if v["platform_paused"].as_bool().unwrap_or(false) {
        println!("  ALL OUTBOUND MAIL IS PAUSED by the platform operator.");
    }
    if let Some(p) = v["paused"].as_object() {
        println!(
            "  Paused: {} {}",
            p["cause"].as_str().unwrap_or(""),
            p["note"].as_str().unwrap_or("")
        );
    }
    for s in v["streams"].as_array().into_iter().flatten() {
        let n = |k: &str| s[k].as_u64().unwrap_or(0);
        println!("  {}:", s["stream"].as_str().unwrap_or(""));
        if let Some(p) = s["paused"].as_object() {
            println!(
                "    PAUSED ({}): {}",
                p["cause"].as_str().unwrap_or(""),
                p["note"].as_str().unwrap_or("")
            );
        }
        println!(
            "    Today:  {} of {} recipients",
            n("reserved_today"),
            n("daily_cap")
        );
        println!(
            "    Last {} days: {} sent, {} hard bounces, {} complaints (judged from {} sent)",
            n("window_days"),
            n("window_sent"),
            n("window_hard_bounces"),
            n("window_complaints"),
            n("gate_min_sent")
        );
    }
}

pub(super) async fn admin_post(
    api: &str,
    path: &str,
    token: &str,
    body: Value,
) -> anyhow::Result<Value> {
    let resp = auth_client()?
        .post(format!("{api}{path}"))
        .header("X-Admin-Token", token)
        .json(&body)
        .send()
        .await?;
    api_json(resp).await
}

pub(super) async fn run_outbound(cmd: OutboundCommand) -> anyhow::Result<()> {
    match cmd {
        OutboundCommand::Request { note, operator, project, api } => {
            let id = resolve_project_id(project)?;
            let resp = operator
                .on(auth_client()?.post(format!("{api}/projects/{id}/mail/outbound")))
                .json(&serde_json::json!({ "note": note }))
                .send()
                .await?;
            let v: Value = api_json(resp).await?;
            print_status(&v);
            if v["state"] == "requested" {
                println!(
                    "An operator will review the request. Nothing is published or sent until then."
                );
            }
        }
        OutboundCommand::Status { operator, project, api } => {
            let id = resolve_project_id(project)?;
            let resp = operator
                .on(auth_client()?.get(format!("{api}/projects/{id}/mail/outbound")))
                .send()
                .await?;
            print_status(&api_json(resp).await?);
        }
        OutboundCommand::Queue { admin_token, api } => {
            let resp = auth_client()?
                .get(format!("{api}/mail/outbound"))
                .header("X-Admin-Token", &admin_token)
                .send()
                .await?;
            let rows: Vec<Value> = api_json(resp).await?;
            if rows.is_empty() {
                println!("No outbound requests.");
            }
            for r in &rows {
                print_status(r);
                if let Some(n) = r["request_note"].as_str().filter(|n| !n.is_empty()) {
                    println!("  Note: {n}");
                }
            }
        }
        OutboundCommand::Approve {
            project,
            admin_token,
            api,
        } => {
            let p = project_segment(&project)?;
            let v = admin_post(
                &api,
                &format!("/projects/{p}/mail/outbound/approve"),
                &admin_token,
                Value::Null,
            )
            .await?;
            print_status(&v);
        }
        OutboundCommand::Pause {
            project,
            stream,
            note,
            admin_token,
            api,
        } => {
            let p = project_segment(&project)?;
            let body = serde_json::json!({ "stream": stream_arg(stream)?, "note": note });
            let v = admin_post(
                &api,
                &format!("/projects/{p}/mail/outbound/pause"),
                &admin_token,
                body,
            )
            .await?;
            print_status(&v);
        }
        OutboundCommand::Unpause {
            project,
            stream,
            admin_token,
            api,
        } => {
            let p = project_segment(&project)?;
            let body = serde_json::json!({ "stream": stream_arg(stream)? });
            let v = admin_post(
                &api,
                &format!("/projects/{p}/mail/outbound/unpause"),
                &admin_token,
                body,
            )
            .await?;
            print_status(&v);
        }
        OutboundCommand::GlobalPause {
            state,
            note,
            admin_token,
            api,
        } => {
            let body = serde_json::json!({ "paused": state == "on", "note": note });
            admin_post(&api, "/mail/pause", &admin_token, body).await?;
            println!("Platform outbound mail pause: {state}.");
        }
    }
    Ok(())
}

/// `{api}/projects/{project}/mail/suppressions/{address}`, the address escaped as one segment.
fn suppression_url(api: &str, project: &str, address: &str) -> anyhow::Result<reqwest::Url> {
    let addr = address.trim();
    if addr.is_empty() || addr.chars().any(char::is_control) {
        anyhow::bail!("'{address}' is not an address");
    }
    let mut url = reqwest::Url::parse(&format!("{api}/projects/{project}/mail/suppressions/"))?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("bad --api URL"))?
        .pop_if_empty()
        .push(addr);
    Ok(url)
}

pub(super) async fn run_suppression(cmd: SuppressionCommand) -> anyhow::Result<()> {
    match cmd {
        SuppressionCommand::List { project, api } => {
            let id = resolve_project_id(project)?;
            let resp = auth_client()?
                .get(format!("{api}/projects/{id}/mail/suppressions"))
                .send()
                .await?;
            let rows: Vec<Value> = api_json(resp).await?;
            if rows.is_empty() {
                println!("No suppressed addresses.");
            }
            for r in &rows {
                println!(
                    "  {}  {}",
                    r["address"].as_str().unwrap_or(""),
                    r["reason"].as_str().unwrap_or("")
                );
            }
        }
        SuppressionCommand::Remove {
            address,
            project,
            api,
        } => {
            let id = resolve_project_id(project)?;
            let url = suppression_url(&api, &id, &address)?;
            let resp = auth_client()?.delete(url).send().await?;
            if !resp.status().is_success() {
                api_json::<Value>(resp).await?;
            }
            println!("{} can be mailed again.", address.trim());
        }
        SuppressionCommand::Lift {
            project,
            address,
            admin_token,
            api,
        } => {
            let mut url = suppression_url(&api, project_segment(&project)?, &address)?;
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("bad --api URL"))?
                .push("lift");
            let resp = auth_client()?
                .post(url)
                .header("X-Admin-Token", &admin_token)
                .send()
                .await?;
            let s: Value = api_json(resp).await?;
            println!(
                "{} can be mailed again by '{project}' (was suppressed: {}).",
                s["address"].as_str().unwrap_or(address.trim()),
                s["reason"].as_str().unwrap_or("unknown")
            );
        }
    }
    Ok(())
}

/// Why a send failed, or why it hasn't gone yet.
fn log_detail(r: &Value) -> String {
    match (r["reason"].as_str(), r["waiting"]["reason"].as_str()) {
        (Some(failed), _) => failed.into(),
        (None, Some(why)) => format!("waiting: {why}"),
        (None, None) => String::new(),
    }
}

pub(super) async fn run_log(
    project: Option<String>,
    failed: bool,
    limit: usize,
    api: String,
) -> anyhow::Result<()> {
    let id = resolve_project_id(project)?;
    let resp = auth_client()?
        .get(format!("{api}/projects/{id}/mail/log"))
        .query(&[("limit", limit.to_string()), ("failed", failed.to_string())])
        .send()
        .await?;
    let rows: Vec<Value> = api_json(resp).await?;
    if rows.is_empty() {
        println!("No sends.");
    }
    for r in &rows {
        let to = r["recipients"].as_array().map(|a| a.len()).unwrap_or(0);
        let detail = log_detail(r);
        let sent = r["sent"].as_object().map_or(0, |m| m.len());
        println!(
            "  {}  {}  {:<9}  from {}  sent {sent}/{to}  {detail}",
            r["created_unix"].as_u64().unwrap_or(0),
            r["send_id"].as_str().unwrap_or(""),
            r["state"].as_str().unwrap_or(""),
            r["from"].as_str().unwrap_or(""),
        );
        let strings = |field: &str| -> Vec<&str> {
            let list = r[field].as_array().into_iter().flatten();
            list.filter_map(Value::as_str).collect()
        };
        let outcomes = strings("outcomes");
        if !outcomes.is_empty() {
            println!("      {}", outcomes.join(", "));
        }
        let suppressed = strings("suppressed");
        if !suppressed.is_empty() {
            println!("      not sent (suppressed): {}", suppressed.join(", "));
        }
        for (to, why) in r["unsent"].as_object().into_iter().flatten() {
            println!("      not sent: {to} ({})", why.as_str().unwrap_or(""));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{log_detail, stream_arg, suppression_url};

    #[test]
    fn every_stream_can_be_named() {
        for s in ["transactional", "marketing", "personal"] {
            assert_eq!(stream_arg(Some(s.into())).unwrap(), s);
        }
        assert!(stream_arg(None).unwrap().is_null());
        assert!(stream_arg(Some("bulk".into())).is_err());
    }

    #[test]
    fn the_log_says_why_a_message_waits() {
        let row = |j| log_detail(&j);
        let held = serde_json::json!({"state": "authorized",
            "waiting": {"reason": "sending is paused", "since_unix": 1}});
        assert_eq!(row(held), "waiting: sending is paused");
        let failed = serde_json::json!({"state": "failed", "reason": "MessageRejected"});
        assert_eq!(row(failed), "MessageRejected");
        assert_eq!(row(serde_json::json!({"state": "authorized"})), "");
    }

    /// `/`, `?` and `#` are legal in a local part: they stay inside the address's one segment.
    #[test]
    fn a_suppression_url_keeps_the_address_in_one_segment() {
        let url = |a| suppression_url("https://api.x", "shop", a).map(String::from);
        assert_eq!(
            url(" a/b?c#d@x.example ").unwrap(),
            "https://api.x/projects/shop/mail/suppressions/a%2Fb%3Fc%23d@x.example"
        );
        assert!(url("  ").is_err());
        assert!(url("a\nb@x.example").is_err());
    }
}
