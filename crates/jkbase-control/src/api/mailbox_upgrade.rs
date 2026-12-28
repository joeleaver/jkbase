//! The operator's word that a project's mail server is to be upgraded
//! (docs/managed-mailboxes-design.md §3.6). Here it only begins, in one transaction; the server does
//! the work (`mail_vm/forward.rs`), and whoever asked may go: how it ends is on the plane.

use super::domains::fmt_unix;
use super::mailboxes::{admin_answer, answer, not_available, not_enabled};
use super::*;
use crate::store::{PlaneState, UpgradeBegin};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UpgradeBody {
    /// The disk kept from the upgrade before may be deleted.
    #[serde(default)]
    pub give_up_copy: bool,
    /// The beginning of the last upgrade the caller knows of, 0 for none. If there was a later one,
    /// that one is the answer, and no other begins: so it can be asked again after a lost answer.
    #[serde(default)]
    pub after_unix: Option<u64>,
}

/// How often one is looked at anew that changes while it is decided on.
const LOOKS: usize = 5;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/admin/mail/planes/{id}/upgrade",
        get(admin_mail_upgrade).post(admin_begin_mail_upgrade),
    )
}

/// `GET /admin/mail/planes/{id}/upgrade` (operator): the plane, with its last upgrade.
async fn admin_mail_upgrade(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.mailbox_plane(&id) {
        Ok(Some(p)) => admin_answer(&state, StatusCode::OK, &p),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// `POST /admin/mail/planes/{id}/upgrade` (operator). `202`: one is at work, begun now or before, or
/// was begun after `after_unix`; `200`: there is nothing to do, it has the newest version. Every
/// other answer: none was begun by this, for the reason it gives.
async fn admin_begin_mail_upgrade(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<UpgradeBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Begun without anybody to do it, it would only keep the gate closed.
    let Some(versions) = state.mail_versions.get().filter(|_| state.mailboxes) else {
        return not_available();
    };
    let conflict = |e: String| answer(StatusCode::CONFLICT, e);
    for _ in 0..LOOKS {
        let plane = match state.store.mailbox_plane(&id) {
            Ok(Some(p)) => p,
            Ok(None) => return not_enabled(&id),
            Err(e) => return internal_error(e),
        };
        let last = plane.upgrade.as_ref().map(|u| u.begun_unix);
        if plane.in_upgrade() || b.after_unix.is_some_and(|after| last > Some(after)) {
            return admin_answer(&state, StatusCode::ACCEPTED, &plane);
        }
        if plane.state != PlaneState::On {
            return conflict(not_on(&id, plane.state));
        }
        // Before the copy is given up: for nothing newer it would go in vain.
        match versions.has_newest(&id).await {
            Ok(false) => {}
            Ok(true) => match state.store.mailbox_plane(&id) {
                // Not the version of an upgrade that began meanwhile and may still go back.
                Ok(Some(now)) if now.state_seq == plane.state_seq && now.mbx_id == plane.mbx_id => {
                    return admin_answer(&state, StatusCode::OK, &now);
                }
                Ok(_) => continue,
                Err(e) => return internal_error(e),
            },
            Err(e) => {
                return conflict(format!(
                    "which version '{id}' has can't be found out: {e:#}"
                ));
            }
        }
        let now = crate::auth::timestamp();
        match state.store.begin_mail_upgrade(&plane, b.give_up_copy, now) {
            Ok(UpgradeBegin::Begun(p)) => {
                tracing::info!(project = %id, "upgrade of its mail server begun by the operator");
                return admin_answer(&state, StatusCode::ACCEPTED, &p);
            }
            Ok(UpgradeBegin::Changed) => {}
            Ok(UpgradeBegin::NotOn(is)) => return conflict(not_on(&id, is)),
            Ok(UpgradeBegin::Busy(other)) => {
                return conflict(format!(
                    "the upgrade of '{other}' isn't over, and mail servers are upgraded one at a time"
                ));
            }
            Ok(UpgradeBegin::CopyKept(until)) => {
                let cut = plane.upgrade.as_ref().is_some_and(|u| u.why.is_some());
                return conflict(copy_kept(&id, last.unwrap_or(0), until, cut));
            }
            Err(e) => return internal_error(e),
        }
    }
    conflict(format!(
        "the mailboxes of '{id}' change all the time; try again"
    ))
}

fn not_on(id: &str, is: PlaneState) -> String {
    let is = serde_json::to_value(is).unwrap_or_default();
    format!(
        "only a mail server that serves is upgraded, and the one of '{id}' is '{}'",
        is.as_str().unwrap_or("unknown")
    )
}

/// `cut`: by a restore, maybe before there was a copy.
fn copy_kept(id: &str, begun: u64, until: u64, cut: bool) -> String {
    if cut {
        return format!(
            "the upgrade of '{id}' begun on {} was cut short, as its disk was restored from a copy. If a \
             mail disk from before that upgrade was kept, it stays until {}, and another upgrade deletes \
             it for good, however it ends. To give it up: jkbase mail admin upgrade {id} --give-up-copy",
            fmt_unix(begun),
            fmt_unix(until)
        );
    }
    format!(
        "'{id}' was upgraded on {}, and the mail disk from before that is kept until {}. Another \
         upgrade deletes that disk for good, however it ends: the mail as it was then, and the way \
         back to the version of then, would be lost. To give it up: jkbase mail admin upgrade {id} \
         --give-up-copy",
        fmt_unix(begun),
        fmt_unix(until)
    )
}
