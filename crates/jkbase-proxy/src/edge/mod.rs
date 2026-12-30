//! The static edge (docs/static-edge-cdn-design.md, Part A): the proxy answering static-site
//! requests from the host's copy of the deployment a project serves, instead of the VM.
//!
//! - [`resolve`] works out the edge's answer: the version table ([`ServedDeployments`], never
//!   `live`) names the tree; `jkbase_routing` makes the agent's own decision; [`beneath`]
//!   opens every tenant path with `openat2` confined beneath its folder.
//! - [`tables`] keeps each deployment's parsed routing tables, so a request costs a decision
//!   and a file lookup, not a re-read of them.
//! - [`limits`], [`pool`] and [`read`] keep any one tenant to its share: body permits held
//!   for each response's life, a per-project queue on the edge's own round-robin read pool, and
//!   a per-project disk budget (the edge's `io.max`), charged by measuring every disk read in
//!   one place, [`disk`], the only way to a tenant's bytes. [`room`] bounds the memory its
//!   chunks take, and [`visitor`] closes a connection that doesn't take what it asked for.
//! - [`copies`] makes compressed copies of static files in the background, and finds them for a
//!   request that accepts them.
//! - A project over its bandwidth cap gets nothing from the edge ([`StaticEdge::set_over_quota`]).
//! - [`EdgeMode::Compare`] (the default) leaves every answer to the VM and compares a sample
//!   off the response path ([`compare`]). [`EdgeMode::Serve`], globally or for listed
//!   projects, sends the edge's answer itself and counts its bytes ([`meter`]).
//!
//! A served project's static files need no VM, so they are answered while it sleeps too
//! ([`sleeping`]). Whatever the edge leaves alone takes the path it always took: the VM, after a
//! wake if it sleeps, or the wake gate's refusal (402 over quota).

mod beneath;
pub(crate) mod body;
mod compare;
mod copies;
pub(crate) mod disk;
pub(crate) mod limits;
mod meter;
pub(crate) mod pool;
pub(crate) mod read;
mod request;
mod resolve;
mod room;
mod sleeping;
mod tables;
#[cfg(test)]
mod tests;
pub(crate) mod visitor;

pub use copies::child::run as compress_child;
pub use copies::maker::{Host as CopiesHost, Maker, Program, Room};
pub use limits::ReadLimitsConfig;
pub use meter::{DeclinedSnapshot, EdgeMeter, EdgeStats, EdgeStatsSnapshot};
pub(crate) use sleeping::answer_sleeping;
pub use visitor::VisitorStream;

use crate::SharedState;
use crate::body::ProxyBody;
use crate::visit::{self, App, Backend};
use copies::IndexCache;
use disk::{Charge, HostingRoot};
use hyper::{Request, Response};
use jkbase_common::served_deployment::{ServedDeployment, ServedDeployments};
use jkbase_common::static_edge_switch::{Answers, Rule, StaticEdgeSwitch};
use limits::ReadLimits;
use pool::ReadPool;
use request::EdgeRequest;
use resolve::{Resolved, Sources};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;
use tables::TableCache;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use visitor::{Pace, Visitor};

/// Longest a request waits for its lookup (the project's turn, its disk budget, the disk
/// itself) before the VM answers instead.
const LOOKUP_WAIT: Duration = Duration::from_secs(1);
/// The same while the VM sleeps: a wake takes seconds itself, so the disk gets longer.
const SLEEPING_LOOKUP_WAIT: Duration = Duration::from_secs(5);

/// What the edge does with a static request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeMode {
    /// Nothing: today's path for every request (the kill switch).
    Off,
    /// The VM answers; the edge compares its own answer for a sample of requests.
    Compare,
    /// The edge answers static requests itself; anything it can't answer goes to the VM.
    Serve,
}

pub struct EdgeConfig {
    /// The hosting root: `<data_dir>/hosting`, holding `<project>/deployments/v<N>/`.
    pub hosting_dir: PathBuf,
    /// The mode for every project not listed in `serve_projects`.
    pub mode: EdgeMode,
    /// Projects the edge serves for real under [`EdgeMode::Compare`]. [`EdgeMode::Off`] still
    /// turns them off.
    pub serve_projects: HashSet<String>,
    /// The operator's switch, over `mode` and `serve_projects`.
    pub switch: StaticEdgeSwitch,
    /// Compare one request in this many (0: never).
    pub sample_one_in: u32,
    /// Comparisons in flight at once; a request finding none free isn't sampled.
    pub max_compares: usize,
    /// What any one project may take of the edge and the disk. Past a body or queue limit
    /// the VM answers; past the disk budget the project's own reads wait.
    pub limits: ReadLimitsConfig,
}

/// The edge, shared by the proxy and the metering loop.
#[derive(Clone)]
pub struct StaticEdge {
    inner: Arc<EdgeInner>,
}

pub(crate) struct EdgeInner {
    mode: EdgeMode,
    serve_projects: HashSet<String>,
    switch: StaticEdgeSwitch,
    sample_one_in: u32,
    served: ServedDeployments,
    hosting: HostingRoot,
    tables: TableCache,
    indexes: IndexCache,
    compares: Arc<Semaphore>,
    limits: ReadLimits,
    pool: Arc<ReadPool>,
    counter: AtomicU64,
    pub(crate) stats: EdgeStats,
    meter: EdgeMeter,
    /// Projects over their bandwidth cap.
    over_quota: RwLock<HashSet<String>>,
    /// Projects a page view is waking.
    waking: Mutex<HashSet<String>>,
}

impl StaticEdge {
    /// Open the hosting root and build the edge over the version table `served`.
    pub fn new(config: EdgeConfig, served: ServedDeployments) -> std::io::Result<Self> {
        let budget = config.limits.project_read_bps > 0 || config.limits.project_read_iops > 0;
        if budget && !disk::accounting_available() {
            // Every measurement would read 0 and the budget would charge nothing.
            return Err(std::io::Error::other(
                "static edge read budget needs per-task I/O accounting \
                 (CONFIG_TASK_IO_ACCOUNTING, /proc/self/io)",
            ));
        }
        let hosting = HostingRoot::new(beneath::open_base(&config.hosting_dir)?);
        Ok(Self {
            inner: Arc::new(EdgeInner {
                mode: config.mode,
                serve_projects: config.serve_projects,
                switch: config.switch,
                sample_one_in: config.sample_one_in,
                served,
                hosting,
                tables: TableCache::default(),
                indexes: IndexCache::default(),
                compares: Arc::new(Semaphore::new(config.max_compares)),
                pool: Arc::new(ReadPool::new(config.limits.threads)?),
                limits: ReadLimits::new(config.limits),
                counter: AtomicU64::new(0),
                stats: EdgeStats::default(),
                meter: EdgeMeter::default(),
                over_quota: RwLock::default(),
                waking: Mutex::default(),
            }),
        })
    }

    pub fn meter(&self) -> &EdgeMeter {
        &self.inner.meter
    }

    pub fn stats(&self) -> &EdgeStats {
        &self.inner.stats
    }

    pub(crate) fn pace(&self) -> Arc<dyn Pace> {
        self.inner.clone()
    }

    /// Whether the edge was told `project_id` is over its bandwidth cap.
    pub fn is_over_quota(&self, project_id: &str) -> bool {
        self.inner.is_over_quota(project_id)
    }

    /// Tell the edge whether `project_id` is over its bandwidth cap. While it is, the edge leaves its requests
    /// to the VM path, which refuses them, and downloads already running end.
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
}

/// A request picked for comparison, holding its comparison permit until the comparison ends.
pub(crate) struct Sampled {
    project_id: String,
    served: ServedDeployment,
    request: EdgeRequest,
    _permit: OwnedSemaphorePermit,
}

enum Plan {
    /// Today's path, untouched.
    Pass,
    Serve(ServedDeployment, EdgeRequest),
    Compare(Sampled),
}

impl Pace for EdgeInner {
    fn limits(&self) -> &ReadLimitsConfig {
        self.limits.config()
    }

    fn too_slow(&self) {
        EdgeStats::bump(&self.stats.too_slow);
    }
}

impl EdgeInner {
    fn mode_for(&self, project_id: &str) -> EdgeMode {
        if self.mode == EdgeMode::Off {
            return EdgeMode::Off;
        }
        match self.switch.rule(project_id) {
            Rule::Stopped => EdgeMode::Off,
            Rule::Set(Answers::Edge) => EdgeMode::Serve,
            Rule::Set(Answers::Vm) => EdgeMode::Compare,
            Rule::Flags if self.serve_projects.contains(project_id) => EdgeMode::Serve,
            Rule::Flags => self.mode,
        }
    }

    /// What answers are worked out with, beside the tree itself.
    fn sources(&self) -> Sources<'_> {
        Sources {
            tables: &self.tables,
            indexes: self.switch.compresses().then_some(&self.indexes),
        }
    }

    fn is_over_quota(&self, project_id: &str) -> bool {
        (self.over_quota.read())
            .unwrap_or_else(PoisonError::into_inner)
            .contains(project_id)
    }

    /// What the edge would answer `req` from, if it may be a static request the edge may answer.
    fn candidate<B>(
        &self,
        project_id: &str,
        site: Option<&str>,
        req: &Request<B>,
    ) -> Option<(ServedDeployment, EdgeRequest)> {
        if self.is_over_quota(project_id) {
            return None;
        }
        let request = EdgeRequest::from_request(req, site);
        if !request.may_be_static() {
            return None;
        }
        // No entry: suspended, deleted, needs-redeploy, or mid-activation. The VM answers.
        Some((self.served.get(project_id)?, request))
    }

    /// Decide cheaply, with no I/O, what this request gets.
    fn plan<B>(&self, project_id: &str, site: Option<&str>, req: &Request<B>) -> Plan {
        let mode = self.mode_for(project_id);
        if mode == EdgeMode::Off {
            return Plan::Pass;
        }
        let Some((served, request)) = self.candidate(project_id, site, req) else {
            return Plan::Pass;
        };
        if mode == EdgeMode::Serve {
            return Plan::Serve(served, request);
        }
        // An `If-Range` is judged against validators that differ by design.
        if self.sample_one_in == 0
            || request.conds.if_range.is_some()
            || !self
                .counter
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(u64::from(self.sample_one_in))
        {
            return Plan::Pass;
        }
        let Ok(permit) = self.compares.clone().try_acquire_owned() else {
            EdgeStats::bump(&self.stats.busy);
            return Plan::Pass;
        };
        EdgeStats::bump(&self.stats.sampled);
        Plan::Compare(Sampled {
            project_id: project_id.to_string(),
            served,
            request,
            _permit: permit,
        })
    }

    /// The edge's answer for `request`, or `None` for the VM: a decline, or the edge or the
    /// project at a read limit (the VM is the correct answer, so load never fails a request
    /// here).
    async fn serve(
        self: &Arc<Self>,
        project_id: &str,
        served: ServedDeployment,
        request: EdgeRequest,
        request_bytes: u64,
        visitor: Option<Visitor>,
        wait: Duration,
    ) -> Option<Response<ProxyBody>> {
        // The app's own requests go on to it at once, and take nothing from the static ones.
        if let Some(why) = resolve::declined_by_known(&self.tables, &served, &request) {
            self.stats.declined.bump(why);
            return None;
        }
        let project = self.limits.project(project_id);
        // Taken before any I/O and held until the body is dropped, so the cap counts
        // responses still being sent, not just ones being worked out.
        let Some(permit) = self.limits.try_body(&project) else {
            EdgeStats::bump(&self.stats.limited);
            return None;
        };
        let edge = self.clone();
        let pid = project_id.to_string();
        let looked_up = served.deployment_id.clone();
        let lifetime = self.served.lifetime(project_id);
        let job = move |d: &disk::Disk| {
            let from = edge.sources();
            resolve::resolve(edge.hosting.fd(d), &from, &pid, &served, &request)
        };
        // A page asks for more files at once than a project has slots, so a request waits for
        // one. How many wait is bounded: each holds a body permit.
        let lookup = async {
            let slot = project.read().await;
            (self.pool.run(project_id, slot, Charge::Metadata, job)).await
        };
        let Ok(resolved) = tokio::time::timeout(wait, lookup).await else {
            EdgeStats::bump(&self.stats.limited);
            return None;
        };
        let resolved = resolved?;
        let answer = match resolved {
            Resolved::Answer(answer) => answer,
            Resolved::Vm(why) => {
                self.stats.declined.bump(why);
                return None;
            }
        };
        // The lookup may have waited: a deploy, a delete or the bandwidth cap since then counts.
        let current = self.served.get(project_id);
        if current.is_none_or(|now| now.deployment_id != looked_up)
            || self.is_over_quota(project_id)
        {
            return None;
        }
        let head_bytes = response_head_bytes(&answer);
        let pid: Arc<str> = Arc::from(project_id);
        let sending = visitor.map(|v| v.sending(self.clone()));
        let body = body::metered(self, answer.body, &pid, lifetime, &project, permit, sending);
        self.meter.add(project_id, request_bytes, head_bytes);
        EdgeStats::bump(&self.stats.served);
        let mut resp = Response::new(body);
        *resp.status_mut() = answer.status;
        *resp.headers_mut() = answer.headers;
        Some(resp)
    }
}

/// Bytes of a request's head as sent: request line and headers.
pub(crate) fn request_head_bytes<B>(req: &Request<B>) -> u64 {
    let line = req.method().as_str().len() + req.uri().to_string().len() + 12;
    line as u64 + headers_bytes(req.headers())
}

fn response_head_bytes(answer: &resolve::EdgeAnswer) -> u64 {
    // "HTTP/1.1 200 OK\r\n" and the blank line.
    19 + headers_bytes(&answer.headers)
}

pub(crate) fn headers_bytes(h: &hyper::HeaderMap) -> u64 {
    h.iter()
        .map(|(k, v)| (k.as_str().len() + v.len() + 4) as u64)
        .sum()
}

/// A request for a project whose VM is running, `backend`: the edge's answer in serve
/// mode, else the VM's — compared in the background when sampled.
pub(crate) async fn answer_running(
    shared: &SharedState,
    app: &App<'_>,
    backend: Backend,
    req: Request<hyper::body::Incoming>,
) -> Response<ProxyBody> {
    let (project_id, site) = (app.project_id, app.site);
    let plan = match &shared.static_edge {
        Some(edge) => edge.inner.plan(project_id, site, &req),
        None => Plan::Pass,
    };
    let sampled = match plan {
        Plan::Pass => None,
        Plan::Compare(sampled) => Some(sampled),
        Plan::Serve(served, request) => {
            let edge = &shared
                .static_edge
                .as_ref()
                .expect("planned by the edge")
                .inner;
            let request_bytes = request_head_bytes(&req);
            let visitor = req.extensions().get::<Visitor>().cloned();
            let answer = edge.serve(
                project_id,
                served,
                request,
                request_bytes,
                visitor,
                LOOKUP_WAIT,
            );
            if let Some(resp) = answer.await {
                return resp;
            }
            None
        }
    };
    // A later VM may run another deployment than the one sampled.
    let (resp, by_backend) = visit::answer(shared, app, backend, req).await;
    match (sampled, &shared.static_edge) {
        (Some(sampled), Some(edge)) if by_backend => {
            compare::observe(edge.inner.clone(), sampled, resp)
        }
        _ => resp,
    }
}
