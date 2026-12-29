//! The public files address (docs/static-edge-cdn-design.md, Part B):
//! `https://<project>.files.{domain}/<bucket>/<key>`, read by the host straight from the object
//! store. No VM is woken for it and no idle clock is stamped.
//!
//! Every project and every visitor is hostile, and handing out a file that isn't public is the
//! worst outcome here:
//! - The access map in force is asked on EVERY request, before anything is looked up, and again
//!   after ([`PublicFiles::open`]). Whatever isn't a public file gets one and the same 404:
//!   private, signed, on the slow tier, missing, or a project that doesn't exist.
//! - The path is parsed once ([`path`]), and that one key is both what the map judges and what the
//!   store looks up.
//! - The answer is the version that was looked up, by its pinned bytes ([`PublicFile`]), and a
//!   running download asks the map again every few seconds ([`body`]).
//! - The files are strangers' content on the platform's domain: every answer is sandboxed, and
//!   there are no cookies and no credentials here to steal.
//!
//! The limits are the static edge's own machinery in an instance apart ([`crate::edge::limits`]):
//! body permits, disk budget, round-robin pool, slow visitors, byte count. With them comes a limit
//! on requests ([`rate`]). There is no VM to fall back on, so past a limit a visitor is told when
//! to come back.

mod body;
mod path;
mod rate;
mod response;
#[cfg(test)]
mod tests;

use crate::body::ProxyBody;
use crate::edge::body::counted;
use crate::edge::disk::{TenantFile, accounting_available};
use crate::edge::limits::{BodyPermit, ProjectLimits, ReadLimits};
use crate::edge::pool::ReadPool;
use crate::edge::visitor::{Pace, Visitor};
use crate::edge::{EdgeMeter, ReadLimitsConfig, headers_bytes, request_head_bytes};
use body::FileBody;
use hyper::{Method, Request, Response, StatusCode};
use jkbase_common::served_deployment::{Lifetime, ServedDeployments};
use rate::Requests;
use response::{Answer, refuse, refuse_for_now};
use std::any::Any;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tracing::error;

/// One version of a public object. Its bytes stay until this is dropped, whatever becomes of the
/// key.
pub struct PublicFile {
    pub size: u64,
    /// As the store has it: no quotes.
    pub etag: String,
    pub content_type: String,
    pub cache_control: Option<String>,
    /// Unix seconds.
    pub last_modified: u64,
    /// The files on this host that hold it, in order, and how long each is.
    pub parts: Vec<(PathBuf, u64)>,
    /// Keeps `parts` from being deleted.
    pub pin: Box<dyn Any + Send + Sync>,
}

/// What a lookup found. Only a [`Found::File`] is told apart by the visitor.
pub enum Found {
    File(PublicFile),
    /// The project is there; this isn't a public file of its.
    Nothing,
    NoProject,
}

/// The object store behind the address (the server's). An error means "can't tell", and nothing is
/// served.
#[async_trait::async_trait]
pub trait PublicFiles: Send + Sync {
    /// The file at `key` of `bucket`, if the project's access map in force calls it public.
    async fn open(&self, project: &str, bucket: &str, key: &str) -> anyhow::Result<Found>;
    /// Whether the map still calls it public.
    async fn is_public(&self, project: &str, bucket: &str, key: &str) -> anyhow::Result<bool>;
}

#[derive(Clone)]
pub struct FilesConfig {
    pub platform_domain: String,
    pub limits: ReadLimitsConfig,
    /// Requests per second a project gets, refused ones included, and how many at once after a
    /// quiet spell.
    pub requests_per_sec: u32,
    pub request_burst: u32,
    /// Lookups of one project in the store at once. They run on the runtime's blocking pool, which
    /// everybody shares.
    pub lookups_per_project: usize,
    /// Longest a request waits for its lookup and the first file.
    pub lookup_wait: Duration,
    /// How often a running download asks whether its file is still public.
    pub recheck: Duration,
}

impl FilesConfig {
    pub fn new(platform_domain: &str) -> Self {
        Self {
            platform_domain: platform_domain.to_string(),
            limits: ReadLimitsConfig {
                // Twice the edge's: an installer takes dozens of files at once, and there is no VM
                // to take the ones past the limit.
                bodies_per_project: 1024,
                ..ReadLimitsConfig::default()
            },
            requests_per_sec: 500,
            request_burst: 5000,
            lookups_per_project: 32,
            lookup_wait: Duration::from_secs(10),
            recheck: Duration::from_secs(5),
        }
    }
}

/// Counters since the last [`FilesAddress::drain_stats`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FilesStats {
    /// Files sent, or answered with a 304 or 416.
    pub served: u64,
    /// Refused at a limit: requests, bodies or the wait for the disk.
    pub limited: u64,
    /// The store or the disk failed.
    pub failed: u64,
    /// Connections closed: the visitor took a file too slowly.
    pub too_slow: u64,
}

#[derive(Default)]
struct Counters {
    served: AtomicU64,
    limited: AtomicU64,
    failed: AtomicU64,
    too_slow: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// The address, shared by the proxy and the metering loop.
#[derive(Clone)]
pub struct FilesAddress {
    inner: Arc<Inner>,
}

struct Inner {
    /// `.files.{domain}`
    suffix: String,
    cfg: FilesConfig,
    store: Arc<dyn PublicFiles>,
    /// For the projects' lifetimes, which a delete ends whether or not the static edge is on.
    served: ServedDeployments,
    limits: ReadLimits,
    pool: Arc<ReadPool>,
    requests: Requests,
    meter: EdgeMeter,
    /// Projects over their bandwidth cap.
    over_quota: RwLock<HashSet<String>>,
    counters: Counters,
}

impl Pace for Inner {
    fn limits(&self) -> &ReadLimitsConfig {
        self.limits.config()
    }

    fn too_slow(&self) {
        bump(&self.counters.too_slow);
    }
}

/// What a download is of, and what ends it.
struct Subject {
    project: Arc<str>,
    bucket: String,
    key: String,
    lifetime: Lifetime,
}

impl FilesAddress {
    pub fn new(
        cfg: FilesConfig,
        store: Arc<dyn PublicFiles>,
        served: ServedDeployments,
    ) -> std::io::Result<Self> {
        let budget = cfg.limits.project_read_bps > 0 || cfg.limits.project_read_iops > 0;
        if budget && !accounting_available() {
            // As the edge: every measurement would read 0 and the budget would charge nothing.
            return Err(std::io::Error::other(
                "the files address's read budget needs per-task I/O accounting \
                 (CONFIG_TASK_IO_ACCOUNTING, /proc/self/io)",
            ));
        }
        Ok(Self {
            inner: Arc::new(Inner {
                suffix: format!(".{}.{}", crate::tls::FILES_LABEL, cfg.platform_domain),
                store,
                served,
                pool: Arc::new(ReadPool::new(cfg.limits.threads)?),
                limits: ReadLimits::new(cfg.limits.clone()),
                requests: Requests::new(
                    cfg.requests_per_sec,
                    cfg.request_burst,
                    cfg.lookups_per_project,
                ),
                meter: EdgeMeter::default(),
                over_quota: RwLock::default(),
                counters: Counters::default(),
                cfg,
            }),
        })
    }

    pub fn meter(&self) -> &EdgeMeter {
        &self.inner.meter
    }

    pub fn drain_stats(&self) -> FilesStats {
        let take = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
        let c = &self.inner.counters;
        FilesStats {
            served: take(&c.served),
            limited: take(&c.limited),
            failed: take(&c.failed),
            too_slow: take(&c.too_slow),
        }
    }

    pub fn is_over_quota(&self, project_id: &str) -> bool {
        self.inner.is_over_quota(project_id)
    }

    /// Tell the address whether `project_id` is over its bandwidth cap. While it is, all its
    /// requests get 402, and downloads already running end.
    pub fn set_over_quota(&self, project_id: &str, over: bool) {
        if self.is_over_quota(project_id) == over {
            return;
        }
        let mut set = (self.inner.over_quota.write()).unwrap_or_else(PoisonError::into_inner);
        if over {
            set.insert(project_id.to_string());
        } else {
            set.remove(project_id);
        }
    }

    pub(crate) fn pace(&self) -> Arc<dyn Pace> {
        self.inner.clone()
    }

    /// Whether `hostname` (normalized) is below `files.{domain}`: nobody else's, project or not.
    pub(crate) fn owns(&self, hostname: &str) -> bool {
        hostname.ends_with(&self.inner.suffix)
    }

    pub(crate) async fn answer<B>(&self, hostname: &str, req: &Request<B>) -> Response<ProxyBody> {
        self.inner.answer(hostname, req).await
    }
}

/// One host label as project ids are written.
fn is_project_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && (label.bytes()).all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Why a request got no file.
enum Refused {
    /// At a limit; worth another try.
    Busy,
    /// The store or the disk failed.
    Failed,
}

impl Inner {
    fn is_over_quota(&self, project_id: &str) -> bool {
        (self.over_quota.read())
            .unwrap_or_else(PoisonError::into_inner)
            .contains(project_id)
    }

    async fn answer<B>(self: &Arc<Self>, hostname: &str, req: &Request<B>) -> Response<ProxyBody> {
        let head = match *req.method() {
            Method::GET => false,
            Method::HEAD => true,
            _ => return refuse(StatusCode::METHOD_NOT_ALLOWED),
        };
        // From here to the lookup, nothing depends on what the store or the map holds.
        if req.uri().query().is_some() {
            return refuse(StatusCode::BAD_REQUEST);
        }
        let Ok(path) = path::parse(req.uri().path()) else {
            return refuse(StatusCode::BAD_REQUEST);
        };
        let project = hostname.strip_suffix(&self.suffix).unwrap_or("");
        let (true, Some((bucket, key))) = (is_project_label(project), path) else {
            return refuse(StatusCode::NOT_FOUND);
        };
        let Some(turn) = self.requests.turn(project) else {
            bump(&self.counters.limited);
            return refuse_for_now(StatusCode::TOO_MANY_REQUESTS);
        };
        if self.is_over_quota(project) {
            return refuse(StatusCode::PAYMENT_REQUIRED);
        }
        let limits = self.limits.project(project);
        // Before any lookup and until the last byte is sent, so that the cap counts both.
        let Some(permit) = self.limits.try_body(&limits) else {
            bump(&self.counters.limited);
            return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
        };
        let subject = Arc::new(Subject {
            project: Arc::from(project),
            bucket,
            key,
            // Before the project is looked up, so that a delete from here on ends it.
            lifetime: self.served.lifetime(project),
        });
        let asked = Instant::now();
        let found = self.look_up(&subject, turn, &limits, head, req);
        let found = tokio::time::timeout(self.cfg.lookup_wait, found).await;
        let found = found.unwrap_or(Err(Refused::Busy));
        // It may have waited: a delete or the bandwidth cap since then counts.
        let found = match found {
            Ok(_) if subject.lifetime.is_over() => Ok(None),
            Ok(Some(_)) if self.is_over_quota(project) => {
                return refuse(StatusCode::PAYMENT_REQUIRED);
            }
            found => found,
        };
        let (answer, first) = match found {
            Ok(Some((answer, first))) => {
                bump(&self.counters.served);
                (answer, first)
            }
            Ok(None) => return refuse(StatusCode::NOT_FOUND),
            Err(Refused::Busy) => {
                bump(&self.counters.limited);
                return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(Refused::Failed) => {
                bump(&self.counters.failed);
                return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
            }
        };
        self.send(req, answer, first, subject, asked, limits, permit)
    }

    /// The answer, and for a GET the first file it needs, open: a file that can't be opened is a
    /// 503, not a download that breaks off.
    async fn look_up<B>(
        self: &Arc<Self>,
        subject: &Arc<Subject>,
        turn: rate::Turn,
        limits: &Arc<ProjectLimits>,
        head: bool,
        req: &Request<B>,
    ) -> Result<Option<(Answer, Option<Arc<TenantFile>>)>, Refused> {
        let lookup = turn.lookup().await;
        let (store, of) = (self.store.clone(), subject.clone());
        // On its own: a visitor who goes away doesn't free the project's turn while the blocking
        // pool is still at it.
        let found = tokio::spawn(async move {
            let found = store.open(&of.project, &of.bucket, &of.key).await;
            drop(lookup);
            found
        });
        let file = match found.await {
            Ok(Ok(Found::File(file))) => file,
            Ok(Ok(Found::Nothing)) => {
                self.count(&subject.project, req, &refuse(StatusCode::NOT_FOUND));
                return Ok(None);
            }
            // Not counted: the name is the visitor's invention.
            Ok(Ok(Found::NoProject)) => return Ok(None),
            Ok(Err(e)) => {
                error!(project = %subject.project, error = format!("{e:#}"), "files address: lookup failed");
                return Err(Refused::Failed);
            }
            Err(_) => return Err(Refused::Failed),
        };
        let answer = response::decide(file, head, req.headers());
        let mut first = None;
        if answer.len > 0 {
            let at = body::Position::of(&answer.file.parts, answer.start);
            let open = body::open_part(
                self.clone(),
                subject.project.clone(),
                limits.clone(),
                answer.file.parts.get(at.part).cloned(),
            );
            first = Some(open.await.map_err(|e| {
                error!(project = %subject.project, error = %e, "files address: file not readable");
                Refused::Failed
            })?);
        }
        Ok(Some((answer, first)))
    }

    /// Count an answer's head and its request's; the body counts itself.
    fn count<B>(&self, project: &str, req: &Request<B>, resp: &Response<ProxyBody>) {
        // "HTTP/1.1 200 OK\r\n" and the blank line.
        let head = 19 + headers_bytes(resp.headers());
        self.meter.add(project, request_head_bytes(req), head);
    }

    #[allow(clippy::too_many_arguments)]
    fn send<B>(
        self: &Arc<Self>,
        req: &Request<B>,
        answer: Answer,
        first: Option<Arc<TenantFile>>,
        subject: Arc<Subject>,
        asked: Instant,
        limits: Arc<ProjectLimits>,
        permit: BodyPermit,
    ) -> Response<ProxyBody> {
        let project = subject.project.clone();
        let sending = req
            .extensions()
            .get::<Visitor>()
            .map(|visitor| visitor.sending());
        let Answer {
            mut resp,
            file,
            start,
            len,
        } = answer;
        if len > 0 {
            let body = FileBody::new(
                self.clone(),
                subject,
                limits,
                file,
                first,
                start,
                len,
                asked,
            );
            *resp.body_mut() = body.boxed_body();
        }
        self.count(&project, req, &resp);
        resp.map(|body| counted(body, self.meter.clone(), &project, permit, sending))
    }
}
