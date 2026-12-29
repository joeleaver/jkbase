//! A sleeping project's static files, without waking it.
//!
//! Nothing here fails a request or stops a wake: whatever the edge can't answer, a limit reached
//! included, goes on to the wake path, the only one there was. So a flood of a sleeping site wakes at
//! most its own VM, as before.
//!
//! A page of a project that also has an app starts the wake behind the visitor's back, since the
//! page's first call to the app is about to ask for it. One such wake runs per project, through the
//! same gate as any other (bandwidth block, back-off after a failure).

use super::{
    EdgeInner, EdgeMode, LOOKUP_WAIT, SLEEPING_LOOKUP_WAIT, Visitor, request_head_bytes, resolve,
};
use crate::SharedState;
use crate::body::ProxyBody;
use hyper::{Method, Request, Response, StatusCode, header};
use std::sync::{Arc, PoisonError};
use tracing::info;

/// The edge's answer for a project with no running VM, or `None`: wake it.
pub(crate) async fn answer_sleeping<B>(
    shared: &Arc<SharedState>,
    project_id: &str,
    site: Option<&str>,
    req: &Request<B>,
) -> Option<Response<ProxyBody>> {
    let edge = &shared.static_edge.as_ref()?.inner;
    if edge.mode_for(project_id) != EdgeMode::Serve {
        return None;
    }
    let (served, request) = edge.candidate(project_id, site, req)?;
    let request_bytes = request_head_bytes(req);
    let visitor = req.extensions().get::<Visitor>().cloned();
    // Until the tables are read this may be a request for the app, whose wake shouldn't wait long.
    let wait = if edge.tables.get(&served.deployment_id).is_some() {
        SLEEPING_LOOKUP_WAIT
    } else {
        LOOKUP_WAIT
    };
    let resp = edge
        .serve(
            project_id,
            served.clone(),
            request,
            request_bytes,
            visitor,
            wait,
        )
        .await?;
    if req.method() == Method::GET && is_page(&resp) && resolve::has_app(&edge.tables, &served) {
        wake_behind(shared, edge, project_id);
    }
    Some(resp)
}

/// An HTML page, sent or still good in the visitor's cache. Not an error page: those are mostly
/// scanners', and call no app.
fn is_page<B>(resp: &Response<B>) -> bool {
    matches!(resp.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
        && (resp.headers().get(header::CONTENT_TYPE))
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"))
}

/// Wake `project_id` without anyone waiting for it, unless a page view is doing so already.
fn wake_behind(shared: &Arc<SharedState>, edge: &Arc<EdgeInner>, project_id: &str) {
    let Some(wake) = shared.wake_cb.clone() else {
        return;
    };
    let Some(turn) = Waking::start(edge, project_id) else {
        return;
    };
    let shared = shared.clone();
    tokio::spawn(async move {
        info!(project = %turn.project_id, "a page was viewed; waking its app");
        match wake(turn.project_id.clone()).await {
            Ok(_) => shared.record_activity(&turn.project_id).await,
            Err(e) => info!(project = %turn.project_id, error = ?e, "not woken for a page view"),
        }
    });
}

/// A project's turn in `EdgeInner::waking`, given back on drop.
struct Waking {
    edge: Arc<EdgeInner>,
    project_id: String,
}

impl Waking {
    fn start(edge: &Arc<EdgeInner>, project_id: &str) -> Option<Self> {
        let mut waking = (edge.waking.lock()).unwrap_or_else(PoisonError::into_inner);
        waking.insert(project_id.to_string()).then(|| Self {
            edge: edge.clone(),
            project_id: project_id.to_string(),
        })
    }
}

impl Drop for Waking {
    fn drop(&mut self) {
        let mut waking = (self.edge.waking.lock()).unwrap_or_else(PoisonError::into_inner);
        waking.remove(&self.project_id);
    }
}
