//! Bodies for edge answers: a file streamed in chunks (never held whole) under the read limits
//! ([`super::read`]), counted into the [`EdgeMeter`] as each chunk is handed to the connection.
//! Every body carries its [`BodyPermit`] until it is dropped: when the last byte is sent, or
//! when the visitor goes.

use super::EdgeInner;
use super::limits::{BodyPermit, ProjectLimits};
use super::meter::EdgeMeter;
use super::read;
use super::resolve::AnswerBody;
use crate::body::ProxyBody;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use std::fs::File;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

type Pending = Pin<Box<dyn Future<Output = std::io::Result<Bytes>> + Send + Sync>>;

/// `remaining` bytes of a file from `offset`.
struct FileBody {
    edge: Arc<EdgeInner>,
    project_id: Arc<str>,
    project: Arc<ProjectLimits>,
    file: Arc<File>,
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
        if self.pending.is_none() {
            // A file shorter than its length said fails the response (an error here) rather
            // than send fewer bytes than its Content-Length promised.
            match read::try_cached(
                &self.edge,
                &self.project,
                &self.file,
                self.offset,
                self.want(),
            ) {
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

/// Counts each data frame's bytes into the meter for `project_id` as it is polled out, and
/// holds the response's [`BodyPermit`] for as long as it lives.
struct MeteredBody<B> {
    inner: B,
    meter: EdgeMeter,
    project_id: Arc<str>,
    _permit: BodyPermit,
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
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &res
            && let Some(data) = frame.data_ref()
        {
            self.meter.add(&self.project_id, 0, data.len() as u64);
        }
        res
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The proxy body for an edge answer, metered against `project_id` and holding `permit`.
pub(crate) fn metered(
    edge: &Arc<EdgeInner>,
    body: AnswerBody,
    project_id: &Arc<str>,
    project: &Arc<ProjectLimits>,
    permit: BodyPermit,
) -> ProxyBody {
    let inner: ProxyBody = match body {
        AnswerBody::Empty => crate::body::full_body(Bytes::new()),
        AnswerBody::Text(t) => crate::body::full_body(t),
        AnswerBody::File { file, start, len } => FileBody {
            edge: edge.clone(),
            project_id: project_id.clone(),
            project: project.clone(),
            file: Arc::new(file),
            offset: start,
            remaining: len,
            pending: None,
        }
        .boxed(),
    };
    MeteredBody {
        inner,
        meter: edge.meter.clone(),
        project_id: project_id.clone(),
        _permit: permit,
    }
    .boxed()
}
