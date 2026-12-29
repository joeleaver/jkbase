//! The public files address (docs/static-edge-cdn-design.md, Part B):
//! `https://<project>.files.{domain}/<bucket>/<key>`, read by the host straight from the object
//! store. No VM is woken for it and no idle clock is stamped.
//!
//! Every project and every visitor is hostile, and handing out a file that isn't public is the
//! worst outcome here:
//! - The access map in force is asked on EVERY request, before anything is looked up, and must be
//!   the same one after ([`PublicFiles::open`]). Whatever isn't a public file gets one and the same 404:
//!   private, signed, on the slow tier, missing, or a project that doesn't exist.
//! - The path is parsed once ([`path`]), and that one key is both what the map judges and what the
//!   store looks up.
//! - The answer is the version that was looked up, by its pinned bytes ([`PublicFile`]), and a
//!   running download asks again every few seconds whether it is there and public ([`body`]).
//! - The files are strangers' content on the platform's domain: every answer is sandboxed, and
//!   there are no cookies and no credentials here to steal.
//!
//! The limits are the static edge's own machinery in an instance apart ([`crate::edge::limits`]):
//! disk budget, round-robin pools, slow visitors, byte count. With them come limits on requests
//! ([`rate`]), on downloads at once ([`slots`]) and on what those hold ([`versions`]). There is no
//! VM to fall back on, so past a limit a visitor is told when to come back.
//!
//! **Lookups** read the map and the project's index, for keys strangers make up, so each one, and
//! each time a running download asks again, is a single job on a few threads of their own
//! ([`FilesConfig::lookup_threads`]): that many at once over all projects, one project after the
//! other, each charged with what the disk read for it. The runtime's blocking pool, which the API
//! and everything else shares, does none of it.
//!
//! So a lookup must never wait for what one project can draw out. Opening a store can take minutes:
//! a lookup that finds it closed says so and ends, the store is opened elsewhere
//! ([`PublicFiles::open_store`]), and that project's visitors wait for it meanwhile, holding no
//! thread and no place among its reads ([`Inner::ask`]).

mod body;
mod cdn;
mod path;
mod rate;
mod response;
mod slots;
#[cfg(test)]
mod tests;
mod versions;

use crate::body::ProxyBody;
use crate::edge::body::counted;
use crate::edge::disk::{Charge, Disk, TenantFile, accounting_available};
use crate::edge::limits::{ProjectLimits, ReadLimits};
use crate::edge::pool::ReadPool;
use crate::edge::visitor::{Pace, Visitor};
use crate::edge::{EdgeMeter, ReadLimitsConfig, headers_bytes, request_head_bytes};
use body::FileBody;
use hyper::header::HeaderMap;
use hyper::{Method, Request, Response, StatusCode};
use jkbase_common::served_deployment::{Lifetime, ServedDeployments};
use rate::Requests;
use response::{Answer, refuse, refuse_for_now};
use slots::{Slot, Slots};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::error;
use versions::{Version, Versions};

pub use cdn::{CdnFetch, CdnOrigin, CdnZone};
pub use slots::Slow;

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
    /// The access map that called it public.
    pub map: MapStamp,
}

/// Names an access map in force: another map, or the same one put in force again, has another.
pub type MapStamp = [u8; 32];

/// What a lookup found. The visitor can tell a [`Found::File`] from the rest, and, until the store is
/// open, a [`Found::NotOpen`]: a 503, which gives away that the prefix is public, not what is there.
pub enum Found {
    File(PublicFile),
    /// The project is there; this isn't a public file of its.
    Nothing,
    NoProject,
    /// Can't tell before the project's store is open ([`PublicFiles::open_store`]).
    NotOpen,
}

/// What there is to say of a file that is being sent.
#[derive(Debug, PartialEq, Eq)]
pub enum Still {
    /// It is there and public, by this map.
    Public(MapStamp),
    Gone,
    /// As [`Found::NotOpen`].
    NotOpen,
}

/// Says once the store is open (`true`) or can't be opened. Closed without a word: it can't.
pub type Opening = watch::Receiver<Option<bool>>;

/// The object store behind the address (the server's). An error means "can't tell", and nothing is
/// served. [`open`](Self::open) and [`still_public`](Self::still_public) block, on threads that all
/// projects share: they must do all their reading on the calling thread, where it is measured, and
/// wait for nothing but the disk.
pub trait PublicFiles: Send + Sync + 'static {
    /// The file at `key` of `bucket`, if the project's access map in force calls it public.
    fn open(&self, project: &str, bucket: &str, key: &str) -> anyhow::Result<Found>;
    /// Whether there is still a file at `key`, of whichever version, and it is public: by the map
    /// in force, which is `map` unless it changed.
    fn still_public(
        &self,
        project: &str,
        bucket: &str,
        key: &str,
        map: MapStamp,
    ) -> anyhow::Result<Still>;
    /// Have the project's store opened, however long it takes, on none of those threads. Doesn't
    /// block; called in a runtime.
    fn open_store(self: Arc<Self>, project: &str) -> Opening;
}

#[derive(Clone)]
pub struct FilesConfig {
    pub platform_domain: String,
    pub limits: ReadLimitsConfig,
    /// Which downloads may be ended for a new one past the limit.
    pub slow: Slow,
    /// Requests per second a project gets, refused ones included, and how many at once after a
    /// quiet spell. The default, as `limits.bodies_per_project` is for downloads at once: see
    /// [`OwnLimits`].
    pub requests_per_sec: u32,
    pub request_burst: u32,
    /// Lookups in the store at once, all projects together (one project's, with its reads:
    /// [`ReadLimitsConfig::reads_per_project`]).
    pub lookup_threads: usize,
    /// Memory for the parts lists of the versions being sent, for one project (which shrinks as the
    /// total fills) and for all together.
    pub versions_per_project: usize,
    pub versions: usize,
    /// Longest a request waits for its lookup and the first file, and a running download for the
    /// store to be opened. It holds no thread meanwhile, and a launch on a cold cache waits for a
    /// hard disk.
    pub lookup_wait: Duration,
    /// How often a running download asks whether its file is still there and public.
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
            slow: Slow {
                after: Duration::from_secs(30),
                bytes_per_sec: 32 * 1024,
            },
            requests_per_sec: 500,
            request_burst: 5000,
            lookup_threads: 4,
            versions_per_project: 32 * 1024 * 1024,
            versions: 256 * 1024 * 1024,
            lookup_wait: Duration::from_secs(30),
            recheck: Duration::from_secs(5),
        }
    }
}

/// A project's own limits, where the operator set some; `None` is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnLimits {
    /// And ten times as many at once.
    pub requests_per_sec: Option<u32>,
    pub downloads: Option<u32>,
}

/// Counters since the last [`FilesAddress::drain_stats`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FilesStats {
    /// Files sent, or answered with a 304 or 416.
    pub served: u64,
    /// Refused at a limit: requests, downloads, memory or the wait for the disk.
    pub limited: u64,
    /// The store or the disk failed.
    pub failed: u64,
    /// Connections closed: the visitor took a file too slowly.
    pub too_slow: u64,
    /// Slow downloads ended to let another in.
    pub replaced: u64,
}

#[derive(Default)]
struct Counters {
    served: AtomicU64,
    limited: AtomicU64,
    failed: AtomicU64,
    too_slow: AtomicU64,
    replaced: AtomicU64,
}

impl Counters {
    fn drain(&self) -> FilesStats {
        let take = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
        FilesStats {
            served: take(&self.served),
            limited: take(&self.limited),
            failed: take(&self.failed),
            too_slow: take(&self.too_slow),
            replaced: take(&self.replaced),
        }
    }
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// The address, shared by the proxy and the metering loop.
#[derive(Clone)]
pub struct FilesAddress {
    inner: Arc<Inner>,
    cdn: Option<Arc<cdn::Origin>>,
}

struct Inner {
    /// `.files.{domain}`
    suffix: String,
    cfg: FilesConfig,
    store: Arc<dyn PublicFiles>,
    /// For the projects' lifetimes, which a delete ends whether or not the static edge is on.
    served: ServedDeployments,
    limits: ReadLimits,
    slots: Arc<Slots>,
    versions: Arc<Versions>,
    /// Reads the files.
    pool: Arc<ReadPool>,
    /// Asks the store.
    lookups: ReadPool,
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
    /// The CDN fetches it, not a visitor.
    cdn: Option<cdn::Fetch>,
}

impl Subject {
    /// What the bytes count under.
    fn counted(&self) -> &Arc<str> {
        self.cdn.as_ref().map_or(&self.project, |cdn| &cdn.counted)
    }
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
            cdn: None,
            inner: Arc::new(Inner {
                suffix: format!(".{}.{}", crate::tls::FILES_LABEL, cfg.platform_domain),
                store,
                served,
                pool: Arc::new(ReadPool::new(cfg.limits.threads)?),
                lookups: ReadPool::new(cfg.lookup_threads)?,
                slots: Arc::new(Slots::new(
                    cfg.limits.bodies_per_project,
                    cfg.limits.max_bodies,
                    cfg.slow,
                )),
                versions: Arc::new(Versions::new(cfg.versions_per_project, cfg.versions)),
                limits: ReadLimits::new(cfg.limits.clone()),
                requests: Requests::new(cfg.requests_per_sec, cfg.request_burst),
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
        self.inner.counters.drain()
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

    /// Tell the address every project that has limits of its own; the others have the defaults.
    pub fn set_own_limits(&self, all: impl IntoIterator<Item = (String, OwnLimits)>) {
        let (mut requests, mut downloads) = (HashMap::new(), HashMap::new());
        for (project, own) in all {
            if let Some(n) = own.requests_per_sec {
                requests.insert(project.clone(), n);
            }
            if let Some(n) = own.downloads {
                downloads.insert(project, n as usize);
            }
        }
        self.inner.requests.set_own(requests);
        self.inner.slots.set_own(downloads);
    }

    /// What the address was told last of one project.
    pub fn own_limits(&self, project: &str) -> OwnLimits {
        OwnLimits {
            requests_per_sec: self.inner.requests.own(project),
            downloads: self.inner.slots.own(project).map(|n| n as u32),
        }
    }

    pub(crate) fn pace(&self) -> Arc<dyn Pace> {
        self.inner.clone()
    }

    /// Whether `hostname` (normalized) is below `files.{domain}`: nobody else's, project or not.
    pub(crate) fn owns(&self, hostname: &str) -> bool {
        hostname.ends_with(&self.inner.suffix)
    }

    /// The answer to `req` for `hostname`, one of its own ([`Self::owns`]).
    pub async fn answer<B>(&self, hostname: &str, req: &Request<B>) -> Response<ProxyBody> {
        self.inner.answer(hostname, req).await
    }
}

/// One host label as project ids are written.
pub(crate) fn is_project_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && (label.bytes()).all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The bucket and key a request is for, `None` if its path names no key, or the status to refuse it
/// with. Nothing here depends on what the store or the map holds.
fn asked<B>(req: &Request<B>) -> Result<Option<(String, String)>, StatusCode> {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    if req.uri().query().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    path::parse(req.uri().path()).map_err(|_| StatusCode::BAD_REQUEST)
}

/// A public file that was found, and the answer to the request for it.
struct Looked {
    answer: Answer,
    version: Arc<Version>,
    /// The first file the answer needs.
    first: Option<Arc<TenantFile>>,
    /// Just before the store was asked, and the map that spoke.
    asked: (Instant, MapStamp),
}

/// Why a request got no file.
enum Refused {
    /// At a limit; worth another try.
    Busy,
    /// The store or the disk failed.
    Failed,
    Nothing,
    NoProject,
}

fn failed(of: &Subject, why: String) -> Refused {
    error!(project = %of.project, error = why, "files address: lookup failed");
    Refused::Failed
}

impl Inner {
    fn is_over_quota(&self, project_id: &str) -> bool {
        (self.over_quota.read())
            .unwrap_or_else(PoisonError::into_inner)
            .contains(project_id)
    }

    async fn answer<B>(self: &Arc<Self>, hostname: &str, req: &Request<B>) -> Response<ProxyBody> {
        let path = match asked(req) {
            Ok(path) => path,
            Err(status) => return refuse(status),
        };
        let project = hostname.strip_suffix(&self.suffix).unwrap_or("");
        let (true, Some(file)) = (is_project_label(project), path) else {
            return refuse(StatusCode::NOT_FOUND);
        };
        if !self.requests.turn(project) {
            bump(&self.counters.limited);
            return refuse_for_now(StatusCode::TOO_MANY_REQUESTS);
        }
        self.serve(project, file, None, req).await
    }

    /// `req`, a GET or HEAD for `(bucket, key)` of `project`, whose turn it is.
    async fn serve<B>(
        self: &Arc<Self>,
        project: &str,
        (bucket, key): (String, String),
        cdn: Option<cdn::Fetch>,
        req: &Request<B>,
    ) -> Response<ProxyBody> {
        if self.is_over_quota(project) {
            return refuse(StatusCode::PAYMENT_REQUIRED);
        }
        // Before any lookup and until the last byte is sent, so that the limit counts both.
        let Some(taken) = self.slots.take(project) else {
            bump(&self.counters.limited);
            return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
        };
        if taken.replaced {
            bump(&self.counters.replaced);
        }
        let subject = Arc::new(Subject {
            project: Arc::from(project),
            bucket,
            key,
            // Before the project is looked up, so that a delete from here on ends it.
            lifetime: self.served.lifetime(project),
            cdn,
        });
        let limits = self.limits.project(project);
        let found = self.look_up(
            &subject,
            &limits,
            req.method() == Method::HEAD,
            req.headers(),
        );
        let found = tokio::time::timeout(self.cfg.lookup_wait, found).await;
        let refused = match found.unwrap_or(Err(Refused::Busy)) {
            // It may have waited: a delete or the bandwidth cap since then counts.
            Ok(_) if subject.lifetime.is_over() => Refused::NoProject,
            Ok(_) if (subject.cdn.as_ref()).is_some_and(|cdn| cdn.ended().is_some()) => {
                Refused::Busy
            }
            Ok(_) if self.is_over_quota(project) => return refuse(StatusCode::PAYMENT_REQUIRED),
            Ok(found) => {
                bump(&self.counters.served);
                return self.send(req, found, subject, limits, taken.slot);
            }
            Err(refused) => refused,
        };
        match refused {
            Refused::Busy => bump(&self.counters.limited),
            Refused::Failed => bump(&self.counters.failed),
            Refused::Nothing => {
                let answer = refuse(StatusCode::NOT_FOUND);
                self.count(subject.counted(), req, &answer);
                return answer;
            }
            // Not counted: the name is the visitor's invention.
            Refused::NoProject => return refuse(StatusCode::NOT_FOUND),
        }
        refuse_for_now(StatusCode::SERVICE_UNAVAILABLE)
    }

    /// The answer, and for a GET the first file it needs, open: a file that can't be opened is a
    /// 503, not a download that breaks off. All in one job, which runs to its end and keeps its
    /// place among the project's reads although the visitor may be gone.
    async fn look_up(
        self: &Arc<Self>,
        subject: &Arc<Subject>,
        limits: &Arc<ProjectLimits>,
        head: bool,
        headers: &HeaderMap,
    ) -> Result<Looked, Refused> {
        let (files, of, headers) = (self.clone(), subject.clone(), headers.clone());
        let look = move |d: &Disk| files.look(d, &of, head, &headers);
        self.ask(&subject.project, limits, look).await?
    }

    /// Ask the store: one job on the lookup threads, in the project's turn and charged to it. A
    /// `None` from it means that the store isn't open; it is asked again once it is.
    async fn ask<T: Send + 'static>(
        &self,
        project: &str,
        limits: &Arc<ProjectLimits>,
        ask: impl Fn(&Disk) -> Option<T> + Clone + Send + 'static,
    ) -> Result<T, Refused> {
        loop {
            let place = limits.read().await;
            let asked = self
                .lookups
                .run(project, place, Charge::Metadata, ask.clone());
            if let Some(answer) = asked.await.ok_or(Refused::Failed)? {
                return Ok(answer);
            }
            let mut opening = self.store.clone().open_store(project);
            let opened = async {
                let done = opening.wait_for(Option::is_some).await;
                done.is_ok_and(|done| *done == Some(true))
            };
            match tokio::time::timeout(self.cfg.lookup_wait, opened).await {
                Ok(true) => {}
                Ok(false) => return Err(Refused::Failed),
                Err(_) => return Err(Refused::Busy),
            }
        }
    }

    /// `None`: the store isn't open.
    fn look(
        &self,
        disk: &Disk,
        of: &Subject,
        head: bool,
        headers: &HeaderMap,
    ) -> Option<Result<Looked, Refused>> {
        let now = Instant::now();
        let looked = match self.store.open(&of.project, &of.bucket, &of.key) {
            Ok(Found::File(file)) => self.prepare(disk, of, file, now, head, headers),
            Ok(Found::Nothing) => Err(Refused::Nothing),
            Ok(Found::NoProject) => Err(Refused::NoProject),
            Ok(Found::NotOpen) => return None,
            Err(e) => Err(failed(of, format!("{e:#}"))),
        };
        Some(looked)
    }

    /// The answer with `file`, which was asked for at `asked`.
    fn prepare(
        &self,
        disk: &Disk,
        of: &Subject,
        file: PublicFile,
        asked: Instant,
        head: bool,
        headers: &HeaderMap,
    ) -> Result<Looked, Refused> {
        let answer = response::decide(&file, head, headers);
        let version = self
            .versions
            .hold(&of.project, &of.bucket, &of.key, file.parts, file.pin);
        let version = version.ok_or(Refused::Busy)?;
        let first = (answer.len > 0).then(|| {
            let at = body::Position::of(&version.parts, answer.start);
            body::open_part(disk, version.parts.get(at.part))
        });
        Ok(Looked {
            answer,
            first: first.transpose().map_err(|e| failed(of, e.to_string()))?,
            version,
            asked: (asked, file.map),
        })
    }

    /// Count an answer's head and its request's; the body counts itself.
    fn count<B>(&self, counted: &str, req: &Request<B>, resp: &Response<ProxyBody>) {
        // "HTTP/1.1 200 OK\r\n" and the blank line.
        let head = 19 + headers_bytes(resp.headers());
        self.meter.add(counted, request_head_bytes(req), head);
    }

    fn send<B>(
        self: &Arc<Self>,
        req: &Request<B>,
        found: Looked,
        subject: Arc<Subject>,
        limits: Arc<ProjectLimits>,
        slot: Slot,
    ) -> Response<ProxyBody> {
        let counted_as = subject.counted().clone();
        let sending = req.extensions().get::<Visitor>().map(|visitor| {
            let sending = visitor.sending(self.clone());
            slot.sent_to(visitor);
            sending
        });
        let slot = Arc::new(slot);
        let Answer {
            mut resp,
            start,
            len,
        } = found.answer;
        if len > 0 {
            let body = FileBody::new(
                self.clone(),
                subject,
                limits,
                slot.clone(),
                found.version,
                found.first,
                start,
                len,
                found.asked,
            );
            *resp.body_mut() = body.boxed_body();
        }
        self.count(&counted_as, req, &resp);
        resp.map(|body| counted(body, self.meter.clone(), &counted_as, slot, sending))
    }
}
