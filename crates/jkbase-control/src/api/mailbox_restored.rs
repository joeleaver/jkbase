//! What the last restore of a project's mail disk did, for its owner and for the operator, and the
//! operator's way to give up what waits in the copy's queue (docs/managed-mailboxes-design.md §7).
//!
//! The letters are told by the project's own mail server, which may be hostile: the store cut its words and
//! bounded their number, and they go to the project's owner and the operator alone. **Why the steps
//! fail, and which operator dropped the queue, the owner isn't told**: the first may be about the host.

use super::mailboxes::{answer, not_available, not_enabled};
use super::*;
use crate::store::{MailboxPlane, PlaneState, QueueDrop, QueueDropped, Restore, StepsFailure};

#[derive(Serialize)]
pub struct RestoreAnswer {
    /// `null`: its disk was never put back from a copy.
    pub restore: Option<RestoreReport>,
}

/// The last restore. The next one begins another.
#[derive(Serialize)]
pub struct RestoreReport {
    /// While it is, nobody can read or send mail, and what arrives waits.
    pub restoring: bool,
    /// The project's mail is off or revoked: the steps wait until it is on again.
    pub stopped: bool,
    pub restored_unix: u64,
    /// When the copy was taken: what came or changed later isn't on the disk.
    pub taken_unix: u64,
    pub through_unix: Option<u64>,
    pub cancelled: Vec<CancelledStatus>,
    /// About so many letters beyond those listed.
    pub cancelled_more: u64,
    /// The mailboxes the copy didn't have, by their address: made again, empty.
    pub remade: Vec<String>,
    /// So many beside them whose address can't be told (any more).
    pub remade_more: usize,
    /// When an operator gave up all that waited, letters to the project's own mailboxes too.
    pub queue_dropped_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator: Option<ForOperator>,
}

/// A letter that waited in the copy, and isn't sent by this server. Whether it was sent between the copy
/// and the restore, nobody can tell.
#[derive(Serialize)]
pub struct CancelledStatus {
    pub from: Option<String>,
    pub to: Vec<String>,
    pub to_more: u64,
    pub queued_unix: Option<u64>,
    pub cancelled_unix: Option<u64>,
}

#[derive(Serialize)]
pub struct ForOperator {
    /// The restore's name, to drop its queue by.
    pub restored_at: u64,
    pub failure: Option<StepsFailure>,
    pub queue_dropped: Option<QueueDropped>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DropQueueBody {
    /// Of the restore the operator looked at. For any other nothing is dropped.
    pub restored_at: u64,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/projects/{id}/mail/restore", get(owners_restore))
        .route("/admin/mail/planes/{id}/restore", get(operators_restore))
        .route(
            "/admin/mail/planes/{id}/restore/drop-queue",
            post(drop_queue),
        )
}

fn report(state: &AppState, plane: &MailboxPlane, operator: bool) -> RestoreAnswer {
    let of = |r: &Restore| {
        // One that can't be read may be why the steps fail: the rest is told all the same.
        let rows = state.store.list_mailboxes(&plane.project_id);
        let rows = rows.ok().flatten().unwrap_or_default();
        let made = rows.into_iter().filter(|m| r.remade.contains(&m.id));
        let remade: Vec<String> = made.map(|m| m.address).collect();
        let letters = r.cancelled.iter().map(|l| CancelledStatus {
            from: l.from.clone(),
            to: l.to.clone(),
            to_more: l.to_more,
            queued_unix: l.queued_unix,
            cancelled_unix: l.cancelled_unix,
        });
        RestoreReport {
            restoring: plane.in_restore(),
            stopped: matches!(plane.state, PlaneState::Off | PlaneState::Revoked),
            restored_unix: r.restored_at / 1_000_000,
            taken_unix: r.taken_unix,
            through_unix: r.through_unix,
            cancelled: letters.collect(),
            cancelled_more: r.cancelled_more,
            remade_more: r.remade.len().saturating_sub(remade.len()),
            remade,
            queue_dropped_unix: r.queue_dropped.as_ref().map(|d| d.asked_unix),
            operator: operator.then(|| ForOperator {
                restored_at: r.restored_at,
                failure: r.failure.clone(),
                queue_dropped: r.queue_dropped.clone(),
            }),
        }
    };
    RestoreAnswer {
        restore: plane.restore.as_ref().map(of),
    }
}

fn tell(state: &AppState, id: &str, operator: bool) -> Response {
    match state.store.mailbox_plane(id) {
        Ok(Some(p)) => Json(report(state, &p, operator)).into_response(),
        Ok(None) => not_enabled(id),
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/restore`
async fn owners_restore(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    tell(&state, &id, false)
}

/// `GET /admin/mail/planes/{id}/restore` (operator)
async fn operators_restore(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    tell(&state, &id, true)
}

/// `POST /admin/mail/planes/{id}/restore/drop-queue` (operator): of a restore whose steps failed, every
/// letter in the copy's queue is to go, those to the project's own mailboxes too. Asked again it is as
/// it was. The operator is known by the account the admin token came with.
async fn drop_queue(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<DropQueueBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // On record without anybody who acts on it, it would hit whatever waits later.
    let Some(restores) = state.mail_restores.get().filter(|_| state.mailboxes) else {
        return not_available();
    };
    match state.store.mailbox_plane(&id) {
        Ok(Some(_)) => {}
        Ok(None) => return not_enabled(&id),
        Err(e) => return internal_error(e),
    }
    let conflict = |e: String| answer(StatusCode::CONFLICT, e);
    match restores.drop_queue(&id, b.restored_at, &tenant.email).await {
        Ok(QueueDrop::Asked(p)) => Json(report(&state, &p, true)).into_response(),
        Ok(QueueDrop::NotHeld) => conflict(format!(
            "that restore of the mail disk of '{id}' isn't under way (any more): nothing was dropped"
        )),
        Ok(QueueDrop::NothingFailed) => conflict(format!(
            "the steps after the restore of the mail disk of '{id}' haven't failed: nothing was dropped"
        )),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
#[path = "mailbox_restored_tests.rs"]
mod tests;
