//! The host half of inbound mail (M4, docs/managed-mail-design.md §4(g)): the
//! [`InboundHost`] the control plane's inbound routes call. It reads a project's live rules from
//! its deployed `_mail.json` sidecar (host-authored at build, so a tenant can't forge one, and a
//! rollback rolls the rules back with the code), wakes the app VM through the same seam HTTP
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

pub(crate) struct ServerInboundHost {
    pub(crate) data_dir: PathBuf,
    pub(crate) wake: WakeCallback,
    pub(crate) cert_manager: Option<Arc<CertManager>>,
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `{data_dir}/hosting/{project}/live/_mail.json`, parsed and re-validated.
pub(crate) fn read_live_inbound(
    data_dir: &std::path::Path,
    project_id: &str,
) -> Option<MailInboundConfig> {
    if !plain_id(project_id) {
        return None;
    }
    let path = data_dir
        .join("hosting")
        .join(project_id)
        .join("live")
        .join("_mail.json");
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SIDECAR + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_SIDECAR {
        return None;
    }
    MailConfig::from_sidecar(&buf)?.inbound
}

#[async_trait::async_trait]
impl InboundHost for ServerInboundHost {
    fn live_inbound(&self, project_id: &str) -> Option<MailInboundConfig> {
        read_live_inbound(&self.data_dir, project_id)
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
            let stream = tokio::net::TcpStream::connect(format!("{ip}:80")).await?;
            let io = hyper_util::rt::TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
            tokio::spawn(conn);
            let mut req = hyper::Request::builder()
                .method(hyper::Method::POST)
                .uri(format!("http://{ip}:80{route}"))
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

    #[test]
    fn reads_only_a_valid_live_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("hosting/p1/live");
        std::fs::create_dir_all(&live).unwrap();
        assert!(read_live_inbound(dir.path(), "p1").is_none(), "no sidecar");
        std::fs::write(
            live.join("_mail.json"),
            r#"{"inbound":{"route":"/_mail/in","recipients":["support"]}}"#,
        )
        .unwrap();
        let cfg = read_live_inbound(dir.path(), "p1").unwrap();
        assert!(cfg.accepts("Support"));
        assert!(read_live_inbound(dir.path(), "../p1").is_none());
        std::fs::write(
            live.join("_mail.json"),
            r#"{"inbound":{"route":"x","recipients":[]}}"#,
        )
        .unwrap();
        assert!(
            read_live_inbound(dir.path(), "p1").is_none(),
            "re-validated"
        );
    }
}
