//! Compare mode (design, "Rollout" step 1): the VM still answers every visitor; for a sample of
//! requests to a RUNNING VM, the edge works out its own answer off the response path and logs
//! and counts any difference in status, length, content hash and headers.
//!
//! What the visitor gets is never changed or delayed. The VM's body is observed by cloning each
//! frame's `Bytes` (a reference count, no copy) into a bounded channel with `try_send`: if the
//! comparison can't keep up, it is abandoned, never waited for. All hashing and file I/O happen
//! in a background task, bounded by the comparison permits (a request finding none is simply
//! not sampled), by [`MAX_HASHED`] and [`DEADLINE`], and by the same read limits as serving
//! ([`super::limits`]): its opens and reads take the project's own pool slots and disk budget.
//!
//! `ETag` and `Last-Modified` differ on purpose (the edge's come from the deployment, the VM's
//! from file times), so they aren't compared, and the edge resolves the request without its
//! validators: a VM 304 is compared as the 200 it confirms, even when the request had a range.

use super::disk::{Charge, Disk};
use super::limits::ProjectLimits;
use super::meter::EdgeStats;
use super::read::{SLOW_CHUNK, read_chunk};
use super::resolve::{AnswerBody, Declined, EdgeAnswer, Resolved, resolve};
use super::{EdgeInner, Sampled};
use crate::body::ProxyBody;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use hyper::header::{self, HeaderMap, HeaderName};
use hyper::{Response, StatusCode};
use sha2::{Digest, Sha256};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Bodies longer than this are compared by length only.
pub(crate) const MAX_HASHED: u64 = 16 * 1024 * 1024;
/// How long a comparison waits for the VM's body before giving up.
pub(crate) const DEADLINE: Duration = Duration::from_secs(120);
/// Frames buffered between the response path and the comparison.
const TAP_FRAMES: usize = 256;

/// Headers that differ by design, or that each connection writes for itself. `Content-Length` is
/// compared as a length.
const NOT_COMPARED: [HeaderName; 5] = [
    header::ETAG,
    header::LAST_MODIFIED,
    // The edge has compressed copies, the VM none.
    header::VARY,
    header::DATE,
    header::CONTENT_LENGTH,
];

enum Tap {
    Data(Bytes),
    End,
    TooLarge,
}

/// Wraps the VM's response body on its way to the visitor, handing a copy of each frame to the
/// comparison without ever waiting on it.
struct TapBody {
    inner: ProxyBody,
    tx: Option<mpsc::Sender<Tap>>,
    seen: u64,
}

impl TapBody {
    fn send(&mut self, msg: Tap) {
        if let Some(tx) = &self.tx
            && tx.try_send(msg).is_err()
        {
            // Full or gone: abandon the comparison, never the response.
            self.tx = None;
        }
    }
}

impl TapBody {
    fn finish(&mut self) {
        self.send(Tap::End);
        self.tx = None;
    }
}

impl Drop for TapBody {
    /// A body that ends empty (a 304, HEAD, a zero-length file) may never be polled at all.
    fn drop(&mut self) {
        if self.inner.is_end_stream() {
            self.finish();
        }
    }
}

impl Body for TapBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        match &res {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && self.tx.is_some()
                {
                    self.seen += data.len() as u64;
                    if self.seen > MAX_HASHED {
                        self.send(Tap::TooLarge);
                        self.tx = None;
                    } else {
                        let data = data.clone();
                        self.send(Tap::Data(data));
                    }
                }
                // hyper stops polling once a body says it has ended, so the end is seen here,
                // not as a final `None`.
                if self.inner.is_end_stream() {
                    self.finish();
                }
            }
            Poll::Ready(None) => self.finish(),
            Poll::Ready(Some(Err(_))) => self.tx = None,
            Poll::Pending => {}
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

/// One side's answer, reduced to what is compared.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    status: StatusCode,
    /// Body length, when known.
    len: Option<u64>,
    /// SHA-256 of the body, when it was observed whole and within [`MAX_HASHED`].
    hash: Option<[u8; 32]>,
    headers: HeaderMap,
}

/// Every header both answers must agree on: the server's own and the site's configured ones.
fn compared_headers(from: &HeaderMap) -> HeaderMap {
    let mut out = from.clone();
    for name in &NOT_COMPARED {
        out.remove(name);
    }
    out
}

fn content_length(h: &HeaderMap) -> Option<u64> {
    h.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

/// Hand the VM's response to the visitor unchanged, and start comparing it with the edge's
/// own answer in the background.
pub(crate) fn observe(
    edge: Arc<EdgeInner>,
    sampled: Sampled,
    resp: Response<ProxyBody>,
) -> Response<ProxyBody> {
    let (parts, body) = resp.into_parts();
    let (tx, rx) = mpsc::channel(TAP_FRAMES);
    let vm_head = (parts.status, parts.headers.clone());
    tokio::spawn(run(edge, sampled, vm_head, rx));
    let tapped = TapBody {
        inner: body,
        tx: Some(tx),
        seen: 0,
    };
    Response::from_parts(parts, tapped.boxed())
}

async fn run(
    edge: Arc<EdgeInner>,
    sampled: Sampled,
    (vm_status, vm_headers): (StatusCode, HeaderMap),
    rx: mpsc::Receiver<Tap>,
) {
    let Sampled {
        project_id,
        served,
        request,
        _permit,
    } = sampled;
    let head = request.head;
    // The edge's side runs concurrently with the VM's body, under the same read limits as
    // serving: a queue slot of the project's own on the edge's pool, and its disk budget.
    let edge_side = {
        let edge = edge.clone();
        let (project_id, served) = (project_id.clone(), served.clone());
        let request = request.for_comparison(vm_status == StatusCode::NOT_MODIFIED);
        tokio::spawn(tokio::time::timeout(DEADLINE, async move {
            let project = edge.limits.project(&project_id);
            let slot = project.try_read().ok_or(Skipped::Busy)?;
            let job = {
                let (edge, project_id) = (edge.clone(), project_id.clone());
                move |d: &Disk| {
                    resolve(
                        edge.hosting.fd(d),
                        &edge.sources(),
                        &project_id,
                        &served,
                        &request,
                    )
                }
            };
            let resolved = (edge.pool)
                .run(&project_id, slot, Charge::Metadata, job)
                .await
                .ok_or(Skipped::Incomplete)?;
            match resolved {
                Resolved::Vm(why) => {
                    debug!(target: "static_edge", project = %project_id, ?why, "edge declines");
                    Err(Skipped::Declined(why))
                }
                Resolved::Answer(answer) => {
                    let pid: Arc<str> = Arc::from(project_id.as_str());
                    Ok(digest(&edge, &pid, &project, answer).await)
                }
            }
        }))
    };
    let vm_body = tokio::time::timeout(DEADLINE, drain(rx))
        .await
        .ok()
        .flatten();
    let stats = &edge.stats;
    let ours = match edge_side.await {
        Ok(Ok(Ok(ours))) => ours,
        Ok(Ok(Err(Skipped::Declined(why)))) => return stats.declined.bump(why),
        Ok(Ok(Err(Skipped::Busy))) => return EdgeStats::bump(&stats.busy),
        _ => return EdgeStats::bump(&stats.incomplete),
    };
    let vm = match (head, vm_body) {
        (true, _) => Observed {
            status: vm_status,
            len: content_length(&vm_headers),
            hash: None,
            headers: compared_headers(&vm_headers),
        },
        (false, Some((len, hash))) => Observed {
            status: vm_status,
            len: Some(len),
            hash,
            headers: compared_headers(&vm_headers),
        },
        (false, None) => return EdgeStats::bump(&stats.incomplete),
    };
    let differs = differences(&vm, &ours);
    if differs.is_empty() {
        EdgeStats::bump(&stats.matched);
    } else {
        EdgeStats::bump(&stats.mismatched);
        let path: String = request.path.chars().take(256).collect();
        warn!(
            target: "static_edge",
            project = %project_id,
            deployment = %served.deployment_id,
            version = served.version,
            %path,
            vm_status = vm.status.as_u16(),
            edge_status = ours.status.as_u16(),
            differs = ?differs,
            "static edge answer differs from the VM's"
        );
    }
}

/// The VM body's length and hash: `None` if it wasn't observed whole; a `None` hash past
/// [`MAX_HASHED`].
async fn drain(mut rx: mpsc::Receiver<Tap>) -> Option<(u64, Option<[u8; 32]>)> {
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    loop {
        match rx.recv().await? {
            Tap::Data(b) => {
                len += b.len() as u64;
                hasher.update(&b);
            }
            Tap::End => return Some((len, Some(hasher.finalize().into()))),
            // Length unknown past the cap; the Content-Length header isn't reliable for a
            // streamed body, so there's nothing left to compare it with.
            Tap::TooLarge => return None,
        }
    }
}

/// Why the edge's side of a comparison has nothing to compare.
enum Skipped {
    /// The edge would leave the request to the VM.
    Declined(Declined),
    /// The project's pool queue was full.
    Busy,
    /// The resolution didn't finish.
    Incomplete,
}

/// The edge answer reduced to what is compared (file read and hashed within [`MAX_HASHED`],
/// chunk by chunk under the project's read limits).
async fn digest(
    edge: &Arc<EdgeInner>,
    project_id: &Arc<str>,
    project: &Arc<ProjectLimits>,
    answer: EdgeAnswer,
) -> Observed {
    let len = answer.body.len();
    let hash = match answer.body {
        AnswerBody::Empty => Some(Sha256::digest(b"").into()),
        AnswerBody::Text(t) => Some(Sha256::digest(t.as_bytes()).into()),
        AnswerBody::File { file, start, len } if len <= MAX_HASHED => {
            let file = Arc::new(file);
            let mut hasher = Sha256::new();
            let mut done = 0u64;
            let mut whole = true;
            while done < len {
                let want = (len - done).min(SLOW_CHUNK as u64) as usize;
                match read_chunk(edge, project_id, project, &file, start + done, want).await {
                    Ok(mut b) => {
                        b.truncate((len - done) as usize);
                        done += b.len() as u64;
                        hasher.update(&b);
                    }
                    Err(_) => {
                        whole = false;
                        break;
                    }
                }
            }
            whole.then(|| hasher.finalize().into())
        }
        AnswerBody::File { .. } => None,
    };
    Observed {
        status: answer.status,
        len: content_length(&answer.headers).or(Some(len)),
        hash,
        headers: compared_headers(&answer.headers),
    }
}

/// Most differing headers one log line names.
const MAX_NAMED: usize = 8;

/// The fields in which the two answers differ. A VM 304 confirms a 200 the edge would send, and
/// repeats all its headers: then only the status and the headers are compared.
///
/// A site names its own headers, so only the first [`MAX_NAMED`] are named: a VM that withholds
/// them all can't fill the log.
fn differences(vm: &Observed, edge: &Observed) -> Vec<String> {
    let mut out = Vec::new();
    let mut differs = |field: &str| out.push(field.to_string());
    let confirmed = vm.status == StatusCode::NOT_MODIFIED;
    let expected = if confirmed { StatusCode::OK } else { vm.status };
    if edge.status != expected {
        differs("status");
    }
    if !confirmed {
        if let (Some(a), Some(b)) = (vm.len, edge.len)
            && a != b
        {
            differs("length");
        }
        if let (Some(a), Some(b)) = (vm.hash, edge.hash)
            && a != b
        {
            differs("content");
        }
    }
    let mut names = (edge.headers.keys()).filter(|n| vm.headers.get(*n) != edge.headers.get(*n));
    for name in names.by_ref().take(MAX_NAMED) {
        differs(name.as_str());
    }
    let more = names.count();
    if more > 0 {
        differs(&format!("{more} more headers"));
    }
    // Not by name: only a VM can put one here, and these go to the log.
    if vm.headers.keys().any(|n| !edge.headers.contains_key(n)) {
        differs("a header only the VM sends");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    fn observed(status: u16, body: &[u8], content_type: &str) -> Observed {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type).unwrap(),
        );
        Observed {
            status: StatusCode::from_u16(status).unwrap(),
            len: Some(body.len() as u64),
            hash: Some(Sha256::digest(body).into()),
            headers,
        }
    }

    /// A VM body of fixed frames, ready at once.
    struct Frames(std::collections::VecDeque<Bytes>);

    impl Body for Frames {
        type Data = Bytes;
        type Error = std::io::Error;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
            Poll::Ready(self.0.pop_front().map(|b| Ok(Frame::data(b))))
        }
        fn is_end_stream(&self) -> bool {
            self.0.is_empty()
        }
    }

    /// Run `frames` through a tap the comparison reads only afterwards: what the visitor got,
    /// and what the comparison made of it.
    async fn tapped(frames: Vec<Bytes>) -> (Vec<u8>, Option<(u64, Option<[u8; 32]>)>) {
        let (tx, rx) = mpsc::channel(TAP_FRAMES);
        let tap = TapBody {
            inner: Frames(frames.into()).boxed(),
            tx: Some(tx),
            seen: 0,
        };
        let visitor = tap.collect().await.unwrap().to_bytes().to_vec();
        (visitor, drain(rx).await)
    }

    #[tokio::test]
    async fn a_body_past_the_cap_is_dropped_from_the_comparison_never_cut_short() {
        let chunk = Bytes::from(vec![7u8; 1024 * 1024]);
        let n = (MAX_HASHED / chunk.len() as u64) as usize + 1;
        let (visitor, seen) = tapped(vec![chunk; n]).await;
        assert_eq!(
            visitor.len(),
            n * 1024 * 1024,
            "the visitor gets every byte"
        );
        assert_eq!(seen, None, "too large to compare: counted as incomplete");

        // Exactly at the cap is still hashed.
        let (_, seen) = tapped(vec![Bytes::from(vec![1u8; MAX_HASHED as usize])]).await;
        assert_eq!(
            seen.map(|(len, h)| (len, h.is_some())),
            Some((MAX_HASHED, true))
        );
    }

    #[tokio::test]
    async fn a_tap_that_overflows_abandons_the_comparison_not_the_response() {
        let frames: Vec<Bytes> = (0..TAP_FRAMES + 10)
            .map(|i| Bytes::from(vec![i as u8; 3]))
            .collect();
        let (visitor, seen) = tapped(frames).await;
        assert_eq!(visitor.len(), (TAP_FRAMES + 10) * 3);
        assert_eq!(seen, None, "a dropped frame never yields a hash");

        // Within the buffer, the whole body is seen and hashed.
        let (visitor, seen) =
            tapped(vec![Bytes::from_static(b"ab"), Bytes::from_static(b"c")]).await;
        assert_eq!(visitor, b"abc");
        assert_eq!(seen, Some((3, Some(Sha256::digest(b"abc").into()))));
    }

    #[test]
    fn differences_name_each_field() {
        let vm = observed(200, b"abc", "text/html");
        assert!(differences(&vm, &observed(200, b"abc", "text/html")).is_empty());
        assert_eq!(
            differences(&vm, &observed(200, b"abd", "text/html")),
            vec!["content"]
        );
        assert_eq!(
            differences(&vm, &observed(404, b"abcd", "text/plain")),
            vec!["status", "length", "content", "content-type"]
        );
        // A body the edge couldn't hash is compared by length alone.
        let mut big = observed(200, b"abc", "text/html");
        big.hash = None;
        assert!(differences(&vm, &big).is_empty());
    }

    #[test]
    fn a_vm_304_confirms_the_edges_200() {
        let mut vm = observed(304, b"", "text/html");
        vm.len = Some(0);
        assert!(differences(&vm, &observed(200, b"page", "text/html")).is_empty());
        assert_eq!(
            differences(&vm, &observed(404, b"", "text/html")),
            vec!["status"]
        );
    }

    /// The site's own headers are compared too, on a 200 and on a 304; the validators aren't.
    #[test]
    fn a_missing_or_different_configured_header_is_a_difference() {
        let coop = "cross-origin-opener-policy";
        let with = |status, value: Option<&'static str>| {
            let mut o = observed(status, b"page", "text/html");
            if let Some(v) = value {
                o.headers.insert(coop, HeaderValue::from_static(v));
            }
            o
        };
        let edge = with(200, Some("same-origin"));
        for status in [200, 304] {
            assert!(differences(&with(status, Some("same-origin")), &edge).is_empty());
            assert_eq!(differences(&with(status, None), &edge), [coop]);
            assert_eq!(
                differences(&with(status, Some("unsafe-none")), &edge),
                [coop]
            );
            assert_eq!(
                differences(&with(status, Some("same-origin")), &with(200, None)),
                ["a header only the VM sends"]
            );
        }
        let mut many = with(200, None);
        for i in 0..64 {
            let name: header::HeaderName = format!("x-{i}").parse().unwrap();
            many.headers.insert(name, HeaderValue::from_static("1"));
        }
        let named = differences(&with(200, None), &many);
        assert_eq!(named.len(), MAX_NAMED + 1);
        assert_eq!(named[MAX_NAMED], "56 more headers");
        let mut h = HeaderMap::new();
        for name in ["etag", "last-modified", "date", "content-length", coop] {
            h.insert(name, HeaderValue::from_static("1"));
        }
        let kept = compared_headers(&h);
        assert_eq!(kept.keys().collect::<Vec<_>>(), [coop]);
    }
}
