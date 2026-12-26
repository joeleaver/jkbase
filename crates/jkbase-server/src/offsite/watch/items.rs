//! What should be backed up and isn't as it should be, from the server's own list: the keeper
//! knows of a thing only once a copy of it arrived, so one never copied is unknown to it.
//!
//! **What should be:** the control store, every managed database, every object store, the data
//! disk of every project opted in, and whatever else has an item. Since when a thing goes without
//! any copy is remembered apart ([`KeeperState::uncopied`]): a database's item is made only when
//! its first copy starts.
//!
//! **A time still to come hides nothing** ([`is_to_come`]): such a thing is late at once.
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
use crate::objectstore_service::ObjectStoreService;
use anyhow::Result;
use jkbase_backup::report::{Alert, Subject};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::backup_status::{Problem, ProblemKind};
use jkbase_control::store::{
    Absence, BackupItem, CopySchedule, KeeperState, Project, Store, db_item_what, is_to_come,
};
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
    let mut unread = false;
    for project in store.list_projects()? {
        let owner = owner(project.tenant_id.as_deref(), &project.id);
        let looked = async {
            let things = things(store, svc, &project).await?;
            let mut found = Vec::new();
            for t in &things {
                let all = problems(store, t, state, &mut uncopied, now)?;
                // One opted in the old way has no item, and is no matter of the disk lanes'.
                let said = |p: &Problem| t.item.is_none() || expect.says(t.kind, p.what);
                found.extend(all.into_iter().filter(said));
            }
            anyhow::Ok((things.len() as u64, found))
        };
        match looked.await {
            Ok((n, found)) => {
                count += n;
                out.extend(found.into_iter().map(|p| (owner.clone(), p)));
            }
            Err(e) => {
                unread = true;
                error!(project = %project.id, error = %format!("{e:#}"),
                    "off-host backups: can't tell how the project's stand");
                let p = Problem {
                    what: ProblemKind::Unreadable,
                    project_id: Some(project.id.clone()),
                    kind: "unknown".into(),
                    item: None,
                    since_unix: None,
                };
                out.push((owner, p));
            }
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

async fn things<'a>(
    store: &Store,
    svc: Option<&ObjectStoreService>,
    project: &'a Project,
) -> Result<Vec<Thing<'a>>> {
    let generation = project.generation.as_deref().unwrap_or_default();
    let thing = |kind, what: &str, item| Thing {
        project,
        kind,
        item,
        key: format!("{}\0{generation}\0{what}", project.id),
    };
    let live = store.live_backup_items(project)?;
    let has = |kind| live.iter().any(|(_, i)| i.kind == kind);
    let mut out = Vec::new();
    if let Some(db) = store.db_incarnation(&project.id)? {
        let what = db_item_what(&db.incarnation);
        if !live.iter().any(|(_, i)| i.what == what) {
            out.push(thing(ItemKind::Database, &what, None));
        }
    }
    if let Some(svc) = svc {
        if !has(ItemKind::Files) && svc.root_in_use(&project.id).await? {
            out.push(thing(ItemKind::Files, FILES_ITEM, None));
        }
        let disks = svc.objectstore_dir().with_file_name("data-disks");
        if project.offsite_backup
            && !has(ItemKind::Disk)
            && disks.join(format!("{}.img", project.id)).try_exists()?
        {
            out.push(thing(ItemKind::Disk, "disk", None));
        }
    }
    for (id, row) in live {
        let what = row.what.clone();
        out.push(thing(row.kind, &what, Some((id, row))));
    }
    Ok(out)
}

fn problems(
    store: &Store,
    t: &Thing<'_>,
    state: &KeeperState,
    uncopied: &mut BTreeMap<String, u64>,
    now: u64,
) -> Result<Vec<Problem>> {
    let mut out = Vec::new();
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
    let Some((id, row)) = t.item.as_ref().filter(|_| state.key.is_some()) else {
        return Ok(out);
    };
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
    Ok(out)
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
            match store.get_backup_item(id)? {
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
