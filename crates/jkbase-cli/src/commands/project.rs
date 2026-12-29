use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// Create a new project
    Create {
        /// Project name
        name: String,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// List all projects
    List {
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Delete a project
    Delete {
        /// Project name
        name: String,
        /// Skip confirmation prompt (not the one about mailboxes: see --delete-mailboxes)
        #[arg(long)]
        force: bool,
        /// Delete the project's mailboxes and ALL their mail with it, for good, without asking. A
        /// project that has mailboxes isn't deleted without this or its name typed when asked
        #[arg(long)]
        delete_mailboxes: bool,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Show project info
    Info {
        /// Project name (inferred from jkbase.toml if not specified)
        name: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

#[derive(Serialize)]
struct CreateRequest {
    name: String,
}

#[derive(Deserialize)]
struct ProjectResponse {
    id: String,
    name: String,
    current_version: Option<u64>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
}

pub async fn run(command: ProjectCommand) -> Result<()> {
    let token = crate::credentials::load_token()?.ok_or_else(|| {
        anyhow::anyhow!("not authenticated — run `jkbase init` or `jkbase login` first")
    })?;
    let client = crate::credentials::authenticated_client(&token);

    match command {
        ProjectCommand::Create { name, api } => {
            let resp = client
                .post(format!("{api}/projects"))
                .json(&CreateRequest { name: name.clone() })
                .send()
                .await
                .context("failed to connect to platform API")?;

            if resp.status().is_success() {
                let project: ProjectResponse = resp.json().await?;
                println!("Created project '{}' (id: {})", project.name, project.id);
            } else {
                let err: ErrorResponse = resp.json().await?;
                anyhow::bail!("failed to create project: {}", err.error);
            }
        }
        ProjectCommand::List { api } => {
            let resp = client
                .get(format!("{api}/projects"))
                .send()
                .await
                .context("failed to connect to platform API")?;

            let projects: Vec<ProjectResponse> = resp.json().await?;
            if projects.is_empty() {
                println!("No projects");
            } else {
                for p in &projects {
                    let version = p
                        .current_version
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "not deployed".to_string());
                    println!("  {} ({}) — {}", p.name, p.id, version);
                }
            }
            if let Some(line) = super::account::projects_line(&client, &api).await {
                println!("{line}");
            }
        }
        ProjectCommand::Delete {
            name,
            force: _,
            delete_mailboxes,
            api,
        } => {
            let id = slug(&name);
            let input = &mut std::io::stdin().lock();
            let deleted =
                super::mailbox_off::delete_project(&client, &api, &id, delete_mailboxes, input);
            match deleted.await? {
                Some(note) => println!("Deleted: {note}"),
                None => println!("Deleted project '{name}'"),
            }
        }
        ProjectCommand::Info { name, api } => {
            let id = name.unwrap_or_else(|| "unknown".to_string());
            let id = slug(&id);
            let resp = client
                .get(format!("{api}/projects/{id}"))
                .send()
                .await
                .context("failed to connect to platform API")?;

            if resp.status().is_success() {
                let project: ProjectResponse = resp.json().await?;
                println!("Name:    {}", project.name);
                println!("ID:      {}", project.id);
                println!(
                    "Version: {}",
                    project
                        .current_version
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "not deployed".to_string())
                );
            } else {
                let err: ErrorResponse = resp.json().await?;
                anyhow::bail!("{}", err.error);
            }
        }
    }
    Ok(())
}

fn slug(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}
