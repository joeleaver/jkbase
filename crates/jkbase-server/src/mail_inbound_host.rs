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
/// rules apply exactly when the code that serves them does.
///
/// Failure-atomic: an `Err` means the rename never happened, so the previous copy still answers
/// (the deploy refuses on it, keeping code and rules in step). The rename is the commit; a
/// directory fsync failing after it is logged, not returned: the new rules already answer, and
/// were the rename lost to a crash, boot's [`recommit_all_rules`] re-copies from `live`.
pub(crate) fn commit_inbound_rules(
    data_dir: &std::path::Path,
    project_id: &str,
) -> std::io::Result<()> {
    let live = data_dir.join("hosting").join(project_id).join("live");
    commit_inbound_rules_of(&live, data_dir, project_id)
}

/// [`commit_inbound_rules`] from the deployment tree `tree`.
pub(crate) fn commit_inbound_rules_of(
    tree: &std::path::Path,
    data_dir: &std::path::Path,
    project_id: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if !plain_id(project_id) {
        return Err(std::io::Error::other("not a project id"));
    }
    let proj = data_dir.join("hosting").join(project_id);
    // Absent means no mail; unreadable or oversized is an error, never silently "no mail" (the
    // sidecar is host-authored, so over [`MAX_SIDECAR`] is a fault, not a tenant's choice).
    // `live` itself is the deploy's symlink; the sidecar under it must be a regular file, never
    // followed (the build writes it and `link_tree` refuses tenant `_` entries; this holds even
    // if that ever slips).
    let sidecar = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(tree.join("_mail.json"));
    let rules = match sidecar {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
        Ok(f) if !f.metadata()?.is_file() => {
            return Err(std::io::Error::other("_mail.json is not a regular file"));
        }
        Ok(f) => {
            let mut buf = Vec::new();
            f.take(MAX_SIDECAR + 1).read_to_end(&mut buf)?;
            if buf.len() as u64 > MAX_SIDECAR {
                return Err(std::io::Error::other("_mail.json over its size bound"));
            }
            buf
        }
    };
    // A temp name per writer: boot's re-copy and a cold-boot wake's commit can overlap (the proxy
    // serves before mail boots), and a shared name would let one truncate the other's file
    // mid-write. Both copy the same `live`, so whichever rename lands last is right.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = proj.join(format!(".mail-committed.{}.{n}.tmp", std::process::id()));
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(&rules)?;
        // Data durable before the name points at it: a crash can't leave a renamed, empty copy.
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, proj.join(COMMITTED))
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::File::open(&proj).and_then(|d| d.sync_all()) {
        tracing::warn!(project = %project_id, error = %e,
            "mail: committed rules in force but their rename isn't durable; boot re-copies them");
    }
    Ok(())
}

/// At boot, no deploy is in flight (this runs before the control API serves; a cold-boot wake
/// may commit beside it, from the same `live`), so every `live` is committed: re-copy every
/// project's rules from it. Leftover temp copies of a crashed writer are removed. Not only projects lacking a copy — a crash
/// between a deploy's `live` swap and its copy, or a lost rename, would otherwise leave stale
/// rules in force until the next deploy.
pub(crate) fn recommit_all_rules(data_dir: &std::path::Path) {
    let Ok(projects) = std::fs::read_dir(data_dir.join("hosting")) else {
        return;
    };
    for p in projects.flatten() {
        let id = p.file_name().to_string_lossy().into_owned();
        if !plain_id(&id) {
            continue;
        }
        remove_stale_temps(&p.path());
        if !p.path().join("live").exists() {
            continue;
        }
        if let Err(e) = commit_inbound_rules(data_dir, &id) {
            tracing::error!(project = %id, error = %e, "mail: committing inbound rules failed");
        }
    }
}

/// Remove temp copies left by a writer that crashed before its rename (names from an earlier
/// process only: this process's writers may be mid-copy).
fn remove_stale_temps(proj: &std::path::Path) {
    let ours = format!(".mail-committed.{}.", std::process::id());
    let Ok(entries) = std::fs::read_dir(proj) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(".mail-committed.")
            && name.ends_with(".tmp")
            && !name.starts_with(&ours)
        {
            let _ = std::fs::remove_file(e.path());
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
        recommit_all_rules(dir.path());
        let accepts =
            |who| read_committed_inbound(dir.path(), "p1").is_some_and(|c| c.accepts(who));
        assert!(accepts("support"));
        // The deploy swaps `live` to v2 and is refused: v2's rule never applies.
        std::fs::remove_file(hosting.join("live")).unwrap();
        std::os::unix::fs::symlink(&v2, hosting.join("live")).unwrap();
        assert!(!accepts("sales") && accepts("support"));
        // The commit point moves them.
        commit(dir.path());
        assert!(accepts("sales") && !accepts("support"));
    }

    /// Review: boot only filled MISSING copies, so a crash between a deploy's `live` swap and
    /// its copy left the old rules answering under the new code until the next deploy. Boot
    /// (nothing mid-deploy) re-copies every project from `live`.
    #[test]
    fn boot_recommits_a_stale_copy_from_live() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hosting/p1/live");
        std::fs::create_dir_all(&live).unwrap();
        let rule = |who: &str| format!(r#"{{"inbound":{{"route":"/in","recipients":["{who}"]}}}}"#);
        std::fs::write(live.join("_mail.json"), rule("support")).unwrap();
        commit(dir.path());
        // The crash: `live` moved on, the copy never followed.
        std::fs::write(live.join("_mail.json"), rule("sales")).unwrap();
        recommit_all_rules(dir.path());
        let cfg = read_committed_inbound(dir.path(), "p1").unwrap();
        assert!(cfg.accepts("sales") && !cfg.accepts("support"));
    }

    /// An unreadable or oversized sidecar fails the commit and leaves the previous copy in
    /// force, never committing "no mail" in its place.
    #[test]
    fn a_failed_commit_keeps_the_previous_copy() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hosting/p1/live");
        std::fs::create_dir_all(&live).unwrap();
        let ok = r#"{"inbound":{"route":"/in","recipients":["support"]}}"#;
        std::fs::write(live.join("_mail.json"), ok).unwrap();
        commit(dir.path());
        std::fs::write(
            live.join("_mail.json"),
            vec![b' '; MAX_SIDECAR as usize + 1],
        )
        .unwrap();
        assert!(commit_inbound_rules(dir.path(), "p1").is_err());
        assert!(read_committed_inbound(dir.path(), "p1").is_some_and(|c| c.accepts("support")));
    }

    /// Boot's re-copy and a cold-boot wake's commit can overlap: each writer has its own temp
    /// name, so neither truncates or renames away the other's copy (a shared name failed with
    /// ENOENT when the other's rename took it first).
    #[test]
    fn overlapping_commits_each_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hosting/p1/live");
        std::fs::create_dir_all(&live).unwrap();
        let ok = r#"{"inbound":{"route":"/in","recipients":["support"]}}"#;
        std::fs::write(live.join("_mail.json"), ok).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..50 {
                        commit_inbound_rules(dir.path(), "p1").unwrap();
                        let cfg = read_committed_inbound(dir.path(), "p1");
                        assert!(cfg.is_some_and(|c| c.accepts("support")), "a torn copy");
                    }
                });
            }
        });
    }

    /// The sidecar is never followed through a symlink, and a crashed writer's temp copy is
    /// cleaned at boot.
    #[test]
    fn a_symlinked_sidecar_is_refused_and_stale_temps_go() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("hosting/p1");
        let live = proj.join("live");
        std::fs::create_dir_all(&live).unwrap();
        let ok = r#"{"inbound":{"route":"/in","recipients":["support"]}}"#;
        std::fs::write(live.join("_mail.json"), ok).unwrap();
        commit(dir.path());
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(
            &elsewhere,
            r#"{"inbound":{"route":"/in","recipients":["sales"]}}"#,
        )
        .unwrap();
        std::fs::remove_file(live.join("_mail.json")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, live.join("_mail.json")).unwrap();
        assert!(commit_inbound_rules(dir.path(), "p1").is_err());
        assert!(read_committed_inbound(dir.path(), "p1").is_some_and(|c| c.accepts("support")));
        let stale = proj.join(".mail-committed.1.0.tmp");
        std::fs::write(&stale, b"half").unwrap();
        recommit_all_rules(dir.path());
        assert!(!stale.exists(), "a crashed writer's temp copy stays");
    }
}
