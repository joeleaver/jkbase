//! The `storage.` host's downloads, counted per project: what the object store's own bytes cost.
//! They never cross a VM's network device, so the TAP counters don't see them.
//!
//! **Shown, not enforced.** The metering loop keeps the figure apart from the bandwidth the cap is
//! held against (`UsageBucket::storage_download_bytes`), and nothing here can refuse a request.
//!
//! Counted here, not in the service: behind the loopback hop the service has handed over whatever
//! the sockets between them hold, sent or not, and it can't see who is connected. It alone knows
//! whose bytes they are, though, and says so on its answer ([`DOWNLOAD_PROJECT_HEADER`]).
//!
//! **A download by one of the platform's own VMs is left out:** it crosses that VM's TAP, which
//! counts it already. Told by the peer address of the accepted socket ([`on_vm_bridge`]), never by a
//! header. It can't be put on from elsewhere: the answers to such an address go to the bridge, so
//! nobody outside completes a handshake with it, and on the bridge the source guard holds each VM to
//! its own.

use crate::body::ProxyBody;
use crate::edge::EdgeMeter;
use crate::edge::headers_bytes;
use http_body_util::BodyExt;
use hyper::Response;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use jkbase_common::config::on_vm_bridge;
use jkbase_common::served_deployment::{Lifetime, ServedDeployments};
use std::collections::HashMap;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

/// On an answer of the object-store service: the project whose download it is. The service sets it
/// over anything already there, and it goes no further than the proxy.
pub const DOWNLOAD_PROJECT_HEADER: &str = "x-jkbase-download-project";

/// The object-store service, and the count of what it sends.
#[derive(Clone)]
pub struct StorageHost {
    /// Its local address.
    pub addr: String,
    pub downloads: StorageDownloads,
}

/// Bytes sent per project since the last [`Self::drain`]. Cheap to clone; clones share the count.
#[derive(Clone, Default)]
pub struct StorageDownloads {
    meter: EdgeMeter,
    projects: ServedDeployments,
}

impl StorageDownloads {
    pub fn new(projects: ServedDeployments) -> Self {
        Self {
            meter: EdgeMeter::default(),
            projects,
        }
    }

    /// Take every count since the last drain. Each byte is returned by exactly one drain.
    pub fn drain(&self) -> HashMap<String, u64> {
        let sent = self.meter.drain().into_iter();
        sent.map(|(project, (_, tx))| (project, tx)).collect()
    }

    /// The service's answer, to be sent to `client`: its head is counted now and its body as it goes.
    pub(crate) fn count(
        &self,
        client: IpAddr,
        mut resp: Response<ProxyBody>,
    ) -> Response<ProxyBody> {
        // Off every answer, counted or not.
        let named = resp.headers_mut().remove(DOWNLOAD_PROJECT_HEADER);
        let Some(project) = named.as_ref().and_then(|p| p.to_str().ok()) else {
            return resp;
        };
        if on_vm_bridge(client) {
            return resp;
        }
        let sent = Sent {
            meter: self.meter.clone(),
            lifetime: self.projects.lifetime(project),
            project: project.to_string(),
        };
        // "HTTP/1.1 200 OK\r\n" and the blank line.
        sent.add(19 + headers_bytes(resp.headers()));
        resp.map(|inner| CountedBody { inner, sent }.boxed())
    }
}

struct Sent {
    meter: EdgeMeter,
    project: String,
    /// A download may outlast its project; the next one of that name doesn't get the bytes.
    lifetime: Lifetime,
}

impl Sent {
    fn add(&self, bytes: u64) {
        if !self.lifetime.is_over() {
            self.meter.add(&self.project, 0, bytes);
        }
    }
}

/// Counts each piece as the connection takes it. A client that goes away takes no more: what is
/// counted and never arrived is at most what hyper and the socket had buffered. Unlike
/// `edge::body` it doesn't wait for one piece to be written before it gives out the next: that is
/// for pacing the visitor, and would slow every download.
struct CountedBody {
    inner: ProxyBody,
    sent: Sent,
}

impl Body for CountedBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            self.sent.add(data.len() as u64);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// So many more pieces of 1000 bytes.
    struct Pieces(usize);

    impl Body for Pieces {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            let left = self.0.checked_sub(1);
            self.0 = left.unwrap_or(0);
            Poll::Ready(left.map(|_| Ok(Frame::data(vec![0; 1000].into()))))
        }
    }

    const OUTSIDE: &str = "203.0.113.7";

    /// Three pieces, `app`'s if `named`. The head is 19 bytes.
    fn answer(named: bool) -> Response<ProxyBody> {
        let mut resp = Response::new(Pieces(3).boxed());
        if named {
            let its = "app".parse().unwrap();
            resp.headers_mut().insert(DOWNLOAD_PROJECT_HEADER, its);
        }
        resp
    }

    #[tokio::test]
    async fn what_was_sent_is_counted_but_not_to_our_own_vms() {
        let projects = ServedDeployments::default();
        let downloads = StorageDownloads::new(projects.clone());
        let count = |client: &str, named| {
            let resp = downloads.count(client.parse().unwrap(), answer(named));
            assert!(!resp.headers().contains_key(DOWNLOAD_PROJECT_HEADER));
            resp.into_body()
        };
        let app = |n: u64| HashMap::from([("app".to_string(), n)]);

        assert_eq!(
            count(OUTSIDE, true)
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .len(),
            3000
        );
        assert_eq!(downloads.drain(), app(3019));

        // Broken off after the first piece.
        let mut body = count(OUTSIDE, true);
        body.frame().await.unwrap().unwrap();
        drop(body);
        assert_eq!(downloads.drain(), app(1019));

        for (client, named) in [
            ("172.16.0.9", true),
            ("::ffff:172.16.0.9", true),
            (OUTSIDE, false),
        ] {
            count(client, named).collect().await.unwrap();
            assert_eq!(downloads.drain(), HashMap::new(), "{client}");
        }

        // Deleted halfway: the rest is nobody's.
        let mut body = count(OUTSIDE, true);
        projects.end("app");
        while body.frame().await.is_some() {}
        assert_eq!(downloads.drain(), app(19));
    }
}
