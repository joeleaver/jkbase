//! `GET /projects/{id}/backup`: what of a project is backed up off this server, how much of its
//! owner's limit is used, and whether files wait; `GET /projects/{id}/backup/waiting`: which,
//! a page at a time.
//!
//! Owner-or-operator only, as `slow_tier_usage`: a project that isn't the caller's answers the
//! same 404 as one that doesn't exist. The limit is the owner's, all its projects together, so
//! it tells of projects other than this one; whoever is ever let see a project without owning
//! it must not be shown it.
//!
//! Every read is of bounded cost, but may open the project's index: a tenant's are rationed
//! ([`AppState::backup_limiter`]), whichever of its projects they name, or none.

use super::*;
use crate::store::{
    BackupCopy, BackupItem, BackupUsage, CopySchedule, Found, Items, LedgerOwner, LimitLevel,
    Which, db_item_what,
};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::backup::{
    BackedUp, BackupLimit, BackupSummary, CopyTimes, LastCopy, WAITING_PAGE_DEFAULT,
    WAITING_PAGE_MAX, WaitingWhy,
};
use std::collections::BTreeSet;

pub(super) async fn get_project_backup(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let project = match readable(&state, &tenant, &id, &headers) {
        Ok(p) => p,
        Err(refused) => return refused.into_response(),
    };
    match summary(&state, &project, auth::timestamp()).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
pub(super) struct WaitingQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn get_project_backup_waiting(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<WaitingQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(refused) = readable(&state, &tenant, &id, &headers) {
        return refused.into_response();
    }
    let limit = q
        .limit
        .unwrap_or(WAITING_PAGE_DEFAULT)
        .clamp(1, WAITING_PAGE_MAX);
    let Some(os) = state.objectstore.as_ref() else {
        return Json(jkbase_common::backup::WaitingFilesPage::default()).into_response();
    };
    match os.backup_waiting(&id, q.cursor.as_deref(), limit).await {
        Ok(page) => Json(page).into_response(),
        Err(WaitingRefused::BadCursor) => bad_request("not a cursor this server gave"),
        Err(WaitingRefused::Failed(e)) => internal_error(e),
    }
}

/// `id`, if the caller may read its backup state now (module docs).
pub(super) fn readable(
    state: &AppState,
    tenant: &Tenant,
    id: &str,
    headers: &axum::http::HeaderMap,
) -> std::result::Result<Project, (StatusCode, Json<ErrorResponse>)> {
    let refuse = |status, error| Err((status, Json(ErrorResponse { error })));
    let is_admin = state.is_admin_request(headers);
    if !is_admin && !state.backup_limiter.try_take(&tenant.id) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "too many backup requests; try again in a moment".into(),
        );
    }
    match state.store.get_project(id) {
        Ok(Some(p)) if is_admin || p.tenant_id.as_deref() == Some(&tenant.id) => Ok(p),
        _ => refuse(StatusCode::NOT_FOUND, format!("project '{id}' not found")),
    }
}

/// What of a project's backups can't be read, for its owner; why goes to the log.
struct Unreadable<'a> {
    project: &'a str,
    kinds: BTreeSet<&'static str>,
}

impl<'a> Unreadable<'a> {
    const UNKNOWN: &'static str = "unknown";

    /// `live`'s. A mail disk's is told with the mailboxes ([`mail_backup`]).
    fn of(project: &'a str, live: &Items) -> Self {
        let mut out = Self {
            project,
            kinds: BTreeSet::new(),
        };
        for u in live
            .unread
            .iter()
            .filter(|u| u.kind != Some(ItemKind::Mail))
        {
            let row = Err::<(), _>(anyhow::anyhow!("the row of backup item {}", u.id));
            out.or_none(u.kind.map_or(Self::UNKNOWN, kind_name), row);
        }
        out
    }

    fn or_none<T>(&mut self, kind: &'static str, read: anyhow::Result<T>) -> Option<T> {
        read.map_err(|e| {
            tracing::warn!(project_id = %self.project, kind, error = %format!("{e:#}"),
                "backup state can't be read");
            self.kinds.insert(kind);
        })
        .ok()
    }

    /// Whether something of `kind` is among it, as far as can be told.
    fn may_be(&self, kind: ItemKind) -> bool {
        self.kinds.contains(kind_name(kind)) || self.kinds.contains(Self::UNKNOWN)
    }
}

/// The summary at `now`. What of it can't be read is said to be ([`BackupSummary::unreadable`]; of
/// the mailboxes, there), never "none", and hides nothing else. The files' figures failing leaves
/// them out, never at 0: "nothing waits" must be true when said.
async fn summary(state: &AppState, project: &Project, now: u64) -> anyhow::Result<BackupSummary> {
    let id = project.id.as_str();
    let files = match state.objectstore.as_ref() {
        Some(os) => os.backup_files(id).await,
        None => Ok(None),
    };
    let on = !matches!(files, Ok(None));
    let mut files = files.unwrap_or_else(|e| {
        tracing::warn!(project_id = %id, error = %e, "waiting files' figures unavailable");
        None
    });
    // Read after the files' figures: a copy they know of is in the catalogue by now.
    let live = state.store.live_backup_items(project)?;
    let mut unread = Unreadable::of(id, &live);
    let mut items = Vec::new();
    let mut last = LastGood::None;
    for (item, row) in live.read.iter().filter(|(_, i)| i.kind != ItemKind::Mail) {
        let Some((shown, good)) =
            unread.or_none(kind_name(row.kind), item_state(state, item, row, now))
        else {
            continue;
        };
        if row.kind == ItemKind::Files {
            last = good;
        }
        items.push(shown);
    }
    let shown = |items: &[BackedUp], kind| items.iter().any(|i| i.kind == kind_name(kind));
    if let Some(f) = files.as_mut() {
        let copy = &mut f.files.copy;
        let untold = !shown(&items, ItemKind::Files) && unread.may_be(ItemKind::Files);
        *copy = match untold && *copy != LastCopy::NoStore {
            true => LastCopy::Unknown,
            false => last_copy(*copy, last),
        };
    }
    let mut limit = None;
    if on {
        let has_store = files.is_none_or(|f| f.files.copy != LastCopy::NoStore);
        // Told from what the project has, not only from what a copy was tried of.
        if has_store && !shown(&items, ItemKind::Files) && !unread.may_be(ItemKind::Files) {
            items.push(uncopied(ItemKind::Files));
        }
        let db = unread.or_none(
            kind_name(ItemKind::Database),
            state.store.db_incarnation(id),
        );
        let what = db.flatten().map(|d| db_item_what(&d.incarnation));
        if let Some(what) = what
            && let Found::None = live.find(Which::Named(ItemKind::Database, &what))
            && !unread.may_be(ItemKind::Database)
        {
            items.push(uncopied(ItemKind::Database));
        }
        let owner = LedgerOwner::of(project.tenant_id.as_deref(), id);
        limit = unread.or_none("limit", state.store.backup_usage(owner, now));
    }
    let limit = limit.map(|u| {
        if let Some(f) = files.as_mut() {
            f.files.why = why(f.files.why, f.refused_bytes, &u);
        }
        let full = u.is_full();
        BackupLimit {
            used_bytes: u.used().bytes,
            used_files: u.used().files,
            replaced_bytes: u.tail.bytes,
            limit_bytes: u.limit.bytes,
            limit_files: u.limit.files,
            used_percent: u.percent(),
            full,
            full_since_unix: (full && u.state.level == LimitLevel::Full).then_some(u.state.since),
        }
    });
    items.sort_by(|a, b| a.kind.cmp(&b.kind));
    let disk = disk_backup::view(state, project, now).await;
    let disk = unread.or_none(kind_name(ItemKind::Disk), disk).flatten();
    let mail = mail_backup::view(state, project, on, now).map(mail_backup::for_owner);
    Ok(BackupSummary {
        project_id: id.to_string(),
        on,
        not_covered: [ItemKind::Mail, ItemKind::Disk]
            .map(kind_name)
            .into_iter()
            .filter(|k| !(on && *k == "mail"))
            .filter(|k| items.iter().all(|i| i.kind != *k))
            .filter(|k| !(on && unread.kinds.contains(k)))
            .map(str::to_string)
            .collect(),
        items,
        unreadable: unread.kinds.iter().map(|k| k.to_string()).collect(),
        limit,
        files: files.map(|f| f.files),
        disk,
        mail,
    })
}

/// Why files wait now, the sender's last word being `said`: that the limit holds them back only
/// if it would refuse what it refused then (`refused` sealed bytes), as copies may have expired
/// or the quota gone up since; and that it does if nothing fits, though no pass has said so
/// since a restart.
fn why(said: Option<WaitingWhy>, refused: Option<u64>, u: &BackupUsage) -> Option<WaitingWhy> {
    match said? {
        WaitingWhy::Queued | WaitingWhy::LimitReached => {
            Some(match u.refuses(refused.unwrap_or(1)) {
                true => WaitingWhy::LimitReached,
                false => WaitingWhy::Queued,
            })
        }
        other => Some(other),
    }
}

/// What good copies an item has, bad ones and ones no longer kept passed over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastGood {
    None,
    /// Some, but a newer one is of no use.
    Older,
    Newest,
}

/// Whether the last copy knows of every change, `sent` being the engine's word on the last one
/// sent, good or not.
fn last_copy(sent: LastCopy, good: LastGood) -> LastCopy {
    match (sent, good) {
        (LastCopy::NoStore, _) => LastCopy::NoStore,
        (_, LastGood::None) => LastCopy::Missing,
        (LastCopy::Current, LastGood::Older) => LastCopy::Behind,
        (sent, _) => sent,
    }
}

fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Database => "database",
        ItemKind::Mail => "mail",
        ItemKind::Disk => "disk",
        ItemKind::Files => "files",
    }
}

/// Something the project has that is to be copied, and no copy was ever begun of.
fn uncopied(kind: ItemKind) -> BackedUp {
    BackedUp {
        kind: kind_name(kind).into(),
        since_unix: None,
        nightly: None,
        hourly: None,
        newer_copy_bad: false,
        late: false,
        out_of_time: None,
    }
}

fn item_state(
    state: &AppState,
    id: &ItemId,
    item: &BackupItem,
    now: u64,
) -> anyhow::Result<(BackedUp, LastGood)> {
    // The next copy depends on it.
    if item.kind == ItemKind::Disk {
        state.store.unrecorded_upload(id, now)?;
    }
    let good = |schedule| state.store.good_backup_copy(id, schedule, now);
    let (nightly, hourly) = (good(CopySchedule::Nightly)?, good(CopySchedule::Hourly)?);
    let newest = state.store.latest_backup_copy(id, None, now)?;
    let found_bad = |c: &BackupCopy| c.verdict.is_some_and(|v| !v.good);
    let last = match (&newest, nightly.is_some() || hourly.is_some()) {
        (_, false) => LastGood::None,
        (Some(c), true) if !found_bad(c) && c.is_kept(now) => LastGood::Newest,
        _ => LastGood::Older,
    };
    let shown = BackedUp {
        kind: kind_name(item.kind).into(),
        since_unix: Some(item.created_unix),
        nightly: nightly.as_ref().map(times),
        hourly: hourly.as_ref().map(times),
        newer_copy_bad: newest.as_ref().is_some_and(found_bad),
        late: state.store.nightly_age(id, item, now)?.late,
        out_of_time: item.out_of_time,
    };
    Ok((shown, last))
}

pub(super) fn times(c: &BackupCopy) -> CopyTimes {
    CopyTimes {
        data_unix: c.taken_unix,
        finished_unix: c.sent_unix,
        checked_unix: c.verdict.as_ref().map(|v| v.checked_unix),
    }
}
