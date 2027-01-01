mod access_key;
mod account;
mod auth;
mod backup;
mod backup_disk;
mod backup_mail;
mod backup_status;
mod cdn;
mod db;
mod db_proxy;
mod db_restore;
mod deploy;
mod deployments;
mod domain;
mod earlier_vms;
mod l4;
mod logs;
mod mail;
mod mail_approval;
mod mail_outbound;
mod mailbox;
mod mailbox_access;
mod mailbox_disks;
mod mailbox_export;
mod mailbox_held;
mod mailbox_off;
mod mailbox_restored;
mod mailbox_server_name;
mod mailbox_upgrade;
mod project;
mod quota;
mod release_sig;
mod repo;
mod secret;
mod slow_tier;
mod token;
mod upgrade;
mod usage;

use access_key::run_access_key;
use anyhow::Context;
use auth::run_auth;
use clap::Subcommand;
use db::{DbCommand, run_db};
use deployments::{run_deployments, run_restart, run_rollback};
use domain::run_domain;
use l4::run_l4;
use logs::run_logs;
use mail::run_mail;
use secret::run_secret;
use usage::run_usage;

pub use access_key::AccessKeyCommand;
pub use auth::AuthCommand;
pub use backup_disk::BackupCommand;
pub use domain::DomainCommand;
pub use l4::L4Command;
pub use mail::MailCommand;
pub use secret::SecretCommand;

#[derive(Subcommand)]
pub enum Command {
    /// Deploy the current project
    Deploy(deploy::DeployArgs),
    /// Manage projects
    #[command(subcommand)]
    Project(project::ProjectCommand),
    /// Roll back to a previous deployment
    Rollback {
        /// Specific version to roll back to (defaults to the previous version)
        #[arg(long)]
        version: Option<u64>,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Restart the running server, re-injecting current secrets/env WITHOUT a
    /// rebuild (the lightweight way to apply a `jkbase secret set` — a full
    /// `deploy` rebuilds from source)
    Restart {
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
        /// Output as JSON (implies non-interactive: skips the confirmation prompt)
        #[arg(long)]
        json: bool,
    },
    /// List deployment history
    Deployments {
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Show month-to-date metered usage (CPU, bandwidth, storage, build-minutes)
    Usage {
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Show the project's backups off the server: the last good copies, whether they have every
    /// file as it is now, what waits to be sent and why, and how much of the account's limit is
    /// used
    #[command(args_conflicts_with_subcommands = true, disable_help_subcommand = true)]
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,
        /// List the files not sent yet instead, a page at a time
        #[arg(long)]
        files: bool,
        /// With --files: go on after the page that ended with this value
        #[arg(long, requires = "files")]
        after: Option<String>,
        /// With --files: how many to list (at most 500)
        #[arg(long, requires = "files", default_value_t = jkbase_common::backup::WAITING_PAGE_DEFAULT)]
        limit: usize,
        /// Print the server's JSON
        #[arg(long)]
        json: bool,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Platform operators: how all backups off the server stand: the keeper's last report, what
    /// has no good copy, what is stored, and what holds up deleting
    BackupStatus {
        /// Print the server's JSON
        #[arg(long)]
        json: bool,
        /// Platform admin token
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Platform operators: the VMs that an earlier release started and that are still to be replaced;
    /// replace one now, or put a project's off
    EarlierVms(earlier_vms::EarlierVmsArgs),
    /// Show the slow storage tier: what is stored (and not yet moved), the budget, reads
    /// against the cap, and this month's estimated cost
    SlowTier {
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Show the project's files on the CDN: this month's use of the budget, and warnings
    Cdn(cdn::CdnArgs),
    /// Show or set per-project resource quotas. Set values are capped at the platform
    /// default, or at the project's current cap where an operator granted more; build
    /// memory and the slow storage tier are operator-only.
    Quota {
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Set the storage cap, in GiB (capped at the platform default or current grant)
        #[arg(long)]
        set_storage_gib: Option<f64>,
        /// Set the monthly bandwidth cap, in GiB (capped at the platform default or
        /// current grant). Counts all the project's VMs; over it, all of them sleep
        #[arg(long)]
        set_bandwidth_gib: Option<f64>,
        /// Set the monthly server-side build cap, in build-minutes (capped at the platform
        /// default of 1000, or at the current cap where an operator granted more, unless a
        /// valid --admin-token raises it).
        #[arg(long)]
        set_build_minutes: Option<f64>,
        /// Set this project's build-VM RAM, in MiB (platform operator only: needs
        /// --admin-token). `0` returns it to the server's default build-VM size.
        #[arg(long)]
        set_build_mem_mib: Option<u32>,
        /// Set this project's build-VM timeout, in seconds (1800..=3600; platform operator
        /// only). `0` returns it to the server's default. The network window stays fixed.
        #[arg(long)]
        set_build_timeout: Option<u32>,
        /// Set this project's build-VM vCPUs (1..=16; platform operator only). `0` returns
        /// it to the server's default.
        #[arg(long)]
        set_build_vcpus: Option<u32>,
        /// Set the daily outbound-mail ceiling, in recipients (capped at the platform default
        /// or current grant). Warm-up starts new senders below it and doubles weekly.
        #[arg(long)]
        set_mail_per_day: Option<u64>,
        /// Set how much outbound mail may wait in the spool at once, in MiB (capped likewise)
        #[arg(long)]
        set_mail_spool_mib: Option<u64>,
        /// Set the daily inbound-mail ceiling, in recipients (capped likewise). Past it the MX
        /// answers 452 and senders retry the next day.
        #[arg(long)]
        set_mail_received_per_day: Option<u64>,
        /// Set how much this project may keep in the slow storage tier, in GiB (platform
        /// operator only). `0` turns the slow tier off for the project (the default).
        #[arg(long)]
        set_slow_storage_gib: Option<f64>,
        /// Set how much this project may read from the slow tier per month, in GiB of bytes
        /// fetched from the provider (platform operator only).
        #[arg(long)]
        set_slow_read_gib_per_month: Option<f64>,
        /// Set this project's requests a second at the public files address (1..=50000, default
        /// 500, and ten times as many at once; platform operator only). `0` returns the default.
        #[arg(long)]
        set_files_requests_per_sec: Option<u32>,
        /// Set this project's downloads at once at the public files address (1..=8192, default
        /// 1024; platform operator only). `0` returns the default.
        #[arg(long)]
        set_files_downloads: Option<u32>,
        /// Platform-operator admin token. With a valid token the server allows
        /// raising limits above the platform defaults (operator-only; ignored by a
        /// server started without --admin-token). Falls back to $JKBASE_ADMIN_TOKEN.
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Show the account you are signed in to, and how many projects it has and may have
    Account(account::AccountArgs),
    /// Initialize the platform and create the first admin account
    Init {
        /// Your email address
        email: String,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Authenticate with the platform
    Login {
        /// API token (if not provided, reads from stdin)
        #[arg(long)]
        token: Option<String>,
    },
    /// Replace the API token you are signed in with, or make one more
    Token {
        #[command(subcommand)]
        command: token::TokenCommand,
    },
    /// View logs
    Logs {
        /// Follow log output
        #[arg(long, short)]
        follow: bool,
        /// Filter by service (container) name
        #[arg(long)]
        service: Option<String>,
        /// Number of recent lines to show
        #[arg(long, short = 'n', default_value = "200")]
        limit: usize,
        /// Output raw JSON lines
        #[arg(long)]
        json: bool,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Manage secrets
    #[command(subcommand)]
    Secret(SecretCommand),
    /// Manage S3 object-store access keys
    #[command(subcommand)]
    AccessKey(AccessKeyCommand),
    /// Manage custom domains
    #[command(subcommand)]
    Domain(DomainCommand),
    /// Managed mail: sending domains (DKIM) and mail keys
    #[command(subcommand)]
    Mail(MailCommand),
    /// Connect a repo for push-to-deploy (git push / GitHub Actions)
    #[command(subcommand)]
    Repo(repo::RepoCommand),
    /// Manage the project's managed database (RhypeDB)
    #[command(subcommand)]
    Db(DbCommand),
    /// Manage jkbase-Auth (per-project EdDSA-JWT issuer): issuer keys, key rotation, JWKS
    #[command(subcommand)]
    Auth(AuthCommand),
    /// Manage raw L4 (UDP/TCP) ingress ports (scale-to-zero) — e.g. a TeamSpeak server
    #[command(subcommand)]
    L4(L4Command),
    /// Upgrade this CLI to the latest release (or `--version X`)
    Upgrade(upgrade::UpgradeArgs),
}

fn resolve_project_id(project: Option<String>) -> anyhow::Result<String> {
    if let Some(name) = project {
        return Ok(slug(&name));
    }
    let (config, _) = jkbase_common::config::ProjectConfig::find_and_load()?;
    let name = config
        .project
        .and_then(|p| p.name)
        .ok_or_else(|| anyhow::anyhow!("no project specified"))?;
    Ok(slug(&name))
}

fn slug(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

pub async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Deploy(args) => deploy::run(args).await,
        Command::Project(cmd) => project::run(cmd).await,
        Command::Rollback {
            version,
            force,
            project,
            api,
        } => run_rollback(version, force, project, api).await,
        Command::Restart {
            force,
            project,
            api,
            json,
        } => run_restart(force, project, api, json).await,
        Command::Deployments { project, api } => run_deployments(project, api).await,
        Command::Usage { project, api } => run_usage(project, api).await,
        Command::Backup {
            command: Some(command),
            ..
        } => backup_disk::run(command).await,
        Command::Backup {
            command: None,
            files,
            after,
            limit,
            json,
            project,
            api,
        } => {
            let list = files.then_some(backup::ListFiles { after, limit });
            backup::run_backup(project, list, json, api).await
        }
        Command::BackupStatus {
            json,
            admin_token,
            api,
        } => backup_status::run_backup_status(json, admin_token, api).await,
        Command::EarlierVms(args) => earlier_vms::run_earlier_vms(args).await,
        Command::Cdn(args) => cdn::run_cdn(args).await,
        Command::SlowTier { project, api } => slow_tier::run_slow_tier(project, api).await,
        Command::Quota {
            project,
            set_storage_gib,
            set_bandwidth_gib,
            set_build_minutes,
            set_build_mem_mib,
            set_build_timeout,
            set_build_vcpus,
            set_mail_per_day,
            set_mail_spool_mib,
            set_mail_received_per_day,
            set_slow_storage_gib,
            set_slow_read_gib_per_month,
            set_files_requests_per_sec,
            set_files_downloads,
            admin_token,
            api,
        } => {
            let set = quota::QuotaSet {
                storage_gib: set_storage_gib,
                bandwidth_gib: set_bandwidth_gib,
                build_minutes: set_build_minutes,
                build_mem_mib: set_build_mem_mib,
                build_timeout_secs: set_build_timeout,
                build_vcpus: set_build_vcpus,
                mail_per_day: set_mail_per_day,
                mail_spool_mib: set_mail_spool_mib,
                mail_received_per_day: set_mail_received_per_day,
                slow_storage_gib: set_slow_storage_gib,
                slow_read_gib_per_month: set_slow_read_gib_per_month,
                files_requests_per_sec: set_files_requests_per_sec,
                files_downloads: set_files_downloads,
            };
            quota::run_quota(project, set, admin_token, api).await
        }
        Command::Account(args) => account::run(args).await,
        Command::Init { email, api } => {
            let client = reqwest::Client::new();
            let resp = client
                .post(format!("{api}/init"))
                .json(&serde_json::json!({ "email": email }))
                .send()
                .await
                .context("failed to connect to platform API")?;

            if resp.status().is_success() {
                let body: serde_json::Value = resp.json().await?;
                let token = body["token"].as_str().unwrap_or("");
                let tenant_id = body["tenant_id"].as_str().unwrap_or("");

                crate::credentials::save_token(token)?;
                println!("Platform initialized!");
                println!("  Tenant ID: {tenant_id}");
                println!("  Token saved to ~/.jkbase/credentials");
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let err = body["error"].as_str().unwrap_or("unknown error");
                anyhow::bail!("init failed: {err}");
            }
            Ok(())
        }
        Command::Login { token } => {
            let token = match token {
                Some(t) => t,
                None => {
                    println!("Enter your API token:");
                    let mut input = String::new();
                    std::io::stdin().read_line(&mut input)?;
                    input.trim().to_string()
                }
            };

            if token.is_empty() {
                anyhow::bail!("no token provided");
            }

            crate::credentials::save_token(&token)?;
            println!("Token saved to ~/.jkbase/credentials");
            Ok(())
        }
        Command::Token { command } => token::run(command).await,
        Command::Logs {
            follow,
            service,
            limit,
            json,
            project,
            api,
        } => run_logs(follow, service, limit, json, project, api).await,
        Command::Secret(cmd) => run_secret(cmd).await,
        Command::AccessKey(cmd) => run_access_key(cmd).await,
        Command::Domain(cmd) => run_domain(cmd).await,
        Command::Repo(cmd) => repo::run(cmd).await,
        Command::Db(cmd) => run_db(cmd).await,
        Command::Auth(cmd) => run_auth(cmd).await,
        Command::Mail(cmd) => run_mail(cmd).await,
        Command::L4(cmd) => run_l4(cmd).await,
        Command::Upgrade(args) => upgrade::run(args).await,
    }
}

fn auth_client() -> anyhow::Result<reqwest::Client> {
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    Ok(crate::credentials::authenticated_client(&token))
}

/// Parse a JSON response, turning a non-2xx into an error carrying the API's message.
async fn api_json<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> anyhow::Result<T> {
    if resp.status().is_success() {
        Ok(resp.json().await.context("invalid API response")?)
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!("{}", body["error"].as_str().unwrap_or("request failed"));
    }
}
