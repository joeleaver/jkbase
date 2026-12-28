//! `jkbase token`: replace the API token you are signed in with, or make one more.

use super::api_json;
use crate::credentials::{self, authenticated_client};
use anyhow::Context;
use clap::Subcommand;
use reqwest::StatusCode;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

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
    let token = || credentials::load_token()?.context("not authenticated");
    match command {
        TokenCommand::New { api } => {
            println!("{}", ask(&api, &token()?, "/me/token").await?);
            eprintln!(
                "Your new token, shown only now. On the other machine: jkbase login --token …"
            );
        }
        // It came from a place this can't write to. Not used here, so the old one goes on working
        // until the new one is in that place.
        TokenCommand::Replace { api } if credentials::from_env() => {
            println!("{}", ask(&api, &token()?, "/me/token/replace").await?);
            eprintln!(
                "Your new token, shown only now. Put it in JKBASE_TOKEN: the old one stops working \
                 when the new one is first used."
            );
        }
        TokenCommand::Replace { api } => {
            let path = credentials::credentials_path();
            println!("{}", replace_saved(&api, &path).await?);
        }
    }
    Ok(())
}

/// For each request: another command may be waiting for this one to finish.
const TIMEOUT: Duration = Duration::from_secs(30);

async fn ask(api: &str, token: &str, path: &str) -> anyhow::Result<String> {
    let resp = authenticated_client(token)
        .post(format!("{api}{path}"))
        .timeout(TIMEOUT)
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

/// Replace the token saved at `path`. The server ends it when the new one is first used, so the new
/// one is saved before that: stopped at any point, `path` holds a token that works.
async fn replace_saved(api: &str, path: &Path) -> anyhow::Result<String> {
    // Read under the lock: a command that replaced it just before has saved another.
    let _lock = credentials::lock(path);
    let old = credentials::saved_token(path)?.context("not authenticated")?;
    let new = ask(api, &old, "/me/token/replace").await?;
    unless_changed(path, &old)?;
    credentials::save_token_to(path, &new)
        .context("couldn't save the new token; your old one still works")?;
    match first_use(api, &new).await {
        Ok(()) => Ok("Token replaced and saved; the old one no longer works".to_string()),
        // Another machine with the old token asked for a replacement after this did.
        Err(e) if e.status() == Some(StatusCode::UNAUTHORIZED) => {
            unless_changed(path, &new)?;
            credentials::save_token_to(path, &old)?;
            match first_use(api, &old).await {
                Err(e) if e.status() == Some(StatusCode::UNAUTHORIZED) => anyhow::bail!(
                    "the token was replaced elsewhere at the same time, so this machine is signed \
                     out. Sign in with the token made there: jkbase login --token …"
                ),
                _ => anyhow::bail!(
                    "the token is being replaced elsewhere at the same time; this machine keeps \
                     the old one, which stops working when the one made there is first used"
                ),
            }
        }
        Err(e) => Ok(format!(
            "New token saved, but using it failed just now ({}); the old one stops working when \
             the new one is first used",
            e.without_url()
        )),
    }
}

/// Fails if `path` no longer holds `token`: where nothing could be locked, another command may have
/// saved its own, which stays. One that can't be read is left for the write to report.
fn unless_changed(path: &Path, token: &str) -> anyhow::Result<()> {
    if credentials::saved_token(path).is_ok_and(|now| now.as_deref() != Some(token)) {
        anyhow::bail!("the saved token was changed by another command meanwhile, and stays so");
    }
    Ok(())
}

async fn first_use(api: &str, token: &str) -> reqwest::Result<()> {
    let me = authenticated_client(token).get(format!("{api}/me"));
    me.timeout(TIMEOUT)
        .send()
        .await?
        .error_for_status()
        .map(|_| ())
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
    /// must find it saved at `path`. Its address, and how often it was used.
    async fn server(me: u16, path: &Path) -> (String, Arc<AtomicUsize>) {
        let uses = Arc::new(AtomicUsize::new(0));
        let (count, path) = (uses.clone(), path.to_path_buf());
        let first_use = move |headers: HeaderMap| async move {
            if headers["authorization"] == "Bearer old" {
                return (StatusCode::OK, Json(Value::Null));
            }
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
        replace_saved(&api, &path).await.unwrap();
        assert_eq!(uses.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn a_new_token_that_was_replaced_itself_leaves_the_old_one_saved() {
        let (_dir, path) = saved();
        let (api, _) = server(401, &path).await;
        let e = replace_saved(&api, &path).await.unwrap_err();
        assert!(e.to_string().contains("keeps the old one"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[tokio::test]
    async fn a_first_use_that_fails_otherwise_keeps_the_new_one() {
        let (_dir, path) = saved();
        let (api, _) = server(500, &path).await;
        let said = replace_saved(&api, &path).await.unwrap();
        assert!(said.contains("using it failed"), "{said}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn a_token_that_cant_be_saved_is_not_used() {
        let (dir, path) = saved();
        let uses = Arc::new(AtomicUsize::new(0));
        let (count, at) = (uses.clone(), path.clone());
        let ask = move || async move {
            // Now a folder is in the file's place.
            std::fs::remove_file(&at).unwrap();
            std::fs::create_dir_all(at.join("x")).unwrap();
            Json(serde_json::json!({ "token": "new" }))
        };
        let me = move || async move { count.fetch_add(1, Ordering::SeqCst).to_string() };
        let app = Router::new()
            .route("/me/token/replace", post(ask))
            .route("/me", get(me));
        let e = replace_saved(&serve(app).await, &path).await.unwrap_err();
        assert!(e.to_string().contains("old one still works"), "{e}");
        assert_eq!(uses.load(Ordering::SeqCst), 0);
        drop(dir);
    }

    /// As where nothing can be locked.
    #[tokio::test]
    async fn a_sign_in_during_the_request_stays() {
        let (_dir, path) = saved();
        let uses = Arc::new(AtomicUsize::new(0));
        let (count, at) = (uses.clone(), path.clone());
        let ask = move || async move {
            credentials::save_token_to(&at, "theirs").unwrap();
            Json(serde_json::json!({ "token": "new" }))
        };
        let me = move || async move { count.fetch_add(1, Ordering::SeqCst).to_string() };
        let app = Router::new()
            .route("/me/token/replace", post(ask))
            .route("/me", get(me));
        let e = replace_saved(&serve(app).await, &path).await.unwrap_err();
        assert!(e.to_string().contains("changed by another"), "{e}");
        assert_eq!(uses.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    }

    /// As where nothing can be locked, and the new token was dropped for another's.
    #[tokio::test]
    async fn a_sign_in_during_the_first_use_stays() {
        let (_dir, path) = saved();
        let at = path.clone();
        let ask = || async { Json(serde_json::json!({ "token": "new" })) };
        let me = move || async move {
            credentials::save_token_to(&at, "theirs").unwrap();
            StatusCode::UNAUTHORIZED
        };
        let app = Router::new()
            .route("/me/token/replace", post(ask))
            .route("/me", get(me));
        let e = replace_saved(&serve(app).await, &path).await.unwrap_err();
        assert!(e.to_string().contains("changed by another"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    }

    /// Tokens as the server keeps them: the one that works, and the one waiting to replace it.
    #[derive(Default)]
    struct Tokens {
        made: usize,
        works: String,
        waiting: Option<String>,
    }

    impl Tokens {
        fn take(&mut self, headers: &HeaderMap) -> StatusCode {
            let given = headers["authorization"].to_str().unwrap()["Bearer ".len()..].to_string();
            if self.waiting.as_ref() == Some(&given) {
                self.works = self.waiting.take().unwrap();
            }
            match self.works == given {
                true => StatusCode::OK,
                false => StatusCode::UNAUTHORIZED,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn commands_at_once_leave_a_token_that_works() {
        let (_dir, path) = saved();
        commands_at_once(path).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn commands_at_once_where_the_file_cant_be_swapped_do_too() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = saved();
        let mode = |m| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(m)).unwrap();
        mode(0o500);
        commands_at_once(path).await;
        mode(0o700);
    }

    async fn commands_at_once(path: std::path::PathBuf) {
        let tokens = Arc::new(std::sync::Mutex::new(Tokens {
            works: "old".into(),
            ..Tokens::default()
        }));
        let (asked, used) = (tokens.clone(), tokens.clone());
        let ask = move |headers: HeaderMap| async move {
            let mut t = asked.lock().unwrap();
            let status = t.take(&headers);
            t.made += 1;
            let new = format!("new-{}", t.made);
            if status == StatusCode::OK {
                t.waiting = Some(new.clone());
            }
            (status, Json(serde_json::json!({ "token": new })))
        };
        let me = move |headers: HeaderMap| async move {
            (used.lock().unwrap().take(&headers), Json(Value::Null))
        };
        let app = Router::new()
            .route("/me/token/replace", post(ask))
            .route("/me", get(me));
        let api = serve(app).await;
        // Each on its own runtime, as the commands are: waiting for the lock blocks the thread.
        let commands: Vec<_> = (0..4)
            .map(|_| {
                let (api, path) = (api.clone(), path.clone());
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(replace_saved(&api, &path)).unwrap();
                })
            })
            .collect();
        tokio::task::spawn_blocking(|| commands.into_iter().for_each(|c| c.join().unwrap()))
            .await
            .unwrap();
        let t = tokens.lock().unwrap();
        assert_eq!((t.made, &t.waiting), (4, &None));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), t.works);
    }

    #[tokio::test]
    async fn replaced_and_used_elsewhere_it_says_signed_out() {
        let (_dir, path) = saved();
        let app = Router::new()
            .route(
                "/me/token/replace",
                post(|| async { Json(serde_json::json!({ "token": "new" })) }),
            )
            .route("/me", get(|| async { StatusCode::UNAUTHORIZED }));
        let e = replace_saved(&serve(app).await, &path).await.unwrap_err();
        assert!(e.to_string().contains("signed out"), "{e}");
    }

    #[tokio::test]
    async fn an_older_server_changes_nothing() {
        let (_dir, path) = saved();
        let api = serve(Router::new()).await;
        let e = replace_saved(&api, &path).await.unwrap_err();
        assert!(e.to_string().contains("can't replace tokens yet"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }
}
