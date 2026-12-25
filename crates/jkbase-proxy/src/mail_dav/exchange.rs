//! One request and its answer over a connection of their own to the VM. Neither side is trusted to
//! go on: silence, a limit, or a cut ends it, whoever is waiting.

use super::{DavLimits, headers};
use crate::body::{ProxyBody, full_body};
use crate::mail_ports::proxy_v2;
use crate::mail_ports::sessions::MailSession;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::client::conn::http1;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

/// Between attempts at a VM whose mail server isn't listening yet.
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// The answer's headers at most, and what is read ahead of its body.
const READ_AHEAD: usize = 64 * 1024;
const FRAMES_WAITING: usize = 2;

pub(super) async fn connect(vm: SocketAddr, limits: &DavLimits) -> Result<TcpStream, &'static str> {
    let until = Instant::now() + limits.connect;
    let connected = timeout_at(until, async {
        loop {
            match TcpStream::connect(vm).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => sleep(CONNECT_RETRY).await,
                other => return other,
            }
        }
    });
    let stream = connected
        .await
        .map_err(|_| "the mail VM took too long to answer")?
        .map_err(|_| "the mail VM can't be reached")?;
    let socket = socket2::SockRef::from(&stream);
    // A password may still wait in the kernel for a VM that is gone while another gets its address:
    // what isn't acknowledged is forgotten soon, and with the connection at once.
    let forgetful = socket
        .set_linger(Some(Duration::ZERO))
        .and_then(|()| socket.set_tcp_user_timeout(Some(limits.connect)))
        .and_then(|()| stream.set_nodelay(true));
    forgetful.map_err(|_| "the mail VM's connection can't be set up")?;
    Ok(stream)
}

/// The connection's task ends with the exchange, however that ends.
struct Ends(tokio::task::JoinHandle<()>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Exchange {
    pub(super) client: IpAddr,
    /// The name the client asked, and gets answers for.
    pub(super) host: String,
    pub(super) limits: DavLimits,
    pub(super) slot: Arc<MailSession>,
}

impl Exchange {
    /// Ask the VM. `answered` learns the status before the client does; `held` is kept until the
    /// last byte is out.
    pub(super) async fn run<H: Send + 'static>(
        self,
        mut vm: TcpStream,
        req: Request<Incoming>,
        answered: impl AsyncFnOnce(StatusCode),
        held: H,
    ) -> Result<Response<ProxyBody>, (StatusCode, &'static str)> {
        let whole = Instant::now() + self.limits.whole;
        let bad = |why| (StatusCode::BAD_GATEWAY, why);
        let head = headers::to_vm(req.headers(), &self.host)
            .map_err(|status| (status, "names another place"))?;
        let pulse = Arc::new(Pulse(Mutex::new(Instant::now())));
        let too_big = Arc::new(AtomicBool::new(false));
        let (parts, body) = req.into_parts();
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let mut out = Request::builder()
            .method(parts.method.clone())
            .uri(path)
            .body(Upload {
                inner: body,
                left: self.limits.body,
                pulse: pulse.clone(),
                too_big: too_big.clone(),
            })
            .map_err(|_| (StatusCode::BAD_REQUEST, "not a request"))?;
        *out.headers_mut() = head;

        let exchange = async {
            let server = vm.peer_addr().map_err(|_| "the mail VM closed")?;
            // The client's port isn't known here, and nobody asks for it.
            let client = SocketAddr::new(self.client, 0);
            let header = proxy_v2::header(client, server, ("unknown", "unknown"));
            tokio::io::AsyncWriteExt::write_all(&mut vm, &header)
                .await
                .map_err(|_| "the mail VM closed")?;
            let (mut sender, conn) = http1::Builder::new()
                .max_buf_size(READ_AHEAD)
                .handshake(TokioIo::new(vm))
                .await
                .map_err(|_| "the mail VM closed")?;
            let ends = Ends(tokio::spawn(async move {
                let _ = conn.await;
            }));
            let answer = sender.send_request(out).await;
            Ok((answer.map_err(|_| "the exchange broke off")?, ends))
        };
        let (answer, ends) = tokio::select! {
            biased;
            _ = self.slot.cut.cancelled() => {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "cut"));
            }
            r = exchange => match r {
                Ok(ok) => ok,
                Err(_) if too_big.load(Ordering::SeqCst) => {
                    return Err((StatusCode::PAYLOAD_TOO_LARGE, "too large"));
                }
                Err(why) => return Err(bad(why)),
            },
            _ = pulse.silent_for(self.limits.silence) => {
                return Err((StatusCode::GATEWAY_TIMEOUT, "silence"));
            }
            _ = sleep_until(whole) => return Err((StatusCode::GATEWAY_TIMEOUT, "took too long")),
        };

        let status = answer.status();
        answered(status).await;
        let headers =
            headers::to_client(status, answer.headers(), &parts.method, &self.host).map_err(bad)?;
        let body = answer.into_body();
        let body = if body.is_end_stream() {
            full_body(Bytes::new())
        } else {
            let (to_client, frames) = mpsc::channel(FRAMES_WAITING);
            let done = Arc::new(AtomicBool::new(false));
            let download = Download {
                left: body.size_hint().exact(),
                frames,
                done: done.clone(),
            };
            tokio::spawn(async move {
                let _held = (held, ends);
                self.pass_on(body, to_client, &done, whole).await;
            });
            download.boxed()
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response)
    }

    /// The body, in a task of its own: the client's connection asks for more only when the client
    /// has taken what it has, and one that doesn't must not keep the VM.
    async fn pass_on(
        &self,
        mut from: Incoming,
        to: mpsc::Sender<Bytes>,
        done: &AtomicBool,
        whole: Instant,
    ) {
        let pass = async {
            loop {
                let step = Instant::now() + self.limits.silence;
                let data = match timeout_at(step, from.frame()).await {
                    Ok(Some(Ok(frame))) => frame.into_data(),
                    Ok(None) => return done.store(true, Ordering::SeqCst),
                    Ok(Some(Err(_))) | Err(_) => return,
                };
                // Trailers are headers nobody has looked at.
                let Ok(data) = data else { continue };
                let step = Instant::now() + self.limits.silence;
                if !matches!(timeout_at(step, to.send(data)).await, Ok(Ok(()))) {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.slot.cut.cancelled() => {}
            _ = to.closed() => {}
            _ = sleep_until(whole) => {}
            _ = pass => {}
        }
    }
}

/// When a byte of the request last moved.
struct Pulse(Mutex<Instant>);

impl Pulse {
    fn beat(&self) {
        *self.0.lock().unwrap() = Instant::now();
    }

    async fn silent_for(&self, most: Duration) {
        loop {
            let until = *self.0.lock().unwrap() + most;
            if until <= Instant::now() {
                return;
            }
            sleep_until(until).await;
        }
    }
}

/// The client's body, up to the limit.
struct Upload {
    inner: Incoming,
    left: u64,
    pulse: Arc<Pulse>,
    too_big: Arc<AtomicBool>,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        loop {
            let frame = match ready!(Pin::new(&mut self.inner).poll_frame(cx)) {
                None => return Poll::Ready(None),
                Some(Err(e)) => return Poll::Ready(Some(Err(Error::other(e)))),
                Some(Ok(frame)) => frame,
            };
            let Ok(data) = frame.into_data() else {
                continue; // trailers
            };
            self.pulse.beat();
            let Some(left) = self.left.checked_sub(data.len() as u64) else {
                self.too_big.store(true, Ordering::SeqCst);
                return Poll::Ready(Some(Err(Error::other("too large"))));
            };
            self.left = left;
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The VM's body as [`Exchange::pass_on`] hands it over. One that ends before `done` was cut short,
/// and the client is told so.
struct Download {
    frames: mpsc::Receiver<Bytes>,
    done: Arc<AtomicBool>,
    left: Option<u64>,
}

impl Body for Download {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        Poll::Ready(match ready!(self.frames.poll_recv(cx)) {
            Some(data) => {
                self.left = self.left.map(|left| left.saturating_sub(data.len() as u64));
                Some(Ok(Frame::data(data)))
            }
            None if self.done.load(Ordering::SeqCst) => None,
            None => Some(Err(Error::other("cut short"))),
        })
    }

    fn is_end_stream(&self) -> bool {
        self.left == Some(0)
    }

    fn size_hint(&self) -> SizeHint {
        self.left
            .map_or_else(SizeHint::default, SizeHint::with_exact)
    }
}
