//! Writes that were authorized before a project's delete must not land after it (P0-DEL-1).
//!
//! The attack: a tenant authenticates a `git push` for its project, trickles the body, deletes
//! the project, and waits for another tenant to register the same slug and create its repo. If
//! the stalled push then wrote, its objects and refs would land in the victim's repo.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn add_tenant(store: &Store, id: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: id.to_string(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let raw = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&raw).unwrap(),
            created_at: 1,
        })
        .unwrap();
    raw
}

fn git(dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git");
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input).unwrap();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// A `git-receive-pack` request body creating `refs/heads/main` at a fresh commit.
fn receive_pack_body(dir: &Path) -> (Vec<u8>, String) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"], None);
    std::fs::write(dir.join("jkbase.toml"), "attacker-controlled\n").unwrap();
    git(dir, &["add", "."], None);
    git(dir, &["commit", "-q", "-m", "x"], None);
    let sha = String::from_utf8(git(dir, &["rev-parse", "HEAD"], None))
        .unwrap()
        .trim()
        .to_string();
    let pack = git(
        dir,
        &["pack-objects", "--stdout", "--revs", "-q"],
        Some(format!("{sha}\n").as_bytes()),
    );
    let zero = "0".repeat(40);
    let mut body = jkbase_control::git_http::pkt_line(&format!(
        "{zero} {sha} refs/heads/main\0report-status\n"
    ));
    body.extend_from_slice(b"0000");
    body.extend_from_slice(&pack);
    (body, sha)
}

async fn api(
    addr: std::net::SocketAddr,
    method: reqwest::Method,
    path: &str,
    token: &str,
    json: Option<serde_json::Value>,
) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(token);
    if let Some(j) = json {
        req = req.json(&j);
    }
    req.send().await.unwrap()
}

async fn mint_git_token(addr: std::net::SocketAddr, token: &str) -> String {
    let r = api(addr, reqwest::Method::POST, "/projects/app/repo/git-token", token, None).await;
    assert_eq!(r.status(), 201);
    r.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

fn basic(token: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("jkbase:{token}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_push_cannot_write_into_the_next_owners_repo() {
    let base = std::env::temp_dir().join(format!("jkbase-delrace-git-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("data/hosting")).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    let attacker = add_tenant(&store, "tenant-1");
    let victim = add_tenant(&store, "tenant-2");
    let state = Arc::new(AppState::new(
        store.clone(),
        LogStore::new(base.join("logs")),
        base.join("data/hosting"),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone(), "jkbase.app".to_string());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await });
    let (body, sha) = receive_pack_body(&base.join("src"));
    let mk = serde_json::json!({ "name": "app" });

    // The attacker registers `app`, mints a push token and starts a push it never finishes.
    let r = api(addr, reqwest::Method::POST, "/projects", &attacker, Some(mk.clone())).await;
    assert_eq!(r.status(), 201);
    let push_token = mint_git_token(addr, &attacker).await;
    let mut push = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /git/app/git-receive-pack HTTP/1.1\r\nHost: api.jkbase.app\r\n\
         Authorization: Basic {}\r\nContent-Type: application/x-git-receive-pack-request\r\n\
         Content-Length: {}\r\n\r\n",
        basic(&push_token),
        body.len()
    );
    let half = body.len() / 2;
    push.write_all(head.as_bytes()).await.unwrap();
    push.write_all(&body[..half]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await; // the server is now reading the body

    // It deletes the project mid-push; the delete is not held up by the stalled body.
    let del = tokio::time::timeout(
        Duration::from_secs(20),
        api(addr, reqwest::Method::DELETE, "/projects/app", &attacker, None),
    )
    .await
    .expect("delete hung behind the stalled push");
    assert_eq!(del.status(), 204);

    // The victim registers the slug and opens its own repo (the push handshake creates it).
    let r = api(addr, reqwest::Method::POST, "/projects", &victim, Some(mk)).await;
    assert_eq!(r.status(), 201);
    let victim_push = mint_git_token(addr, &victim).await;
    let r = reqwest::Client::new()
        .get(format!(
            "http://{addr}/git/app/info/refs?service=git-receive-pack"
        ))
        .header("authorization", format!("Basic {}", basic(&victim_push)))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let repo = base.join("data/git/app.git");
    assert!(repo.join("HEAD").exists());

    // Now the stalled push finishes its body.
    let _ = push.write_all(&body[half..]).await; // the server may already have answered
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), push.read_to_end(&mut resp)).await;
    let resp = String::from_utf8_lossy(&resp);
    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "the stalled push was accepted: {resp}"
    );

    // Nothing of the attacker's landed in the victim's repo.
    let main = Command::new("git")
        .args(["--git-dir", &repo.to_string_lossy(), "rev-parse", "--verify", "-q"])
        .arg("refs/heads/main")
        .output()
        .unwrap();
    assert!(
        !main.status.success(),
        "the attacker's push set the victim's main to {}",
        String::from_utf8_lossy(&main.stdout)
    );
    let obj = Command::new("git")
        .args(["--git-dir", &repo.to_string_lossy(), "cat-file", "-e", &sha])
        .output()
        .unwrap();
    assert!(
        !obj.status.success(),
        "the attacker's commit landed in the victim's repo"
    );
}
