//! Bodies for edge answers: a file streamed in chunks (never held whole) under the read limits
//! ([`super::read`]), counted into the [`EdgeMeter`] as each chunk is handed to the connection.
//! Every body carries its [`BodyPermit`] until its last byte is sent, or the visitor goes; and it
//! reads the next chunk only once the one before is sent, so it never holds more than one.
//! "Sent" is handed to the kernel, or over TLS to rustls, which buffers up to 64 KiB of its own
//! (as it does for a VM's answers).

use super::EdgeInner;
use super::disk::TenantFile;
use super::limits::{BodyPermit, ProjectLimits};
use super::meter::EdgeMeter;
use super::read;
use super::resolve::AnswerBody;
use super::visitor::Sending;
use crate::body::ProxyBody;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use jkbase_common::served_deployment::Lifetime;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use tokio::sync::oneshot;

type Pending = Pin<Box<dyn Future<Output = std::io::Result<Bytes>> + Send + Sync>>;

/// `remaining` bytes of a file from `offset`.
struct FileBody {
    edge: Arc<EdgeInner>,
    project_id: Arc<str>,
    lifetime: Lifetime,
    project: Arc<ProjectLimits>,
    file: Arc<TenantFile>,
    offset: u64,
    remaining: u64,
    /// A read from disk in progress.
    pending: Option<Pending>,
}

impl FileBody {
    fn want(&self) -> usize {
        self.remaining.min(read::SLOW_CHUNK as u64) as usize
    }

    fn take(&mut self, mut chunk: Bytes) -> Frame<Bytes> {
        // Never more than the Content-Length promised, even if the file grew.
        if chunk.len() as u64 > self.remaining {
            chunk.truncate(self.remaining as usize);
        }
        self.offset += chunk.len() as u64;
        self.remaining -= chunk.len() as u64;
        Frame::data(chunk)
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        // Its VMs are put to sleep, and this moves its bytes just the same.
        if self.edge.is_over_quota(&self.project_id) {
            return Poll::Ready(Some(Err(std::io::Error::other(
                "the project went over its bandwidth limit",
            ))));
        }
        if self.lifetime.is_over() {
            return Poll::Ready(Some(Err(std::io::Error::other("the project was deleted"))));
        }
        if self.pending.is_none() {
            // A file shorter than its length said fails the response (an error here) rather
            // than send fewer bytes than its Content-Length promised.
            match read::try_cached(&self.project, &self.file, self.offset, self.want()) {
                Ok(Some(chunk)) => return Poll::Ready(Some(Ok(self.take(chunk)))),
                Ok(None) => {}
                Err(e) => return Poll::Ready(Some(Err(e))),
            }
            let this = &*self;
            let fut = read::read_from_disk(
                this.edge.clone(),
                this.project_id.clone(),
                this.project.clone(),
                this.file.clone(),
                this.offset,
                this.want(),
            );
            self.pending = Some(Box::pin(fut));
        }
        let res = ready!(self.pending.as_mut().expect("set above").as_mut().poll(cx));
        self.pending = None;
        Poll::Ready(Some(res.map(|chunk| self.take(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// What a response holds until it is sent: its body and each chunk has a share, as the server
/// drops a body once it has the last chunk, long before a slow visitor has taken that.
///
/// Dropped in this order. Whoever takes the permit's place away cuts the visitor's connection
/// ([`super::visitor::Visitor::cut`]), and the end of `_sending` takes a cut back that came too
/// late. With the permit still there after that, a cut would stay and hit the next answer.
struct Hold {
    _permit: Box<dyn Send + Sync>,
    _sending: Option<Sending>,
}

/// A chunk on its way to the visitor.
struct Chunk {
    data: Bytes,
    _hold: Arc<Hold>,
    /// Dropped with the chunk, which tells the body.
    _unsent: oneshot::Sender<()>,
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Counts each data frame's bytes into the meter for `project_id` as it is polled out, gives
/// out one at a time, and holds the response's [`Hold`].
struct MeteredBody<B> {
    inner: B,
    meter: EdgeMeter,
    project_id: Arc<str>,
    hold: Arc<Hold>,
    /// The last chunk given out, until it is sent.
    unsent: Option<oneshot::Receiver<()>>,
}

impl<B> Body for MeteredBody<B>
where
    B: Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        if let Some(unsent) = &mut self.unsent {
            let _ = ready!(Pin::new(unsent).poll(cx));
            self.unsent = None;
        }
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        Poll::Ready(frame.map(|frame| {
            Ok(frame?.map_data(|data| {
                self.meter.add(&self.project_id, 0, data.len() as u64);
                let (tx, rx) = oneshot::channel();
                self.unsent = Some(rx);
                Bytes::from_owner(Chunk {
                    data,
                    _hold: self.hold.clone(),
                    _unsent: tx,
                })
            }))
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The proxy body for an edge answer, metered against `project_id` and holding `permit` (and
/// the visitor's connection to its pace).
pub(crate) fn metered(
    edge: &Arc<EdgeInner>,
    body: AnswerBody,
    project_id: &Arc<str>,
    lifetime: Lifetime,
    project: &Arc<ProjectLimits>,
    permit: BodyPermit,
    sending: Option<Sending>,
) -> ProxyBody {
    let inner = match body {
        AnswerBody::Empty => crate::body::full_body(Bytes::new()),
        AnswerBody::Text(t) => crate::body::full_body(t),
        AnswerBody::File { file, start, len } => FileBody {
            edge: edge.clone(),
            project_id: project_id.clone(),
            lifetime,
            project: project.clone(),
            file: Arc::new(file),
            offset: start,
            remaining: len,
            pending: None,
        }
        .boxed(),
    };
    counted(inner, edge.meter.clone(), project_id, permit, sending)
}

/// `inner`, counted into `meter` and holding `permit` and the visitor's pace, whoever made it.
pub(crate) fn counted(
    inner: ProxyBody,
    meter: EdgeMeter,
    project_id: &Arc<str>,
    permit: impl Send + Sync + 'static,
    sending: Option<Sending>,
) -> ProxyBody {
    MeteredBody {
        inner,
        meter,
        project_id: project_id.clone(),
        hold: Arc::new(Hold {
            _permit: Box::new(permit),
            _sending: sending,
        }),
        unsent: None,
    }
    .boxed()
}
