//! The mail edge's Unix socket (design §3, D4): jkbase-mail asks the control plane here whether a
//! send may go, and reports what happened to it. The router is `jkbase_control::mail::edge`; this
//! is only the listener and its gate.
//!
//! **Gate.** Every connection's `SO_PEERCRED` uid must equal `--mail-edge-uid`, the dedicated
//! `jkbase-mail` user, or it is dropped before a byte is read. Root is refused too: nothing
//! legitimate connects as root (jkbase-server itself runs as root and never dials its own socket),
//! and admitting it would make the socket a second door for anything that gets root-adjacent
//! code execution without becoming the edge. The file is `0660` and owned by the edge uid, in a
//! directory only we can write; that is defence in depth, the uid check is the boundary.
//!
//! **Passed descriptors.** Even the admitted edge is assumed compromised: anything it could attach
//! (`SCM_RIGHTS`) is read and released off the runtime ([`crate::mail_edge_stream`]), and so is
//! every connection and the listener itself when closed ([`jkbase_control::mail::release`]).

use crate::mail_edge_stream::{EdgeStream, refuse_passed_fds};
use anyhow::{Context, Result, bail};
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use jkbase_control::mail::release::{Released, release};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

/// A slow edge (or a stuck one) can't hold a connection open without sending its headers.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Edge connections served at once. Past it, accepting waits: the edge (one process, a small
/// client pool) never needs more, and a compromised one can't make this process hold more.
const MAX_EDGE_CONNECTIONS: usize = 64;

/// Whether a peer with `peer_uid` may talk to the control plane. `None` = the kernel couldn't say,
/// which is refused like any other mismatch.
pub(crate) fn peer_allowed(peer_uid: Option<u32>, edge_uid: u32) -> bool {
    peer_uid.is_some_and(|uid| uid == edge_uid && uid != 0)
}

/// The socket's directory must be ours and writable by nobody else. If the edge (or anyone) could
/// write it, a compromised edge could swap the socket path for a symlink between our bind and
/// chmod/chown, and have root re-own an arbitrary file; or plant a non-socket there to fail our
/// boot. Created `0711` if missing: the edge can reach the socket but not list or modify the dir.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("checking {}", dir.display()))?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != me || meta.mode() & 0o022 != 0 {
        bail!(
            "mail edge socket directory {} must be a directory owned by uid {me} and writable by \
             no one else",
            dir.display()
        );
    }
    Ok(())
}

/// Bind the socket at `path` in a private directory ([`ensure_private_dir`]): a stale socket
/// from a previous run is removed (anything else at that path is an operator error, never
/// deleted), then the file is made `0660`, owned by the edge uid, and refuses passed descriptors
/// where the kernel can ([`refuse_passed_fds`]). Called before serving so a misconfiguration fails
/// boot.
pub(crate) fn bind(path: &Path, edge_uid: u32) -> Result<UnixListener> {
    let listener = bind_private(path, edge_uid, false)?;
    listener.set_nonblocking(true)?;
    Ok(UnixListener::from_std(listener)?)
}

/// [`bind`] for the attestation socket. It takes descriptors: one is what it is asked about, so
/// `SO_PASSRIGHTS` stays on. Unregistered, as it accepts without the runtime ever owning a
/// connection, and releases what it is passed (`jkbase_control::mail::attest`).
pub(crate) fn bind_attest(path: &Path, edge_uid: u32) -> Result<std::os::unix::net::UnixListener> {
    bind_private(path, edge_uid, true)
}

fn bind_private(
    path: &Path,
    edge_uid: u32,
    takes_fds: bool,
) -> Result<std::os::unix::net::UnixListener> {
    if edge_uid == 0 {
        bail!("--mail-edge-uid must be the jkbase-mail user, never root");
    }
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .context("--mail-socket must be an absolute path")?;
    ensure_private_dir(dir)?;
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
    let listener = std::os::unix::net::UnixListener::bind(path)
        .with_context(|| format!("binding mail edge socket {}", path.display()))?;
    if !takes_fds
        && !refuse_passed_fds(listener.as_raw_fd())
            .context("SO_PASSRIGHTS on the mail edge socket")?
    {
        tracing::info!(
            "mail edge socket: no SO_PASSRIGHTS on this kernel; passed fds are released"
        );
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("chmod 0660 {}", path.display()))?;
    std::os::unix::fs::lchown(path, Some(edge_uid), None)
        .with_context(|| format!("chown {} to uid {edge_uid}", path.display()))?;
    Ok(listener)
}

/// Accept forever, serving `router` to connections whose peer passes [`peer_allowed`].
/// `peer_uid` reads the peer's uid (`SO_PEERCRED` in production; injectable for tests). Every
/// stream, refused or served, and the listener (its backlog) are [`release`]d, never closed here.
pub(crate) async fn serve(
    listener: UnixListener,
    edge_uid: u32,
    router: Router,
    peer_uid: fn(&UnixStream) -> Option<u32>,
) {
    let listener = Released::new(listener);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_EDGE_CONNECTIONS));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.get_ref().accept().await {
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
            release(stream);
            continue;
        }
        let router = router.clone();
        let stream = match EdgeStream::new(stream) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "mail edge socket: refused a connection (SO_OOBINLINE)");
                continue;
            }
        };
        tokio::spawn(async move {
            let _slot = slot;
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

/// The attestation socket (`jkbase_control::mail::attest`): the same uid gate as [`serve`], the
/// production listener's rules (`172.16.0.1:587`, peers on the bridge).
pub(crate) async fn serve_attest(
    listener: std::os::unix::net::UnixListener,
    edge_uid: u32,
    edge: std::sync::Arc<jkbase_control::mail::edge::EdgeState>,
) {
    jkbase_control::mail::attest::serve_attest(
        listener,
        edge,
        jkbase_control::mail::peer::PeerRules::submission(),
        move |s| {
            use std::os::fd::AsFd;
            peer_allowed(
                jkbase_control::mail::peer::unix_peer_uid(s.as_fd()),
                edge_uid,
            )
        },
    )
    .await;
}

/// The kernel's view of who is on the other end (`SO_PEERCRED`).
pub(crate) fn so_peercred_uid(stream: &UnixStream) -> Option<u32> {
    stream.peer_cred().ok().map(|c| c.uid())
}

#[cfg(test)]
#[path = "mail_edge_fd_tests.rs"]
mod fd_tests;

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

    /// A tempdir only we can write (tempfile honours the umask, which may leave it 0775).
    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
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

    /// The attestation socket has the same gate: the edge uid is answered, any other uid's
    /// connection is dropped before its descriptor is looked at. Bound as in production, so on a
    /// kernel with `SO_PASSRIGHTS` (6.16+) it also shows that this socket is passed descriptors.
    #[tokio::test]
    async fn the_attest_socket_admits_only_the_edge_uid() {
        use std::os::fd::AsRawFd;
        if me() == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = jkbase_control::store::Store::open(&dir.path().join("c.redb")).unwrap();
        let edge = std::sync::Arc::new(jkbase_control::mail::edge::EdgeState::new(
            store,
            "m.jkbase.test",
            std::sync::Arc::new(tokio::sync::Notify::new()),
        ));
        for (edge_uid, served) in [(me(), true), (me() + 1, false)] {
            let path = dir.path().join(format!("a-{edge_uid}.sock"));
            let listener = if served {
                bind_attest(&path, edge_uid).unwrap()
            } else {
                // Only root could give it to another uid.
                std::os::unix::net::UnixListener::bind(&path).unwrap()
            };
            let task = tokio::spawn(serve_attest(listener, edge_uid, edge.clone()));
            let out = tokio::task::spawn_blocking(move || {
                use std::io::Read;
                let mut s = std::os::unix::net::UnixStream::connect(path).unwrap();
                let f = std::fs::File::open("/dev/null").unwrap();
                // One byte carrying the descriptor, as the edge sends it.
                let mut byte = jkbase_common::mail_attest::ATTEST_GATEWAY;
                let mut iov = libc::iovec {
                    iov_base: (&raw mut byte).cast(),
                    iov_len: 1,
                };
                let mut cbuf = [0u64; 4];
                // SAFETY: a one-descriptor SCM_RIGHTS message built with the CMSG macros.
                unsafe {
                    let mut msg: libc::msghdr = std::mem::zeroed();
                    msg.msg_iov = &mut iov;
                    msg.msg_iovlen = 1;
                    msg.msg_control = cbuf.as_mut_ptr().cast();
                    msg.msg_controllen = libc::CMSG_SPACE(4) as _;
                    let c = libc::CMSG_FIRSTHDR(&msg);
                    (*c).cmsg_level = libc::SOL_SOCKET;
                    (*c).cmsg_type = libc::SCM_RIGHTS;
                    (*c).cmsg_len = libc::CMSG_LEN(4) as _;
                    libc::CMSG_DATA(c)
                        .cast::<i32>()
                        .write_unaligned(f.as_raw_fd());
                    libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
                }
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                out
            })
            .await
            .unwrap();
            // Served: /dev/null is no submission connection, so it names nobody.
            assert_eq!(
                out.contains("\"unknown\""),
                served,
                "edge uid {edge_uid}: {out:?}"
            );
            if !served {
                assert!(out.is_empty(), "dropped unanswered: {out:?}");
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
        let dir = private_tempdir();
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

    #[tokio::test]
    async fn bind_refuses_a_directory_others_can_write_and_creates_a_private_one() {
        let uid = me();
        if uid == 0 {
            return;
        }
        let dir = private_tempdir();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(
            bind(&shared.join("edge.sock"), uid).is_err(),
            "group-writable dir"
        );
        assert!(!shared.join("edge.sock").exists());
        let fresh = dir.path().join("run/mail");
        drop(bind(&fresh.join("edge.sock"), uid).unwrap());
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o711);
        assert!(bind(Path::new("edge.sock"), uid).is_err(), "relative path");
    }
}
