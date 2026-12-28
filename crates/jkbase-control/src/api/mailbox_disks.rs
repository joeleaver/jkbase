//! The mail disks a restore replaced, for the operator (docs/managed-mailboxes-design.md §7): each takes
//! as much of the host and of the project's quota as the one in use, until it is given up here.

use super::git::data_dir;
use super::mailboxes::{answer, not_enabled};
use super::*;
use crate::store::MailboxPlane;
use jkbase_common::kept_mail_disks::{self, KeptDisk};
use jkbase_common::storage::data_disk_image;
use jkbase_common::vm_paths;
use jkbase_common::vm_role::VmRole;
use std::os::unix::fs::MetadataExt;
use std::path::Path as FsPath;

/// Who uses an image: its loop devices, also of one whose name is gone. Fails closed.
pub type DiskUsers = fn(&FsPath) -> anyhow::Result<Vec<String>>;

/// Whether the files beside a plane's mail disk say that its restore isn't through; an error if that can't
/// be told. What the copy job asks before a copy.
pub type DiskOnHold = fn(&FsPath, &MailboxPlane) -> anyhow::Result<bool>;

/// A kept disk, by the name that gives it up.
#[derive(Serialize)]
pub struct KeptDiskStatus {
    pub name: String,
    pub mib: u64,
}

/// `None`: they can't be listed.
pub(super) fn kept(state: &AppState, project: &str) -> Option<Vec<KeptDiskStatus>> {
    let list = kept_mail_disks::list(data_dir(state), project).ok()?;
    let status = |k: KeptDisk| KeptDiskStatus {
        name: k.name,
        mib: k.size.max(k.allocated).div_ceil(1 << 20),
    };
    Some(list.into_iter().map(status).collect())
}

/// Whether the restore of `plane`'s mail disk isn't through by the files beside it, as the copy job sees it:
/// a mark that a crash left when all was done holds nothing. Where that can't be told, any mark does.
pub(super) fn on_hold(state: &AppState, plane: &MailboxPlane) -> bool {
    let dir = data_dir(state);
    let told = state.disk_on_hold.get().map(|asks| asks(dir, plane));
    match told {
        Some(Ok(on_hold)) => on_hold,
        _ => marked(dir, &plane.project_id).unwrap_or(true),
    }
}

/// Whether a restore's mark is beside the mail disk of `project`, one that can't be understood or is
/// through too: a replaced disk isn't given up while there is any.
fn marked(data_dir: &FsPath, project: &str) -> std::io::Result<bool> {
    let disk = data_disk_image(data_dir, project, VmRole::Mail);
    match std::fs::read(disk.with_extension("mbx")) {
        Ok(text) => Ok(text.contains(&b'\n')),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/admin/mail/planes/{id}/kept-disks/{name}",
        axum::routing::delete(give_up),
    )
}

/// `DELETE /admin/mail/planes/{id}/kept-disks/{name}` (operator): delete that disk for good. Asked again,
/// `200` with `deleted: false`.
async fn give_up(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let plane = match state.store.mailbox_plane(&id) {
        Ok(Some(p)) => p,
        Ok(None) => return not_enabled(&id),
        Err(e) => return internal_error(e),
    };
    let refused = |why: String| answer(StatusCode::CONFLICT, why);
    if !name.starts_with(kept_mail_disks::PREFIX) || name.contains('/') {
        return answer(
            StatusCode::BAD_REQUEST,
            format!("{name:?} is no name of a mail disk that is kept"),
        );
    }
    let disk = data_disk_image(data_dir(&state), &id, VmRole::Mail);
    // Until it is through, the kept one may be the last good one.
    let marked = match marked(data_dir(&state), &id) {
        Ok(marked) => marked,
        Err(e) => return internal_error(e),
    };
    if plane.in_restore() || marked {
        return refused(format!(
            "the restore of {id}'s mail disk isn't finished: what it replaced stays until then"
        ));
    }
    // By the list and never by a path of the caller's.
    let kept = match kept_mail_disks::list(data_dir(&state), &id) {
        Ok(l) => l.into_iter().find(|k| k.name == name),
        Err(e) => return internal_error(e),
    };
    let Some(kept) = kept else {
        return Json(serde_json::json!({ "deleted": false })).into_response();
    };
    let in_place = [disk.clone(), vm_paths::kept(&disk)];
    let is_it = |p: &std::path::PathBuf| {
        std::fs::metadata(p).is_ok_and(|m| (m.dev(), m.ino()) == kept.file)
    };
    if in_place.iter().any(is_it) {
        return refused(format!("{name} is the mail disk that {id} has now"));
    }
    if !disk.is_file() {
        return refused(format!(
            "{id} has no mail disk now: {name} may be the last there is of its mail"
        ));
    }
    let Some(users) = state.disk_users.get() else {
        return answer(
            StatusCode::SERVICE_UNAVAILABLE,
            "this server can't tell yet whether the disk is in use",
        );
    };
    match users(&kept.path) {
        Ok(on) if on.is_empty() => {}
        Ok(on) => return refused(format!("{name} is in use ({})", on.join(", "))),
        Err(e) => return internal_error(e),
    }
    let gone = std::fs::remove_file(&kept.path).and_then(|()| {
        let own = kept.path.parent().unwrap_or(&kept.path);
        std::fs::File::open(own)?.sync_all()
    });
    if let Err(e) = gone
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return internal_error(e);
    }
    tracing::info!(project = %id, disk = %name, "a replaced mail disk was given up");
    Json(serde_json::json!({ "deleted": true })).into_response()
}

#[cfg(test)]
#[path = "mailbox_disks_tests.rs"]
mod tests;
