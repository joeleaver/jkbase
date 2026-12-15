//! The mail edge's Unix socket (design §3, D4): jkbase-mail asks the control plane here whether a
//! send may go, and reports what happened to it. The router is `jkbase_control::mail::edge`; this
//! is only the listener and its gate.
//!
//! **Gate.** Every connection's `SO_PEERCRED` uid must equal `--mail-edge-uid`, the dedicated
//! `jkbase-mail` user, or it is dropped before a byte is read. Root is refused too: nothing
//! legitimate connects as root (jkbase-server itself runs as root and never dials its own socket),
//! and admitting it would make the socket a second door for anything that gets root-adjacent
//! code execution without becoming the edge. The file is `0660` and owned by the edge uid, which
//! is defence in depth only; the uid check is the boundary.

use anyhow::{Context, Result, bail};
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

/// A slow edge (or a stuck one) can't hold a connection open without sending its headers.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a peer with `peer_uid` may talk to the control plane. `None` = the kernel couldn't say,
/// which is refused like any other mismatch.
pub(crate) fn peer_allowed(peer_uid: Option<u32>, edge_uid: u32) -> bool {
    peer_uid.is_some_and(|uid| uid == edge_uid && uid != 0)
}

/// Bind the socket at `path`: a stale socket from a previous run is removed (anything else at
/// that path is an operator error, never deleted), then the file is made `0660`, owned by the
/// edge uid. Called before serving so a misconfiguration fails boot.
pub(crate) fn bind(path: &Path, edge_uid: u32) -> Result<UnixListener> {
    if edge_uid == 0 {
        bail!("--mail-edge-uid must be the jkbase-mail user, never root");
    }
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path)
            .with_context(|| format!("removing stale mail edge socket {}", path.display()))?,
        Ok(_) => bail!(
            "{} exists and is not a socket; refusing to replace it",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("binding mail edge socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("chmod 0660 {}", path.display()))?;
    std::os::unix::fs::chown(path, Some(edge_uid), None)
        .with_context(|| format!("chown {} to uid {edge_uid}", path.display()))?;
    Ok(listener)
}

/// Accept forever, serving `router` to connections whose peer passes [`peer_allowed`].
/// `peer_uid` reads the peer's uid (`SO_PEERCRED` in production; injectable for tests).
pub(crate) async fn serve(
    listener: UnixListener,
    edge_uid: u32,
    router: Router,
    peer_uid: fn(&UnixStream) -> Option<u32>,
) {
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                // EMFILE and friends: back off rather than spin.
                tracing::error!(error = %e, "mail edge socket accept failed");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let uid = peer_uid(&stream);
        if !peer_allowed(uid, edge_uid) {
            tracing::warn!(peer_uid = ?uid, edge_uid, "mail edge socket: refused a connection from the wrong uid");
            drop(stream);
            continue;
        }
        let router = router.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| {
                tower::ServiceExt::oneshot(router.clone(), req)
            });
            if let Err(e) = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc)
                .await
                && !e.is_incomplete_message()
            {
                tracing::warn!(error = %e, "mail edge connection error");
            }
        });
    }
}

/// The kernel's view of who is on the other end (`SO_PEERCRED`).
pub(crate) fn so_peercred_uid(stream: &UnixStream) -> Option<u32> {
    stream.peer_cred().ok().map(|c| c.uid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_the_edge_uid_and_never_root() {
        assert!(peer_allowed(Some(990), 990));
        assert!(!peer_allowed(Some(991), 990));
        assert!(!peer_allowed(None, 990), "unknown peer");
        assert!(!peer_allowed(Some(0), 0), "root, even if configured");
        assert!(!peer_allowed(Some(0), 990));
    }

    async fn roundtrip(path: &Path) -> String {
        let mut s = UnixStream::connect(path).await.unwrap();
        s.write_all(b"GET /ping HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out).await;
        out
    }

    fn me() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }

    /// A real listener in a tempdir, with the real SO_PEERCRED: our own uid is served, any other
    /// configured uid makes the same connection get dropped unanswered.
    #[tokio::test]
    async fn real_peercred_admits_the_edge_uid_and_drops_others() {
        if me() == 0 {
            return; // root is never admitted; the decision itself is covered above.
        }
        let dir = tempfile::tempdir().unwrap();
        let router = Router::new().route("/ping", get(|| async { "pong" }));
        for (edge_uid, served) in [(me(), true), (me() + 1, false)] {
            let path = dir.path().join(format!("edge-{edge_uid}.sock"));
            let listener = UnixListener::bind(&path).unwrap();
            let task = tokio::spawn(serve(listener, edge_uid, router.clone(), so_peercred_uid));
            let out = roundtrip(&path).await;
            assert_eq!(out.contains("pong"), served, "edge uid {edge_uid}: {out:?}");
            if !served {
                assert!(out.is_empty(), "dropped before any byte: {out:?}");
            }
            task.abort();
        }
    }

    /// The injected uid reader decides: a peer reported as root is refused even when its real
    /// uid would pass.
    #[tokio::test]
    async fn injected_root_peer_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let router = Router::new().route("/ping", get(|| async { "pong" }));
        let task = tokio::spawn(serve(listener, me().max(1), router, |_| Some(0)));
        assert!(roundtrip(&path).await.is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn bind_replaces_a_stale_socket_but_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.sock");
        let uid = me();
        if uid == 0 {
            return;
        }
        drop(UnixListener::bind(&path).unwrap()); // leaves the file behind, like a crash
        let l = bind(&path, uid).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        drop(l);
        let file = dir.path().join("not-a-socket");
        std::fs::write(&file, b"keep me").unwrap();
        assert!(bind(&file, uid).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
        assert!(
            bind(&dir.path().join("x.sock"), 0).is_err(),
            "root edge uid refused"
        );
    }
}
