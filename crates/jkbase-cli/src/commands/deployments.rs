//! `jkbase deployments`, `rollback` and `restart`: the project's deployment history and
//! the operations that act on its live version.

use anyhow::Context;

use super::resolve_project_id;

#[derive(serde::Deserialize)]
struct Deployment {
    version: u64,
    created_at: u64,
    active: bool,
}

async fn fetch_deployments(
    client: &reqwest::Client,
    api: &str,
    project_id: &str,
) -> anyhow::Result<Vec<Deployment>> {
    let resp = client
        .get(format!("{api}/projects/{project_id}/deployments"))
        .send()
        .await
        .context("failed to connect to API")?;
    if !resp.status().is_success() {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let err = body["error"].as_str().unwrap_or("unknown error");
        anyhow::bail!("failed to list deployments: {err}");
    }
    resp.json().await.context("invalid deployments response")
}

pub(super) async fn run_deployments(project: Option<String>, api: String) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);

    let deployments = fetch_deployments(&client, &api, &project_id).await?;
    if deployments.is_empty() {
        println!("No deployments for project '{project_id}'");
        return Ok(());
    }
    for d in &deployments {
        println!(
            "  v{:<5} {:<14} {}",
            d.version,
            human_age(d.created_at),
            if d.active { "(active)" } else { "" }
        );
    }
    Ok(())
}

pub(super) async fn run_rollback(
    version: Option<u64>,
    force: bool,
    project: Option<String>,
    api: String,
) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);

    // Resolve the target version: explicit, or the one just before the active deploy.
    let target = match version {
        Some(v) => v,
        None => {
            let deployments = fetch_deployments(&client, &api, &project_id).await?;
            let active_idx = deployments.iter().position(|d| d.active);
            match active_idx {
                Some(i) => {
                    deployments
                        .get(i + 1)
                        .ok_or_else(|| anyhow::anyhow!("no previous deployment to roll back to"))?
                        .version
                }
                None => {
                    deployments
                        .first()
                        .ok_or_else(|| anyhow::anyhow!("no deployments to roll back to"))?
                        .version
                }
            }
        }
    };

    if !force {
        print!("Roll back '{project_id}' to v{target}? [y/N] ");
        use std::io::Write;
        std::io::stdout().flush().ok();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    }

    println!("Rolling back '{project_id}' to v{target}...");
    let resp = client
        .post(format!("{api}/projects/{project_id}/rollback"))
        .json(&serde_json::json!({ "version": target }))
        .send()
        .await
        .context("failed to connect to API")?;

    if resp.status().is_success() {
        println!("Rolled back '{project_id}' to v{target}");
        Ok(())
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let err = body["error"].as_str().unwrap_or("unknown error");
        anyhow::bail!("rollback failed: {err}");
    }
}

pub(super) async fn run_restart(
    force: bool,
    project: Option<String>,
    api: String,
    json: bool,
) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);

    // A restart briefly interrupts the running server, so confirm unless forced
    // (mirrors `rollback`). `--json` implies non-interactive: never block on a prompt.
    if !force && !json {
        print!(
            "Restart '{project_id}'? This re-injects current secrets and briefly \
             interrupts the running server. [y/N] "
        );
        use std::io::Write;
        std::io::stdout().flush().ok();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    }

    if !json {
        println!("Restarting '{project_id}'...");
    }
    let resp = client
        .post(format!("{api}/projects/{project_id}/restart"))
        .send()
        .await
        .context("failed to connect to API")?;

    if resp.status().is_success() {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let version = body["version"].as_u64().unwrap_or(0);
        if json {
            println!(
                "{}",
                serde_json::json!({ "project_id": project_id, "version": version })
            );
        } else {
            println!("Restarted '{project_id}' (v{version})");
        }
        Ok(())
    } else {
        // Capture the status BEFORE consuming the body so a non-JSON error (e.g. a bare 502
        // from an upstream) still surfaces something actionable rather than "unknown error".
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let err = body["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        // Keep stdout machine-readable on failure too (mirrors the success branch); the
        // non-zero exit still comes from the `bail!`, so scripters can detect it either way.
        if json {
            println!("{}", serde_json::json!({ "error": err }));
        }
        anyhow::bail!("restart failed: {err}");
    }
}

/// Render a unix-seconds timestamp as a coarse relative age, dependency-free.
fn human_age(ts: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if ts == 0 || ts > now {
        return "just now".to_string();
    }
    let secs = now - ts;
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}
