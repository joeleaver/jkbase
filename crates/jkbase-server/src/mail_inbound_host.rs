//! The host half of inbound mail (M4, docs/managed-mail-design.md §4(g)): the
//! [`InboundHost`] the control plane's inbound routes call. It reads a project's rules from its
//! committed deployment's `_mail.json` sidecar (host-authored at build, so a tenant can't forge
//! one; copied at the deploy's commit point, so a refused deploy never applies its rules, and a
//! rollback rolls them back with the code), wakes the app VM through the same seam HTTP
//! routing uses, and POSTs the signed message to it on the VM's `:80` — the way a cron fires a
//! function (`scheduler::fire_schedule`). The app's answer is classified by the control plane.

use jkbase_common::config::{MailConfig, MailInboundConfig};
use jkbase_control::mail::inbound::{AppOutcome, InboundHost};
use jkbase_proxy::WakeCallback;
use jkbase_proxy::tls::CertManager;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Wake + connect + the app's answer, all told.
const POST_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest `_mail.json` read (50 patterns of 64 bytes and a route fit in a few KiB).
const MAX_SIDECAR: u64 = 64 * 1024;

/// Where the agent serves HTTP in every app VM.
pub(crate) const APP_PORT: u16 = 80;

pub(crate) struct ServerInboundHost {
    pub(crate) data_dir: PathBuf,
    pub(crate) wake: WakeCallback,
    /// [`APP_PORT`]; a test points it at its own listener.
    pub(crate) app_port: u16,
    pub(crate) cert_manager: Option<Arc<CertManager>>,
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The committed copy of a project's rules: `{data_dir}/hosting/{project}/_mail.committed.json`.
/// Empty means the committed deployment takes no mail.
const COMMITTED: &str = "_mail.committed.json";

/// Read at most [`MAX_SIDECAR`] bytes of `path`; `None` if absent, unreadable or over.
fn read_bounded(path: &std::path::Path) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SIDECAR + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= MAX_SIDECAR).then_some(buf)
}

/// Commit the rules of the deployment `live` now points at, for RCPT and delivery to read.
///
/// `live` swaps BEFORE a deploy commits (the control plane undoes it if the deploy is refused),
/// so rules read straight from `live` would accept mail under a refused deploy's rule that
/// delivery, reading the restored tree, then drops as "no longer accepted", after the sender had
/// its 250. The host calls this at the deploy's commit point (past its last refusal), so the
/// rules apply exactly when the code that serves them does. Atomic (temp + rename).
pub(crate) fn commit_inbound_rules(
    data_dir: &std::path::Path,
    project_id: &str,
) -> std::io::Result<()> {
    if !plain_id(project_id) {
        return Err(std::io::Error::other("not a project id"));
    }
    let proj = data_dir.join("hosting").join(project_id);
    let rules = read_bounded(&proj.join("live").join("_mail.json")).unwrap_or_default();
    let tmp = proj.join(".mail-committed.tmp");
    std::fs::write(&tmp, &rules)?;
    std::fs::rename(&tmp, proj.join(COMMITTED))
}

/// At boot, nothing is mid-deploy, so `live` is committed: commit it for every project that has
/// no committed rules yet (projects last deployed before the rules were committed separately).
pub(crate) fn backfill_committed_rules(data_dir: &std::path::Path) {
    let Ok(projects) = std::fs::read_dir(data_dir.join("hosting")) else {
        return;
    };
    for p in projects.flatten() {
        let id = p.file_name().to_string_lossy().into_owned();
        if !plain_id(&id) || p.path().join(COMMITTED).exists() || !p.path().join("live").exists() {
            continue;
        }
        if let Err(e) = commit_inbound_rules(data_dir, &id) {
            tracing::error!(project = %id, error = %e, "mail: committing inbound rules failed");
        }
    }
}

/// The committed deployment's `[mail.inbound]`, parsed and re-validated.
pub(crate) fn read_committed_inbound(
    data_dir: &std::path::Path,
    project_id: &str,
) -> Option<MailInboundConfig> {
    if !plain_id(project_id) {
        return None;
    }
    let buf = read_bounded(&data_dir.join("hosting").join(project_id).join(COMMITTED))?;
    MailConfig::from_sidecar(&buf)?.inbound
}

#[async_trait::async_trait]
impl InboundHost for ServerInboundHost {
    fn live_inbound(&self, project_id: &str) -> Option<MailInboundConfig> {
        read_committed_inbound(&self.data_dir, project_id)
    }

    async fn post_to_app(
        &self,
        project_id: &str,
        route: &str,
        headers: Vec<(&'static str, String)>,
        body: hyper::body::Bytes,
    ) -> AppOutcome {
        let call = async {
            let ip = (self.wake)(project_id.to_string())
                .await
                .map_err(|e| anyhow::anyhow!("wake failed: {e:?}"))?;
            let port = self.app_port;
            let stream = tokio::net::TcpStream::connect(format!("{ip}:{port}")).await?;
            let io = hyper_util::rt::TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
            tokio::spawn(conn);
            // Origin-form target and an explicit Host: this low-level client adds none, the agent
            // passes headers through as they are, and an HTTP/1.1 request without Host is a 400
            // to strict servers (Node's among them), which would fail every copy for good.
            let mut req = hyper::Request::builder()
                .method(hyper::Method::POST)
                .uri(route)
                .header(hyper::header::HOST, format!("{ip}:{port}"))
                .header("x-jkbase-trigger", "mail")
                .header("content-length", body.len());
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let req = req.body(http_body_util::Full::new(body))?;
            let resp = sender.send_request(req).await?;
            Ok::<_, anyhow::Error>(resp.status().as_u16())
        };
        match tokio::time::timeout(POST_TIMEOUT, call).await {
            Ok(Ok(status)) => AppOutcome::Status(status),
            Ok(Err(e)) => AppOutcome::Unreachable(e.to_string()),
            Err(_) => AppOutcome::Unreachable("timed out".into()),
        }
    }

    fn mx_tls(&self) -> Option<(String, String)> {
        self.cert_manager.as_ref()?.mx_cert_pem()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The POST an app sees: origin-form path, a Host, the signed headers and the raw message.
    #[tokio::test]
    async fn posts_to_the_app_with_a_host_header() {
        use axum::extract::Request;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().fallback(move |req: Request| {
            let tx = tx.clone();
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                tx.send((parts, body)).unwrap();
                axum::http::StatusCode::ACCEPTED
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let host = ServerInboundHost {
            data_dir: PathBuf::new(),
            wake: Arc::new(|_| Box::pin(async { Ok("127.0.0.1".to_string()) })),
            app_port: port,
            cert_manager: None,
        };
        let out = host
            .post_to_app(
                "p1",
                "/_mail/in",
                vec![("jkbase-mail-id", "in_00".into())],
                hyper::body::Bytes::from_static(b"Subject: x\r\n\r\nb\r\n"),
            )
            .await;
        assert_eq!(out, AppOutcome::Status(202));
        let (parts, body) = rx.recv().await.unwrap();
        assert_eq!(parts.uri, "/_mail/in");
        assert_eq!(parts.headers["host"], format!("127.0.0.1:{port}"));
        assert_eq!(parts.headers["jkbase-mail-id"], "in_00");
        assert_eq!(parts.headers["x-jkbase-trigger"], "mail");
        assert_eq!(&body[..], b"Subject: x\r\n\r\nb\r\n");
    }

    fn commit(dir: &std::path::Path) {
        commit_inbound_rules(dir, "p1").unwrap();
    }

    #[test]
    fn reads_only_a_valid_committed_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hosting/p1/live");
        std::fs::create_dir_all(&live).unwrap();
        commit(dir.path());
        assert!(
            read_committed_inbound(dir.path(), "p1").is_none(),
            "no sidecar"
        );
        std::fs::write(
            live.join("_mail.json"),
            r#"{"inbound":{"route":"/_mail/in","recipients":["support"]}}"#,
        )
        .unwrap();
        commit(dir.path());
        let cfg = read_committed_inbound(dir.path(), "p1").unwrap();
        assert!(cfg.accepts("Support"));
        assert!(read_committed_inbound(dir.path(), "../p1").is_none());
        assert!(commit_inbound_rules(dir.path(), "../p1").is_err());
        std::fs::write(
            live.join("_mail.json"),
            r#"{"inbound":{"route":"x","recipients":[]}}"#,
        )
        .unwrap();
        commit(dir.path());
        assert!(
            read_committed_inbound(dir.path(), "p1").is_none(),
            "re-validated"
        );
    }

    /// M4 review: rules applied as soon as `live` swapped, before the deploy committed, so mail
    /// accepted under a refused deploy's new rule was dropped at delivery after its 250. Only the
    /// commit point moves the rules; until then the previous ones answer.
    #[test]
    fn a_swapped_but_uncommitted_live_changes_no_rules() {
        let dir = tempfile::tempdir().unwrap();
        let hosting = dir.path().join("hosting/p1");
        let (v1, v2) = (hosting.join("v1"), hosting.join("v2"));
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        let rule = |who: &str| format!(r#"{{"inbound":{{"route":"/in","recipients":["{who}"]}}}}"#);
        std::fs::write(v1.join("_mail.json"), rule("support")).unwrap();
        std::fs::write(v2.join("_mail.json"), rule("sales")).unwrap();
        std::os::unix::fs::symlink(&v1, hosting.join("live")).unwrap();
        // A project last deployed before rules were committed: boot commits what's live.
        backfill_committed_rules(dir.path());
        let accepts =
            |who| read_committed_inbound(dir.path(), "p1").is_some_and(|c| c.accepts(who));
        assert!(accepts("support"));
        // The deploy swaps `live` to v2 and is refused: v2's rule never applies.
        std::fs::remove_file(hosting.join("live")).unwrap();
        std::os::unix::fs::symlink(&v2, hosting.join("live")).unwrap();
        assert!(!accepts("sales") && accepts("support"));
        // A backfill leaves committed rules alone; the commit point moves them.
        backfill_committed_rules(dir.path());
        assert!(accepts("support"));
        commit(dir.path());
        assert!(accepts("sales") && !accepts("support"));
    }
}
