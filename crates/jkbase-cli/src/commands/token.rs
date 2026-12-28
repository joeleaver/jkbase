//! `jkbase token`: replace the API token you are signed in with, or make one more.

use super::api_json;
use crate::credentials::{self, authenticated_client};
use anyhow::Context;
use clap::Subcommand;
use reqwest::StatusCode;
use serde_json::Value;
use std::path::Path;

#[derive(Subcommand)]
pub enum TokenCommand {
    /// Replace the token this machine is signed in with; the old one stops working, here and
    /// anywhere else it was copied to. Your other tokens are not affected
    Replace {
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
    /// Make one more token, for another device or CI, and print it. No token stops working
    New {
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

pub(super) async fn run(command: TokenCommand) -> anyhow::Result<()> {
    let token = credentials::load_token()?.context("not authenticated")?;
    match command {
        TokenCommand::New { api } => {
            println!("{}", ask(&api, &token, "/me/token").await?);
            eprintln!(
                "Your new token, shown only now. On the other machine: jkbase login --token …"
            );
        }
        // It came from a place this can't write to. Not used here, so the old one goes on working
        // until the new one is in that place.
        TokenCommand::Replace { api } if credentials::from_env() => {
            println!("{}", ask(&api, &token, "/me/token/replace").await?);
            eprintln!(
                "Your new token, shown only now. Put it in JKBASE_TOKEN: the old one stops working \
                 when the new one is first used."
            );
        }
        TokenCommand::Replace { api } => {
            let path = credentials::credentials_path();
            println!("{}", replace_saved(&api, &token, &path).await?);
        }
    }
    Ok(())
}

async fn ask(api: &str, token: &str, path: &str) -> anyhow::Result<String> {
    let resp = authenticated_client(token)
        .post(format!("{api}{path}"))
        .send()
        .await
        .context("failed to connect to platform API")?;
    if resp.status() == StatusCode::NOT_FOUND {
        anyhow::bail!("this server can't replace tokens yet; nothing was changed");
    }
    let body: Value = api_json(resp).await?;
    let token = body["token"].as_str().context("invalid API response")?;
    Ok(token.to_string())
}

/// Replace `old`, saved at `path`. The server ends it when the new one is first used, so the new
/// one is saved before that: stopped at any point, `path` holds a token that works.
async fn replace_saved(api: &str, old: &str, path: &Path) -> anyhow::Result<String> {
    let new = ask(api, old, "/me/token/replace").await?;
    credentials::save_token_to(path, &new)
        .context("couldn't save the new token; your old one still works")?;
    let used = authenticated_client(&new)
        .get(format!("{api}/me"))
        .send()
        .await;
    match used.and_then(|resp| resp.error_for_status()) {
        Ok(_) => Ok("Token replaced and saved; the old one no longer works".to_string()),
        // Someone else signed in with the old token asked for a replacement after this did.
        Err(e) if e.status() == Some(StatusCode::UNAUTHORIZED) => {
            credentials::save_token_to(path, old)?;
            anyhow::bail!(
                "the token was being replaced elsewhere at the same time; yours is unchanged. \
                 Try again, or sign in with the token made there"
            )
        }
        Err(e) => Ok(format!(
            "New token saved, but using it failed just now ({}); the old one stops working when \
             the new one is first used",
            e.without_url()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A server that replaces "old" with "new" and answers `me` to the first use of it, which
    /// must find `saved` in the file. Its address, and how often it was used.
    async fn server(me: u16, path: &Path) -> (String, Arc<AtomicUsize>) {
        let uses = Arc::new(AtomicUsize::new(0));
        let (count, path) = (uses.clone(), path.to_path_buf());
        let first_use = move |headers: HeaderMap| async move {
            count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(headers["authorization"], "Bearer new");
            assert_eq!(std::fs::read_to_string(path).unwrap(), "new");
            (StatusCode::from_u16(me).unwrap(), Json(Value::Null))
        };
        let app = Router::new()
            .route(
                "/me/token/replace",
                post(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer old");
                    Json(serde_json::json!({ "token": "new" }))
                }),
            )
            .route("/me", get(first_use));
        (serve(app).await, uses)
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        api
    }

    fn saved() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".jkbase").join("credentials");
        credentials::save_token_to(&path, "old").unwrap();
        (dir, path)
    }

    #[tokio::test]
    async fn the_new_token_is_saved_before_it_is_used() {
        let (_dir, path) = saved();
        let (api, uses) = server(200, &path).await;
        replace_saved(&api, "old", &path).await.unwrap();
        assert_eq!(uses.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn a_new_token_that_was_replaced_itself_leaves_the_old_one_saved() {
        let (_dir, path) = saved();
        let (api, _) = server(401, &path).await;
        assert!(replace_saved(&api, "old", &path).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[tokio::test]
    async fn a_first_use_that_fails_otherwise_keeps_the_new_one() {
        let (_dir, path) = saved();
        let (api, _) = server(500, &path).await;
        let said = replace_saved(&api, "old", &path).await.unwrap();
        assert!(said.contains("using it failed"), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn a_token_that_cant_be_saved_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        // A folder in the file's place.
        let path = dir.path().join("credentials");
        std::fs::create_dir_all(path.join("x")).unwrap();
        let (api, uses) = server(200, &path).await;
        assert!(replace_saved(&api, "old", &path).await.is_err());
        assert_eq!(uses.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_older_server_changes_nothing() {
        let (_dir, path) = saved();
        let api = serve(Router::new()).await;
        let e = replace_saved(&api, "old", &path).await.unwrap_err();
        assert!(e.to_string().contains("can't replace tokens yet"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }
}
