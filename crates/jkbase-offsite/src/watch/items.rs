//! What should be backed up and isn't as it should be, from the server's own list: the keeper
//! knows of a thing only once a copy of it arrived, so one never copied is unknown to it.
//!
//! **What should be:** the control store, every managed database, every object store, every
//! mail VM's disk, the data disk whose backups are on (that IS its item), and whatever else has an
//! item. Since when a thing goes without any copy is remembered apart ([`KeeperState::uncopied`]): a
//! database's item is made only when its first copy starts.
//!
//! **A time still to come hides nothing** ([`is_to_come`]): such a thing is late at once.
//!
//! **What can't be read is a problem of its own** ([`ProblemKind::Unreadable`]), naming the project and, if
//! it is known, the item: nobody can say then whether that is backed up. It hides nothing else, of
//! that project's either (P0-CAT-3). A deleted thing's too: its copies stay until it can be read.
//!
//! **An item the keeper names and our catalogue doesn't** is told of as that
//! ([`ProblemKind::NotInCatalogue`]), never as something of ours. After an older control store is
//! restored, whatever was first copied since is such a one, and its data may exist nowhere else;
//! or somebody else writes to the bucket. Only a person can tell, so it stays an alert until the
//! config sets it aside *as of its newest copy*. If another copy arrives it is an alert again as soon
//! as the keeper has anything to say of it, at the latest two days after, when no newer one came.

use super::super::files_copy::FILES_ITEM;
use super::super::late_copies::{LATE_AFTER_SECS, note_due};
use super::SetAside;
use anyhow::{Result, anyhow};
use jkbase_backup::report::{Alert, Subject};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::backup_status::{Problem, ProblemKind};
use jkbase_control::store::{
    Absence, BackupItem, CopySchedule, Found, KeeperState, Project, Store, Which, db_item_what,
    is_to_come, mail_disk_what,
};
use jkbase_storage::objectstore_service::ObjectStoreService;
use std::collections::BTreeMap;
use tracing::{error, warn};

/// No copy found good for this long.
pub(super) const NO_GOOD_AFTER_SECS: u64 = 10 * 24 * 60 * 60;

/// A problem and whose it is: an owner's many must not hide another's few.
pub(super) type Owned = (String, Problem);

pub(super) const PLATFORM: &str = "platform";
/// Whose the items are that the catalogue doesn't know.
pub(super) const NOBODY: &str = "nobody";

pub(super) struct Looked {
    /// How many things should be backed up.
    pub(super) items: u64,
    pub(super) problems: Vec<Owned>,
    /// Of the items not in the catalogue, how many the config sets aside.
    pub(super) set_aside: u64,
}

/// What the config says of what should be there.
#[derive(Clone, Copy)]
pub(super) struct Expect<'a> {
    pub(super) aside: &'a SetAside,
    /// For how many seconds data disks have been copied. Switched off, those with backups on get no
    /// more copies: that is no lateness, nor is it once they are on again, until a copy has had its
    /// time. The copies there are are watched as before.
    pub(super) disks_for: Option<u64>,
}

impl Expect<'_> {
    /// Whether `what` may be said of an item of `kind`.
    fn says(&self, kind: ItemKind, what: ProblemKind) -> bool {
        use ProblemKind::{NeverCopied, NoGoodCopy, NoNewCopy};
        let limit = match what {
            NeverCopied | NoNewCopy => LATE_AFTER_SECS,
            NoGoodCopy => NO_GOOD_AFTER_SECS,
            _ => return true,
        };
        kind != ItemKind::Disk || self.disks_for.is_some_and(|on| on >= limit)
    }
}

struct Thing<'a> {
    project: &'a Project,
    kind: ItemKind,
    item: Option<(ItemId, BackupItem)>,
    /// Its key in [`KeeperState::uncopied`].
    key: String,
}

/// How long something has lasted at `now`, `since` then: at least `limit`, or nobody can say.
pub(super) fn over(since: u64, limit: u64, now: u64) -> bool {
    is_to_come(since, now) || now.saturating_sub(since) >= limit
}

/// What should be backed up, and what is wrong with it.
pub(super) async fn look(
    store: &Store,
    svc: Option<&ObjectStoreService>,
    state: &mut KeeperState,
    expect: Expect<'_>,
    now: u64,
) -> Result<Looked> {
    if let Some(svc) = svc
        && let Err(e) = note_due(store, svc).await
    {
        warn!(error = %format!("{e:#}"), "off-host backups: couldn't note which copies are due");
    }
    let (mut count, mut out, mut uncopied) =
        (0, control_store(store, state, now)?, BTreeMap::new());
    let projects = store.projects_read()?;
    let mut unread = !projects.unread.is_empty();
    for id in &projects.unread {
        error!(project = %id, "off-host backups: the project's row can't be read: nothing of it is backed up");
        out.push((owner(None, id), unreadable(id, "project", None)));
    }
    for project in &projects.read {
        let (n, found) = project_look(store, svc, project, state, &mut uncopied, expect, now).await;
        count += n;
        unread |= found.iter().any(|p| p.what == ProblemKind::Unreadable);
        let owner = owner(project.tenant_id.as_deref(), &project.id);
        out.extend(found.into_iter().map(|p| (owner.clone(), p)));
    }
    for id in store.pending_retire_notes()? {
        let told = |(_, p): &Owned| p.item.as_ref() == Some(&id.to_hex());
        if store.get_backup_item(&id).is_err() && !out.iter().any(told) {
            let p = Problem {
                project_id: None,
                ..unreadable("", "unknown", Some(&id))
            };
            out.push((PLATFORM.to_string(), p));
        }
    }
    // Before the object stores are served, or with a project unread, one not seen isn't gone.
    if svc.is_none() || unread {
        for (key, since) in std::mem::take(&mut state.uncopied) {
            uncopied.entry(key).or_insert(since);
        }
    }
    state.uncopied = uncopied;
    let set_aside = keepers(store, state, expect, &mut out)?;
    Ok(Looked {
        items: count,
        problems: out,
        set_aside,
    })
}

/// How many things of `project`'s should be backed up, and what is wrong with them.
async fn project_look(
    store: &Store,
    svc: Option<&ObjectStoreService>,
    project: &Project,
    state: &KeeperState,
    uncopied: &mut BTreeMap<String, u64>,
    expect: Expect<'_>,
    now: u64,
) -> (u64, Vec<Problem>) {
    let mut unread = Unread {
        project: &project.id,
        found: Vec::new(),
    };
    let (things, items) = things(store, svc, project, &mut unread).await;
    let mut out = Vec::new();
    for t in &things {
        let mut its = Vec::new();
        let item = t.item.as_ref().map(|(id, _)| id);
        let looked = problems(store, t, state, uncopied, now, &mut its);
        unread.or_none(kind_name(t.kind), item, looked);
        out.extend(its.into_iter().filter(|p| expect.says(t.kind, p.what)));
    }
    // Its items of before too: with one that can't be read, what the owner pays isn't known.
    let billed = store.disk_billed(project, now);
    if billed.is_err() && !["disk", "unknown"].iter().any(|k| unread.has(k)) {
        unread.or_none(kind_name(ItemKind::Disk), None, billed);
    }
    out.extend(unread.found);
    (items, out)
}

/// What of a project's can't be read.
struct Unread<'a> {
    project: &'a str,
    found: Vec<Problem>,
}

impl Unread<'_> {
    fn or_none<T>(&mut self, kind: &str, item: Option<&ItemId>, read: Result<T>) -> Option<T> {
        read.map_err(|e| {
            error!(project = %self.project, kind, error = %format!("{e:#}"),
                "off-host backups: can't tell how the project's stand");
            self.found.push(unreadable(self.project, kind, item));
        })
        .ok()
    }

    fn has(&self, kind: &str) -> bool {
        self.found.iter().any(|p| p.kind == kind)
    }
}

fn unreadable(project: &str, kind: &str, item: Option<&ItemId>) -> Problem {
    Problem {
        what: ProblemKind::Unreadable,
        project_id: Some(project.into()),
        kind: kind.into(),
        item: item.map(ItemId::to_hex),
        since_unix: None,
    }
}

fn owner(tenant: Option<&str>, project: &str) -> String {
    tenant.map_or_else(|| format!("p:{project}"), |t| format!("t:{t}"))
}

fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Database => "database",
        ItemKind::Mail => "mail",
        ItemKind::Disk => "disk",
        ItemKind::Files => "files",
    }
}

/// What of `project`'s should be backed up that can be read, and how many things there are in all. What
/// can't be read of them takes no other's alerts with it.
async fn things<'a>(
    store: &Store,
    svc: Option<&ObjectStoreService>,
    project: &'a Project,
    unread: &mut Unread<'_>,
) -> (Vec<Thing<'a>>, u64) {
    let generation = project.generation.as_deref().unwrap_or_default();
    let thing = |kind, what: &str, item| Thing {
        project,
        kind,
        item,
        key: format!("{}\0{generation}\0{what}", project.id),
    };
    let live = store.live_backup_items(project);
    let Some(live) = unread.or_none("unknown", None, live) else {
        return (Vec::new(), 0);
    };
    for u in &live.unread {
        let row = Err::<(), _>(anyhow!("the row of backup item {} can't be read", u.id));
        unread.or_none(u.kind.map_or("unknown", kind_name), Some(&u.id), row);
    }
    let has = |which: Which<'_>| !matches!(live.find(which), Found::None);
    let mut out = Vec::new();
    let db = store.db_incarnation(&project.id);
    let db = unread.or_none(kind_name(ItemKind::Database), None, db);
    if let Some(what) = db.flatten().map(|db| db_item_what(&db.incarnation))
        && !has(Which::Named(ItemKind::Database, &what))
    {
        out.push(thing(ItemKind::Database, &what, None));
    }
    // Its item is made when the job first looks; without the job nothing else would say so.
    let plane = store.mailbox_plane(&project.id);
    let plane = unread.or_none(kind_name(ItemKind::Mail), None, plane);
    let plane = plane.flatten().filter(|p| p.had_disk());
    if let Some(what) = plane.map(|p| mail_disk_what(&p.mbx_id))
        && !has(Which::Named(ItemKind::Mail, &what))
    {
        out.push(thing(ItemKind::Mail, &what, None));
    }
    if let Some(svc) = svc
        && !has(Which::Kind(ItemKind::Files))
    {
        let in_use = svc.root_in_use(&project.id).await;
        if unread.or_none(kind_name(ItemKind::Files), None, in_use) == Some(true) {
            out.push(thing(ItemKind::Files, FILES_ITEM, None));
        }
    }
    let n = live.unread.len();
    for (id, row) in live.read {
        let what = row.what.clone();
        out.push(thing(row.kind, &what, Some((id, row))));
    }
    let n = (out.len() + n) as u64;
    (out, n)
}

/// Adds to `out` what is wrong with `t`; an error if not all of that can be told.
fn problems(
    store: &Store,
    t: &Thing<'_>,
    state: &KeeperState,
    uncopied: &mut BTreeMap<String, u64>,
    now: u64,
    out: &mut Vec<Problem>,
) -> Result<()> {
    let mut add = |what, since: u64| {
        out.push(Problem {
            what,
            project_id: Some(t.project.id.clone()),
            kind: kind_name(t.kind).into(),
            item: t.item.as_ref().map(|(id, _)| id.to_hex()),
            since_unix: (!is_to_come(since, now)).then_some(since),
        });
    };
    let age = match &t.item {
        Some((id, row)) => Some(store.nightly_age(id, row, now)?),
        None => None,
    };
    if age.is_none_or(|a| a.last_unix.is_none()) {
        let due = t.item.as_ref().map_or(now, |(_, row)| row.created_unix);
        let since = *state.uncopied.get(&t.key).unwrap_or(&due);
        uncopied.insert(t.key.clone(), since);
        if over(since, LATE_AFTER_SECS, now) {
            add(ProblemKind::NeverCopied, since);
        }
    } else if let Some(a) = age.filter(|a| a.late) {
        add(ProblemKind::NoNewCopy, a.since_unix);
    }
    let Some((id, row)) = &t.item else {
        return Ok(());
    };
    // What its copies need to go on: the newest alone may be readable.
    if matches!(t.kind, ItemKind::Disk | ItemKind::Mail) {
        store.list_backup_copies(id)?;
        store.unrecorded_upload(id, now)?;
    }
    if state.key.is_none() {
        return Ok(());
    }
    if let Some(c) = store.newest_checked_copy(id, false, now)?
        && let Some(v) = c.verdict.filter(|v| !v.good)
    {
        add(ProblemKind::BadCopy, v.checked_unix);
    }
    let newest = store.latest_backup_copy(id, Some(CopySchedule::Nightly), now)?;
    if let Some(gone) = newest.and_then(|c| c.absent) {
        add(missing(gone.why), gone.since_unix);
    }
    // One never copied has said so already.
    let good = store.newest_checked_copy(id, true, now)?;
    let since = good.map_or(row.created_unix.max(state.on_since), |c| c.sent_unix);
    if age.is_some_and(|a| a.last_unix.is_some()) && over(since, NO_GOOD_AFTER_SECS, now) {
        add(ProblemKind::NoGoodCopy, since);
    }
    Ok(())
}

fn missing(why: Absence) -> ProblemKind {
    match why {
        Absence::Gone => ProblemKind::CopyGone,
        Absence::MayBeGone | Absence::FileMissing => ProblemKind::CopyInDoubt,
    }
}

fn control_store(store: &Store, state: &KeeperState, now: u64) -> Result<Vec<Owned>> {
    let mut out = Vec::new();
    let mut add = |what, since: u64| {
        let p = Problem {
            what,
            project_id: None,
            kind: "control-store".into(),
            item: None,
            since_unix: (!is_to_come(since, now)).then_some(since),
        };
        out.push((PLATFORM.to_string(), p));
    };
    let sent = store.control_store_sent_unix()?;
    let since = sent.unwrap_or(state.on_since);
    if over(since, LATE_AFTER_SECS, now) {
        let what = match sent {
            Some(_) => ProblemKind::NoNewCopy,
            None => ProblemKind::NeverCopied,
        };
        add(what, since);
    }
    if state.key.is_some() {
        if let Some(bad) = state.control_bad_unix {
            add(ProblemKind::BadCopy, bad);
        }
        if let Some(gone) = state.control_newest.as_ref().and_then(|n| n.absent) {
            add(missing(gone.why), gone.since_unix);
        }
        let since = state.control_good_unix.unwrap_or(state.on_since);
        if over(since, NO_GOOD_AFTER_SECS, now) {
            add(ProblemKind::NoGoodCopy, since);
        }
    }
    Ok(out)
}

/// Add what the keeper's last report says of single things and the server didn't find itself:
/// where the two differ, the provider may not hold what the server sent. Returns how many items
/// `expect` sets aside.
fn keepers(
    store: &Store,
    state: &KeeperState,
    expect: Expect<'_>,
    out: &mut Vec<Owned>,
) -> Result<u64> {
    let Some(last) = &state.last else {
        return Ok(0);
    };
    // Each with when its newest copy arrived, which the keeper says once that is two days ago.
    let mut unknown = BTreeMap::<ItemId, Option<u64>>::new();
    for alert in &last.alerts {
        let (subject, what, since_unix) = match alert {
            Alert::NoNewCopy { subject, last_unix } => {
                (subject, ProblemKind::NoNewCopy, Some(*last_unix))
            }
            Alert::NoGoodCopy {
                subject,
                last_good_unix,
            } => (subject, ProblemKind::NoGoodCopy, *last_good_unix),
            Alert::BadCopy { subject, .. } => (subject, ProblemKind::BadCopy, None),
            Alert::NoteIgnored { subject } => (subject, ProblemKind::CopiedAfterDelete, None),
            Alert::Keeper { .. } => continue,
        };
        let mut p = Problem {
            what,
            project_id: None,
            kind: "control-store".into(),
            item: None,
            since_unix,
        };
        let mut whose = PLATFORM.to_string();
        if let Subject::Item(id) = subject {
            p.item = Some(id.to_hex());
            let row = match store.get_backup_item(id) {
                Ok(row) => row,
                // Whose it is can't be told, and that it is retired can't either: said, not dropped.
                Err(_) => {
                    p.kind = "unknown".into();
                    out.push((whose, p));
                    continue;
                }
            };
            match row {
                // Its copies are to end, but for some still arriving.
                Some(row)
                    if row.retired_unix.is_some() && what != ProblemKind::CopiedAfterDelete =>
                {
                    continue;
                }
                Some(row) if !expect.says(row.kind, what) => continue,
                Some(row) => {
                    whose = owner(row.tenant_id.as_deref(), &row.project_id);
                    p.kind = kind_name(row.kind).into();
                    p.project_id = Some(row.project_id);
                }
                None => {
                    let newest = unknown.entry(*id).or_default();
                    if what == ProblemKind::NoNewCopy {
                        *newest = since_unix;
                    }
                    continue;
                }
            }
        }
        let same = |(_, o): &Owned| (o.what, &o.kind, &o.item) == (p.what, &p.kind, &p.item);
        if !out.iter().any(same) {
            out.push((whose, p));
        }
    }
    let mut set_aside = 0;
    for (id, newest) in unknown {
        if newest.is_some_and(|t| expect.aside.contains(&(id, t))) {
            set_aside += 1;
            continue;
        }
        let p = Problem {
            what: ProblemKind::NotInCatalogue,
            project_id: None,
            kind: "unknown".into(),
            item: Some(id.to_hex()),
            since_unix: newest,
        };
        out.push((NOBODY.to_string(), p));
    }
    Ok(set_aside)
}

#[cfg(test)]
#[path = "items_tests.rs"]
mod tests;
