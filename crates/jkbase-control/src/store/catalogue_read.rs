//! Reading what is backed up when a row of ours can't be read: corrupt, or a newer server's.
//!
//! **One rule (P0-CAT-3): such a row costs its own thing's backups, and nothing else.**
//!
//! - **What lists many never fails for one.** Items ([`Store::live_backup_items`]) and projects
//!   ([`Store::projects_read`]) come as those that could be read *and* the ones that couldn't, and
//!   each caller says what becomes of these. Never nothing: the copy round fails their disk's copy,
//!   the owner's page can't tell, the operator is alerted.
//! - **What is asked of one item** (its row, its copies, its uploads) is that item's error alone:
//!   whoever goes over many catches it item by item.
//! - **It is never taken for "there is none"** where that would delete, retire, bill or start paid
//!   copies a second time. A delete still goes ahead: the item is queued for its retire note, and
//!   retired once its row can be read ([`Store::retire_queued`]). Until then its copies stay.
//!
//! What such a row still says of itself is believed: which thing it is of decides what it holds up.
//! One that says nothing at all may be the data disk's, which is paid for, so that waits. A database,
//! files or a mail disk get an item anew: more is copied than need be, and nothing goes uncopied.
//!
//! All or nothing are a restore ([`Store::list_backup_items`], or of the one kind it is about
//! [`Store::list_backup_items_of`]), whose operator must know what it can't see, and what sizes or
//! cleans up the host by the list of projects ([`Store::list_projects`]).

use super::backup_catalogue::{db_item_what, now_unix, project_items, read_item, retire_one};
use super::*;
use jkbase_backup::{ItemId, ItemKind};

/// An item whose row can't be read, and what that still says.
#[derive(Debug, Clone)]
pub struct UnreadItem {
    pub id: ItemId,
    pub kind: Option<ItemKind>,
    what: Option<String>,
    generation: Option<String>,
    retired: bool,
}

impl UnreadItem {
    /// `went_with`: the incarnation it was queued with for its retire note, if it was.
    fn of(id: ItemId, row: &[u8], went_with: Option<String>) -> Self {
        let row: serde_json::Value = serde_json::from_slice(row).unwrap_or_default();
        let text = |field| Some(row.get(field)?.as_str()?.to_string());
        let what: Option<String> = text("what");
        let named = |begins| what.as_ref().is_some_and(|w| w.starts_with(begins));
        let kind = (row.get("kind")).and_then(|k| ItemKind::deserialize(k).ok());
        let kind = kind.or(match () {
            _ if named(DATA_DISK) => Some(ItemKind::Disk),
            _ if named(MAIL_DISK) => Some(ItemKind::Mail),
            _ if named(&db_item_what("")) => Some(ItemKind::Database),
            _ => None,
        });
        Self {
            id,
            kind,
            what,
            generation: text("project_generation").or(went_with),
            retired: row.get("retired_unix").is_some_and(|t| t.is_u64()),
        }
    }

    /// It says nothing of what it is of.
    fn is_unknown(&self) -> bool {
        self.kind.is_none() && self.what.is_none()
    }

    /// Of the incarnation `generation`, or it doesn't say.
    fn may_be_of(&self, generation: Option<&str>) -> bool {
        let of = self.generation.as_deref();
        of.is_none_or(|g| Some(g) == generation)
    }

    /// What the retire queue keeps of it when `which` go: the incarnation it is of, if that is known. Or
    /// one that doesn't say would be held against whoever has the project's name next.
    pub(super) fn queued_as(&self, which: Which<'_>) -> Vec<u8> {
        let gone = match which {
            Which::All(generation) => generation,
            _ => None,
        };
        let of = self.generation.as_deref().or(gone);
        of.unwrap_or_default().as_bytes().to_vec()
    }

    /// Whether it is, or may be, one that goes with those that are `which`.
    pub(super) fn may_go_with(&self, which: Which<'_>) -> bool {
        !self.retired && (which.is_unread(self) || self.is_unknown())
    }

    /// Whether it may be a disk's item of the incarnation `generation`, retired or not.
    pub(super) fn may_bill(&self, generation: Option<&str>) -> bool {
        (self.kind == Some(ItemKind::Disk) || self.is_unknown()) && self.may_be_of(generation)
    }
}

/// Which of a project's items.
#[derive(Debug, Clone, Copy)]
pub enum Which<'a> {
    /// Every one: the project goes, which is this incarnation.
    All(Option<&'a str>),
    Kind(ItemKind),
    /// Of this kind, for this [`BackupItem::what`].
    Named(ItemKind, &'a str),
}

impl Which<'_> {
    pub(super) fn is(&self, item: &BackupItem) -> bool {
        match *self {
            Self::All(_) => true,
            Self::Kind(kind) => item.kind == kind,
            Self::Named(kind, what) => item.kind == kind && item.what == what,
        }
    }

    /// Whether a row that can't be read says it is one, as far as it says anything.
    fn is_unread(&self, item: &UnreadItem) -> bool {
        match (*self, &item.what) {
            (Self::All(_), _) => true,
            (Self::Named(_, what), Some(its)) => its == what,
            (Self::Kind(kind) | Self::Named(kind, _), _) => item.kind == Some(kind),
        }
    }
}

/// What there is of the one thing that was asked for.
#[derive(Debug)]
pub enum Found<'a> {
    One(ItemId, &'a BackupItem),
    /// There is an item, and its row can't be read.
    Unread(ItemId),
    None,
}

impl<'a> Found<'a> {
    /// The item, if there is one; an error if it can't be read.
    pub fn readable(self) -> Result<Option<(ItemId, &'a BackupItem)>> {
        match self {
            Self::One(id, row) => Ok(Some((id, row))),
            Self::Unread(id) => anyhow::bail!("the row of backup item {id} can't be read"),
            Self::None => Ok(None),
        }
    }
}

/// Items of a project: those that can be read, and those that can't.
#[derive(Debug, Default)]
pub struct Items {
    pub read: Vec<(ItemId, BackupItem)>,
    pub unread: Vec<UnreadItem>,
}

impl Items {
    /// Those of the incarnation `generation` that aren't retired. One that can't be read stays
    /// unless it says otherwise.
    pub(super) fn live(mut self, generation: Option<&str>) -> Self {
        let ours = |i: &BackupItem| Some(i.project_generation.as_str()) == generation;
        self.read
            .retain(|(_, i)| i.retired_unix.is_none() && ours(i));
        self.unread
            .retain(|u| !u.retired && u.may_be_of(generation));
        self
    }

    /// The first there is, one that can be read before one that can't.
    pub fn find(&self, which: Which<'_>) -> Found<'_> {
        if let Some((id, row)) = self.read.iter().find(|(_, i)| which.is(i)) {
            return Found::One(*id, row);
        }
        let unread = self.unread.iter().find(|u| which.is_unread(u));
        unread.map_or(Found::None, |u| Found::Unread(u.id))
    }

    /// The data disk's. One that says nothing of itself may be it: only one is ever paid for.
    pub fn disk(&self) -> Found<'_> {
        match self.find(Which::Kind(ItemKind::Disk)) {
            Found::None => (self.unread.iter().find(|u| u.is_unknown()))
                .map_or(Found::None, |u| Found::Unread(u.id)),
            found => found,
        }
    }

    /// Whether one of them may be anything's.
    pub fn any_unknown(&self) -> bool {
        self.unread.iter().any(UnreadItem::is_unknown)
    }
}

/// Every project there is.
#[derive(Debug, Default)]
pub struct Projects {
    pub read: Vec<Project>,
    /// The ids of those whose row can't be read.
    pub unread: Vec<String>,
}

/// `project_id`'s items, every incarnation, retired ones included.
pub(super) fn items_in(txn: &impl ReadTxn, project_id: &str) -> Result<Items> {
    let mut out = Items::default();
    let ids = project_items(txn, project_id)?;
    let items = txn.read_table(BACKUP_ITEMS)?;
    for id in ids {
        let Some(row) = items.get(id.to_hex().as_str())? else {
            continue;
        };
        match serde_json::from_slice(row.value()) {
            Ok(item) => out.read.push((id, item)),
            Err(_) => {
                let queued = txn.read_table(BACKUP_RETIRE_PENDING)?;
                let queued = queued.get(id.to_hex().as_str())?;
                let of = queued.and_then(|v| String::from_utf8(v.value().to_vec()).ok());
                let of = of.filter(|g| !g.is_empty());
                out.unread.push(UnreadItem::of(id, row.value(), of));
            }
        }
    }
    Ok(out)
}

/// Whether what `item` is of is gone for certain: its project's incarnation, its database or its mail disk.
/// An error if that can't be read.
fn is_gone(txn: &redb::WriteTransaction, item: &BackupItem) -> Result<bool> {
    let id = item.project_id.as_str();
    let generation = db_incarnation::current_generation(txn, id)?;
    if generation.as_ref() != Some(&item.project_generation) {
        return Ok(true);
    }
    let now = match item.kind {
        ItemKind::Database => {
            db_incarnation::current_in(txn, id)?.map(|d| db_item_what(&d.incarnation))
        }
        ItemKind::Mail => Store::plane_bound_in(txn, id)?.map(|p| mail_disk_what(&p.mbx_id)),
        ItemKind::Disk | ItemKind::Files => return Ok(false),
    };
    Ok(now.as_ref() != Some(&item.what))
}

impl Store {
    /// The items of `project` as it is now: neither a dropped thing's nor another incarnation's,
    /// which under the same name may have been another tenant's (P0-CAT-1). Each is checked by
    /// itself: a dropped database is of this incarnation, and an item missed by the delete
    /// that should have retired it is still not this project's.
    pub fn live_backup_items(&self, project: &Project) -> Result<Items> {
        let items = items_in(&self.db.begin_read()?, &project.id)?;
        Ok(items.live(project.generation.as_deref()))
    }

    /// As [`Self::list_backup_items`], those of `kind`. A row of another kind is no error though the rest of
    /// it can't be read: what is wrong with a project's mail must not stop its app's disk.
    pub fn list_backup_items_of(
        &self,
        project_id: &str,
        kind: ItemKind,
    ) -> Result<Vec<(ItemId, BackupItem)>> {
        let wanted = serde_json::to_value(kind)?;
        let txn = self.db.begin_read()?;
        let items = txn.open_table(BACKUP_ITEMS)?;
        let mut out = Vec::new();
        for id in project_items(&txn, project_id)? {
            let Some(row) = items.get(id.to_hex().as_str())? else {
                continue;
            };
            let what = || format!("the backup item {id}");
            let row: serde_json::Value = serde_json::from_slice(row.value()).with_context(what)?;
            if row.get("kind").is_none_or(|k| *k == wanted) {
                out.push((id, serde_json::from_value(row).with_context(what)?));
            }
        }
        Ok(out)
    }

    /// Every project. For what goes over them to back them up: the rest needs all or none
    /// ([`Self::list_projects`]).
    pub fn projects_read(&self) -> Result<Projects> {
        let txn = self.db.begin_read()?;
        let mut out = Projects::default();
        for entry in txn.open_table(PROJECTS)?.iter()? {
            let (id, row) = entry?;
            match serde_json::from_slice(row.value()) {
                Ok(project) => out.read.push(project),
                Err(_) => out.unread.push(id.value().to_string()),
            }
        }
        Ok(out)
    }

    /// `id`, queued for its retire note while its row couldn't be read, can be read now: retire it, if
    /// what it is of is gone indeed. When it was retired; `None` if it goes without a note
    /// ([`BackupItem::noted`]), or is live after all, and then not queued any more.
    pub fn retire_queued(&self, id: &ItemId) -> Result<Option<u64>> {
        let txn = self.db.begin_write()?;
        let row = read_item(&txn.open_table(BACKUP_ITEMS)?, id)?;
        let Some(row) = row.filter(|r| r.retired_unix.is_none()) else {
            return Ok(None);
        };
        let now = now_unix();
        let owes_note = is_gone(&txn, &row)? && retire_one(&txn, id, row, now)?;
        if !owes_note {
            txn.open_table(BACKUP_RETIRE_PENDING)?
                .remove(id.to_hex().as_str())?;
        }
        txn.commit()?;
        Ok(owes_note.then_some(now))
    }
}
