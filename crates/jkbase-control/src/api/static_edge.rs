//! The operator's switch for the static edge: read it, or change it while the server runs.

use super::*;
use crate::store::{NoSuchProject, SwitchChange};
use jkbase_common::static_edge_switch::{Answers, SwitchSettings};
use std::collections::BTreeMap;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/static-edge", get(show).put(change))
}

#[derive(Serialize)]
struct StaticEdgeView {
    /// Whether this server has a static edge at all: not with `--static-edge off`, nor when it
    /// couldn't start. The settings are kept, and do nothing, until it has.
    available: bool,
    #[serde(flatten)]
    settings: SwitchSettings,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Setting {
    Edge,
    Vm,
    /// A project: as everyone. Everyone: as the server's flags say.
    Default,
}

impl From<Setting> for Option<Answers> {
    fn from(s: Setting) -> Self {
        match s {
            Setting::Edge => Some(Answers::Edge),
            Setting::Vm => Some(Answers::Vm),
            Setting::Default => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChangeRequest {
    stopped: Option<bool>,
    everyone: Option<Setting>,
    uncompressed: Option<bool>,
    #[serde(default)]
    projects: BTreeMap<String, Setting>,
}

fn view(state: &AppState, settings: SwitchSettings) -> Response {
    Json(StaticEdgeView {
        available: state.static_edge.is_some(),
        settings,
    })
    .into_response()
}

/// `GET /static-edge` (admin). 404 for anyone else.
async fn show(State(state): State<Arc<AppState>>, headers: axum::http::HeaderMap) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.static_edge_settings() {
        Ok(settings) => view(&state, settings),
        Err(e) => internal_error(e),
    }
}

/// `PUT /static-edge` (admin) — change what the body names, for the next request on. A download
/// the edge is already sending goes on.
async fn change(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Before the body is parsed: its errors name the fields.
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let req: ChangeRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(e) => {
            let error = e.to_string();
            return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error })).into_response();
        }
    };
    let change = SwitchChange {
        stopped: req.stopped,
        everyone: req.everyone.map(Into::into),
        uncompressed: req.uncompressed,
        projects: (req.projects.into_iter())
            .map(|(id, setting)| (id, setting.into()))
            .collect(),
    };
    let store = || state.store.change_static_edge(&change);
    let changed = match &state.static_edge {
        Some(switch) => switch.sync(store),
        None => store(),
    };
    match changed {
        Ok(settings) => {
            tracing::info!(?change, "static edge switched");
            view(&state, settings)
        }
        Err(e) if e.is::<NoSuchProject>() => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
#[path = "static_edge_tests.rs"]
mod tests;
