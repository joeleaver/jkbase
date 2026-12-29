//! Response bodies: the one boxed body type every branch returns, and the activity re-stamp that
//! keeps a long-lived streamed response from being hibernated out from under its client.

use crate::ActivityTracker;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Body, Bytes, Frame, SizeHint};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// Unified proxy response body. A branch can return either a buffered `Full` (error
/// pages, small control responses) or a STREAMED backend body (object downloads,
/// large tenant responses) without buffering it in proxy memory — the latter is what
/// keeps a multi-GB object GET from sitting wholly in RAM.
pub(crate) type ProxyBody = BoxBody<Bytes, std::io::Error>;

/// Box a buffered body into [`ProxyBody`]. `Full`'s error is `Infallible`, mapped to
/// the `io::Error` the boxed type declares (the closure is never called).
pub(crate) fn full_body(b: impl Into<Bytes>) -> ProxyBody {
    Full::new(b.into())
        .map_err(|e: std::convert::Infallible| match e {})
        .boxed()
}

/// A throttled activity-stamp closure over the shared [`ActivityTracker`] for `project_id`,
/// or `None` when no tracker is configured (integration tests). Mirrors the managed-DB reach
/// plane (`db_ingress::on_activity`): a spliced WebSocket or a long-lived streamed response
/// never re-enters [`proxy_request`] after its first request, so without a re-stamp the idle
/// loop would hibernate the VM out from under the live stream (wake-on-WS). The consumer
/// throttles to [`jkbase_wsproxy::ACTIVITY_STAMP_INTERVAL`], so the spawned map-write is cheap.
pub(crate) fn activity_stamp(
    activity: &Option<ActivityTracker>,
    project_id: &str,
) -> Option<Arc<dyn Fn() + Send + Sync>> {
    let act = activity.clone()?;
    let pid = project_id.to_string();
    Some(Arc::new(move || {
        let act = act.clone();
        let pid = pid.clone();
        tokio::spawn(async move {
            act.write().await.insert(pid, Instant::now());
        });
    }))
}

/// Wraps a STREAMED backend response body so that, once the stream OUTLIVES
/// [`jkbase_wsproxy::ACTIVITY_STAMP_INTERVAL`], each subsequent data frame re-stamps the
/// project's activity (again throttled to that interval). A long-lived streaming response
/// (Server-Sent Events, a chunked feed, a slow download) never re-enters [`proxy_request`]
/// after the opening request, so without this the idle loop would hibernate the VM out from
/// under the live stream (wake-on-WS, the SSE/streaming half).
///
/// `last` is SEEDED at construction, not left empty: the synchronous `proxy_request` stamp
/// already marks t=0, so a short/normal response — the overwhelmingly common case — completes
/// within the interval and adds NO extra stamp (no redundant spawn or tracker write on the hot
/// path). Only a stream still alive past the interval starts re-stamping. Only wraps tenant
/// responses (never infra api/storage/auth, which aren't hibernatable projects).
pub(crate) struct ActivityBody<B> {
    pub(crate) inner: B,
    pub(crate) stamp: Arc<dyn Fn() + Send + Sync>,
    /// Instant of the last stamp; seeded to construction time (≈ the `proxy_request` stamp) so
    /// the first re-stamp can only fire once the stream outlives `ACTIVITY_STAMP_INTERVAL`.
    pub(crate) last: Instant,
}

impl<B> ActivityBody<B> {
    pub(crate) fn new(inner: B, stamp: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            inner,
            stamp,
            last: Instant::now(),
        }
    }
}

impl<B> Body for ActivityBody<B>
where
    B: Body + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        // Re-stamp only on a DATA frame (a trailers-only frame carries no traffic), and only
        // once per ACTIVITY_STAMP_INTERVAL so a chatty stream doesn't spawn a write per frame.
        if let Poll::Ready(Some(Ok(ref frame))) = res
            && frame.data_ref().is_some()
            && self.last.elapsed() >= jkbase_wsproxy::ACTIVITY_STAMP_INTERVAL
        {
            self.last = Instant::now();
            (self.stamp)();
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

/// A VM's response body, which fails once `over` says that the VM is dead: the rest would never come,
/// and nothing else tells. An error, not an end: hyper then cuts the client's connection off, without the
/// last chunk or short of the `Content-Length`, so that the answer can't pass for a complete one. What
/// did arrive goes out first, and an answer that arrived whole stays whole.
pub(crate) struct UntilOver<B> {
    inner: B,
    over: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<B> UntilOver<B> {
    pub(crate) fn new(inner: B, over: CancellationToken) -> Self {
        Self {
            inner,
            over: Box::pin(over.cancelled_owned()),
        }
    }
}

impl<B> Body for UntilOver<B>
where
    B: Body<Error = std::io::Error> + Unpin,
{
    type Data = B::Data;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.inner).poll_frame(cx) {
            return Poll::Ready(frame);
        }
        self.over.as_mut().poll(cx).map(|()| {
            let why = "the VM was stopped before its answer was complete";
            Some(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                why,
            )))
        })
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
