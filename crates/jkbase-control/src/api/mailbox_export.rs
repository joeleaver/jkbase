//! A mailbox into the project's own bucket (docs/managed-mailboxes-design.md §8.5). Here an
//! export is asked for, and its state read; the server does the work (`mail_vm/export.rs`), and
//! whoever asked may go.
//!
//! Whoever may make a mailbox's passwords may export it: the project's owner, nobody else.

use super::mailbox_access::mailbox_at;
use super::mailboxes::{answer, not_available, refusal};
use super::*;
use crate::store::{ExportRefusal, ExportState, MailboxExport, PlaneState};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportBody {
    /// Of this project.
    pub bucket: String,
}

/// The last export of a mailbox, as its owner sees it.
#[derive(Serialize)]
pub struct ExportStatus {
    pub id: String,
    pub address: String,
    /// `waiting` | `running` | `done` | `failed`. The object is there when it is `done`.
    pub state: ExportState,
    pub bucket: String,
    pub key: String,
    pub asked_unix: u64,
    pub ended_unix: Option<u64>,
    /// Why it failed.
    pub why: Option<String>,
    /// In the archive, once it is `done`.
    pub letters: Option<u64>,
    /// Of all its calendars, tasks included.
    pub events: Option<u64>,
    pub contacts: Option<u64>,
    pub archive_bytes: Option<u64>,
    /// What of the mailbox is in it.
    pub includes: &'static [&'static str],
    /// Whether the mailbox got a letter that says so; `null` until that was tried.
    pub noticed: Option<bool>,
}

impl From<MailboxExport> for ExportStatus {
    fn from(e: MailboxExport) -> Self {
        let done = e.state == ExportState::Done;
        Self {
            id: e.id,
            address: e.address,
            state: e.state,
            bucket: e.bucket,
            key: e.key,
            asked_unix: e.asked_unix,
            ended_unix: e.ended_unix,
            why: e.why,
            letters: done.then_some(e.letters),
            events: done.then_some(e.events),
            contacts: done.then_some(e.contacts),
            archive_bytes: done.then_some(e.archive_bytes),
            includes: &["letters", "calendars", "contacts"],
            noticed: e.noticed,
        }
    }
}

pub struct ExportRequest {
    pub project_id: String,
    pub tenant_id: String,
    pub mailbox_id: String,
    pub address: String,
    pub bucket: String,
}

pub enum ExportNotBegun {
    Refused(ExportRefusal),
    NoBucket,
    /// Not now, for a reason that is the host's.
    Failed(anyhow::Error),
}

/// Who makes the exports (jkbase-server `mail_vm/export.rs`).
#[async_trait::async_trait]
pub trait MailExport: Send + Sync {
    /// Begin one. It goes on by itself, and is over when its row says so.
    async fn begin(self: Arc<Self>, what: ExportRequest) -> Result<MailboxExport, ExportNotBegun>;
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/projects/{id}/mail/mailboxes/{address}/export",
        get(last_export).post(begin_export),
    )
}

/// `GET /projects/{id}/mail/mailboxes/{address}/export`: the last one, or `null`.
async fn last_export(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    let (plane, m) = match mailbox_at(&state, &tenant, &id, &address) {
        Ok(found) => found,
        Err(e) => return *e,
    };
    match state.store.mailbox_export(&plane.mbx_id, &m.id) {
        Ok(last) => Json(last.map(ExportStatus::from)).into_response(),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/mailboxes/{address}/export`. `202`: it is written down as waiting.
async fn begin_export(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, address)): Path<(String, String)>,
    Json(b): Json<ExportBody>,
) -> Response {
    let (_, m) = match mailbox_at(&state, &tenant, &id, &address) {
        Ok(found) => found,
        Err(e) => return *e,
    };
    let Some(exports) = state.mail_exports.get().filter(|_| state.mailboxes) else {
        return not_available();
    };
    let what = ExportRequest {
        project_id: id.clone(),
        tenant_id: tenant.id,
        mailbox_id: m.id,
        address: m.address,
        bucket: b.bucket,
    };
    match exports.clone().begin(what).await {
        Ok(e) => (StatusCode::ACCEPTED, Json(ExportStatus::from(e))).into_response(),
        Err(ExportNotBegun::NoBucket) => {
            answer(StatusCode::NOT_FOUND, "the project has no such bucket")
        }
        Err(ExportNotBegun::Refused(r)) => refused(&id, r),
        Err(ExportNotBegun::Failed(e)) => internal_error(e),
    }
}

fn refused(id: &str, r: ExportRefusal) -> Response {
    let conflict = |e: String| answer(StatusCode::CONFLICT, e);
    match r {
        ExportRefusal::Mailbox(r) => refusal(id, r),
        ExportRefusal::MailServer(is) => conflict(format!(
            "nothing can be exported now: {}",
            match is {
                PlaneState::Revoked => "the project's mail was stopped by an operator",
                PlaneState::Upgrading =>
                    "the project's mail server is being upgraded; try again in some minutes",
                PlaneState::Starting => "the project's mail server is starting; try again soon",
                PlaneState::Off => "the project's mailboxes are switched off",
                PlaneState::On | PlaneState::Failed | PlaneState::Unknown =>
                    "the project's mail server isn't running",
            }
        )),
        ExportRefusal::Open(is) => conflict(format!(
            "an export of this mailbox {}",
            match is {
                ExportState::Waiting => "is waiting already",
                _ => "is running already",
            }
        )),
        ExportRefusal::AnotherWaits(address) => conflict(format!(
            "the export of '{address}' is still waiting, and a project can have one waiting; try \
             again when it runs"
        )),
    }
}
