//! `jkbase account`: who you are signed in as and how many projects the account has, against how
//! many it may have. With an operator's `--admin-token`, any account's, and its limit can be set.

use super::api_json;
use anyhow::Context;
use clap::Args;
use serde_json::Value;

#[derive(Args)]
pub struct AccountArgs {
    /// Another account's id, as its owner's `jkbase account` shows it (platform operator only)
    #[arg(long, requires = "admin_token")]
    id: Option<String>,
    /// Set how many projects the account may have (platform operator only: needs --admin-token).
    /// Below what it has now, it keeps them all but can't create another
    #[arg(long, requires = "admin_token")]
    set_max_projects: Option<u32>,
    /// Platform-operator admin token. Falls back to $JKBASE_ADMIN_TOKEN.
    #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
    /// Platform API URL
    #[arg(long, default_value = "https://api.jkbase.app")]
    api: String,
}

/// `3 of 20`, and how many of them are still being deleted.
fn projects_text(count: u64, deleting: u64, max: u64) -> String {
    let deleting = match deleting {
        0 => String::new(),
        n => format!(" ({n} still being deleted)"),
    };
    let full = match count >= max {
        true => "; no more can be created",
        false => "",
    };
    format!("{count} of {max}{deleting}{full}")
}

/// The projects of `/me`'s answer; `None` from a server that doesn't say.
fn own_projects(me: &Value) -> Option<String> {
    let p = &me["projects"];
    Some(projects_text(
        p["count"].as_u64()?,
        p["deleting"].as_u64().unwrap_or(0),
        p["max"].as_u64()?,
    ))
}

/// The line with the account's projects, for commands that show it beside their own answer: absent
/// if it can't be had, which is no reason for them to fail.
pub(super) async fn projects_line(client: &reqwest::Client, api: &str) -> Option<String> {
    let resp = client.get(format!("{api}/me")).send().await.ok()?;
    let me = api_json::<Value>(resp).await.ok()?;
    own_projects(&me).map(|p| format!("Projects in your account: {p}"))
}

pub(super) async fn run(args: AccountArgs) -> anyhow::Result<()> {
    let client = super::auth_client()?;
    let api = &args.api;
    let get_me = async || {
        let resp = client.get(format!("{api}/me")).send().await;
        api_json::<Value>(resp.context("failed to connect to platform API")?).await
    };
    if args.id.is_none() && args.set_max_projects.is_none() {
        let me = get_me().await?;
        println!("Account:  {}", me["email"].as_str().unwrap_or("?"));
        println!("Id:       {}", me["id"].as_str().unwrap_or("?"));
        let projects = own_projects(&me);
        println!(
            "Projects: {}",
            projects.as_deref().unwrap_or("not told by this server")
        );
        return Ok(());
    }

    // Both flags need the token (clap).
    let admin = args.admin_token.unwrap_or_default();
    let id = match args.id {
        Some(id) => id,
        None => {
            let me = get_me().await?;
            me["id"]
                .as_str()
                .context("the server didn't say who you are")?
                .to_string()
        }
    };
    let url = format!("{api}/tenants/{id}/quota");
    let req = match args.set_max_projects {
        Some(max) => client
            .post(&url)
            .json(&serde_json::json!({ "projects_max": max })),
        None => client.get(&url),
    };
    let resp = req.header("X-Admin-Token", admin).send().await;
    let resp = resp.context("failed to connect to platform API")?;
    // A server from before the limit wants the fields it knows.
    if resp.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        anyhow::bail!("this server has no limit on projects per account");
    }
    let quota: Value = api_json(resp).await?;
    let (Some(count), Some(max)) = (quota["projects"].as_u64(), quota["projects_max"].as_u64())
    else {
        anyhow::bail!("this server has no limit on projects per account");
    };
    println!("Id:       {id}");
    let deleting = quota["projects_deleting"].as_u64().unwrap_or(0);
    println!("Projects: {}", projects_text(count, deleting, max));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projects_are_shown_against_the_limit() {
        let me = |p: Value| own_projects(&json!({ "id": "t", "projects": p }));
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            me(json!({"count": 0, "deleting": 0, "max": 20})),
            some("0 of 20")
        );
        assert_eq!(
            me(json!({"count": 3, "deleting": 1, "max": 20})),
            some("3 of 20 (1 still being deleted)")
        );
        for count in [20, 26] {
            assert_eq!(
                me(json!({"count": count, "deleting": 0, "max": 20})),
                Some(format!("{count} of 20; no more can be created"))
            );
        }
        // A server from before the limit, or one that couldn't count.
        assert_eq!(me(Value::Null), None);
        assert_eq!(own_projects(&json!({ "id": "t" })), None);
    }
}
