//! `jkbase secret`: set, list and delete the project's secrets.

use anyhow::Context;
use clap::Subcommand;

use super::resolve_project_id;

#[derive(Subcommand)]
pub enum SecretCommand {
    /// Set a secret
    Set {
        /// KEY=value pair
        pair: String,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// List secrets
    List {
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Remove a secret
    Rm {
        /// Secret key to remove
        key: String,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

pub(super) async fn run_secret(cmd: SecretCommand) -> anyhow::Result<()> {
    match cmd {
        SecretCommand::Set { pair, project, api } => {
            let project_id = resolve_project_id(project)?;
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("expected KEY=value format"))?;

            let token = crate::credentials::load_token()?
                .ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
            let client = crate::credentials::authenticated_client(&token);

            let resp = client
                .post(format!("{api}/projects/{project_id}/secrets"))
                .json(&serde_json::json!({ "key": key, "value": value }))
                .send()
                .await
                .context("failed to connect to API")?;

            if resp.status().is_success() {
                println!("Secret '{key}' set for project '{project_id}'");
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let err = body["error"].as_str().unwrap_or("unknown error");
                anyhow::bail!("failed to set secret: {err}");
            }
            Ok(())
        }
        SecretCommand::List { project, api } => {
            let project_id = resolve_project_id(project)?;

            let token = crate::credentials::load_token()?
                .ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
            let client = crate::credentials::authenticated_client(&token);

            let resp = client
                .get(format!("{api}/projects/{project_id}/secrets"))
                .send()
                .await
                .context("failed to connect to API")?;

            if resp.status().is_success() {
                let secrets: Vec<serde_json::Value> = resp.json().await?;
                if secrets.is_empty() {
                    println!("No secrets set for project '{project_id}'");
                } else {
                    for secret in &secrets {
                        if let Some(key) = secret["key"].as_str() {
                            println!("  {key}");
                        }
                    }
                }
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let err = body["error"].as_str().unwrap_or("unknown error");
                anyhow::bail!("failed to list secrets: {err}");
            }
            Ok(())
        }
        SecretCommand::Rm { key, project, api } => {
            let project_id = resolve_project_id(project)?;

            let token = crate::credentials::load_token()?
                .ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
            let client = crate::credentials::authenticated_client(&token);

            let resp = client
                .delete(format!("{api}/projects/{project_id}/secrets/{key}"))
                .send()
                .await
                .context("failed to connect to API")?;

            if resp.status().is_success() {
                println!("Secret '{key}' removed from project '{project_id}'");
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let err = body["error"].as_str().unwrap_or("unknown error");
                anyhow::bail!("failed to remove secret: {err}");
            }
            Ok(())
        }
    }
}
