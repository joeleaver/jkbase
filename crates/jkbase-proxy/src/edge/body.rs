//! Bodies for edge answers: a file streamed in chunks (never held whole), counted into the
//! [`EdgeMeter`] as each chunk is handed to the connection.

use super::meter::EdgeMeter;
use super::resolve::AnswerBody;
use crate::body::ProxyBody;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, ReadBuf};

/// Largest chunk read from a file at once.
const CHUNK: usize = 64 * 1024;

/// `remaining` bytes of a file, from its current position.
struct FileBody {
    file: tokio::fs::File,
    remaining: u64,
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
        let want = self.remaining.min(CHUNK as u64) as usize;
        let mut buf = vec![0u8; want];
        let mut read = ReadBuf::new(&mut buf);
        ready!(Pin::new(&mut self.file).poll_read(cx, &mut read))?;
        let n = read.filled().len();
        if n == 0 {
            // Shorter than its length said: fail the response rather than send fewer bytes
            // than its Content-Length promised.
            return Poll::Ready(Some(Err(std::io::ErrorKind::UnexpectedEof.into())));
        }
        self.remaining -= n as u64;
        buf.truncate(n);
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(buf)))))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// Counts each data frame's bytes into the meter for `project_id` as it is polled out.
struct MeteredBody<B> {
    inner: B,
    meter: EdgeMeter,
    project_id: String,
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

/// The proxy body for an edge answer, metered against `project_id`. A file body is positioned
/// at its range start first.
pub(crate) async fn metered(
    body: AnswerBody,
    meter: &EdgeMeter,
    project_id: &str,
) -> std::io::Result<ProxyBody> {
    let inner: ProxyBody = match body {
        AnswerBody::Empty => crate::body::full_body(Bytes::new()),
        AnswerBody::Text(t) => crate::body::full_body(t),
        AnswerBody::File { file, start, len } => {
            use tokio::io::AsyncSeekExt;
            let mut file = tokio::fs::File::from_std(file);
            file.seek(std::io::SeekFrom::Start(start)).await?;
            FileBody {
                file,
                remaining: len,
            }
            .boxed()
        }
    };
    Ok(MeteredBody {
        inner,
        meter: meter.clone(),
        project_id: project_id.to_string(),
    }
    .boxed())
}
