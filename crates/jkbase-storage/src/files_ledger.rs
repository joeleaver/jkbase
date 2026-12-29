//! The segment sender's side of the backup ledger (`jkbase_control::store::backup_ledger`):
//! what a project's copies name off-host, the tail of sent files nothing names any more, and
//! the reservation each send holds while its bytes are in flight.
//!
//! **Order** (P0-LED-1): an outbox row reaches the tail BEFORE the named total drops, and a
//! reservation is given back only WITH the named total's growth, in one transaction
//! ([`Held::settle`]), or after. A crash in between counts a file twice, never not at all: the
//! limit only ever errs toward refusing a send, and every byte the provider locks is counted
//! until its lock runs out.
//!
//! **Letting go** (P0-LED-2): a version's uploads are in neither the named total nor the outbox
//! until it is named. However the sender lets go of one without naming it (a delete's drain, an
//! error, a failed send), [`let_go`] counts each of its files, sent or in flight, in the tail by
//! file id before its booking goes. **What that counts too much:** a file that never arrived is
//! in the tail until the provider is sure to have none of it ([`take_back`]); one of which it never
//! told, or that is named after all, for as long as a lock would last. After a crash that is what
//! was under way: one version's files, or one group's, 16 files and 8 MB at most
//! (`offsite::send_group`). After a failure or a drain it is only the uploads that failed or were
//! cut off. Never too little. Whatever a crash left uncounted is found again from the engine: by
//! the incarnation's first pass ([`sweep_page`], after the journal is resolved) or, for a deleted
//! one, by [`count_all`] before its root is removed.

use anyhow::{Context, Result, bail};
use jkbase_control::store::{LedgerOwner, Reserve, Store, TailEntry, Usage};
use jkbase_objectstore::{BackupCopyReader, BackupJob, ObjectStore, UnnamedSegment};
use tracing::warn;

/// Outbox rows moved to the tail per index read.
pub const DRAIN: usize = if cfg!(any(test, feature = "test-support")) {
    8
} else {
    256
};
/// Most outbox reads in one hand-over. A tenant deleting faster than this drains leaves the
/// rest for the next hand-over, and the named total waits with them (see [`hand_over`]).
pub const MAX_DRAINS: usize = if cfg!(any(test, feature = "test-support")) {
    2
} else {
    64
};
/// `segment_sent` rows per sweep page, and journal rows per page of [`count_all`].
pub const SWEEP: usize = 4_096;

const GONE: &str = "the project was deleted or recreated during the pass";

/// The incarnation a pass sends for: read under the gate, carried by every ledger write so a
/// stale pass can't book onto a recreated slug.
#[derive(Debug, Clone)]
pub struct Incarnation {
    pub id: String,
    pub generation: String,
    pub tenant: Option<String>,
}

impl Incarnation {
    pub fn owner(&self) -> LedgerOwner<'_> {
        LedgerOwner::of(self.tenant.as_deref(), &self.id)
    }

    pub fn tag(&self) -> String {
        format!("{}\0{}", self.id, self.generation)
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A send's booking against its owner's limit, given back however the send ends: dropped on
/// error and on a delete's drain, and with the named total on success ([`Held::settle`]).
pub struct Held<'a> {
    control: &'a Store,
    owner: LedgerOwner<'a>,
    bytes: u64,
    files: u64,
}

impl<'a> Held<'a> {
    /// Book `bytes` and `files` for `owner`, or `None` if they don't fit: the ledger has
    /// recorded the refusal (and any level change) itself.
    pub fn take(
        control: &'a Store,
        owner: LedgerOwner<'a>,
        bytes: u64,
        files: u64,
    ) -> Result<Option<Self>> {
        Ok(
            match control.reserve_backup(owner, bytes, files, now_unix())? {
                Reserve::Granted => Some(Self {
                    control,
                    owner,
                    bytes,
                    files,
                }),
                Reserve::Refused => None,
            },
        )
    }

    /// [`Self::take`] for a group: all of `ask`, or `None` and nothing recorded, as its oldest file
    /// may fit alone.
    pub fn take_together(
        control: &'a Store,
        owner: LedgerOwner<'a>,
        ask: Usage,
    ) -> Result<Option<Self>> {
        let booked = control.reserve_backup_together(owner, ask, now_unix())?;
        // Not made for a refusal: dropped, it would give back what it never had.
        Ok((booked == Reserve::Granted).then(|| Self {
            control,
            owner,
            bytes: ask.bytes,
            files: ask.files,
        }))
    }
}

impl Held<'_> {
    /// Keep the booking: what it covers couldn't be counted. It stays until the next start
    /// resets it, when the first pass (or the delete) counts the files from the engine.
    pub fn keep(self) {
        std::mem::forget(self);
    }

    /// `inc`'s named total is now `named`, this send's version in it: set it and give the booking
    /// back at once. Without one the old total grows by the booking. Returns whether it moved. On
    /// an error neither is done, and the booking is kept.
    fn settle(self, inc: &Incarnation, named: Option<(u64, u64)>) -> Result<bool> {
        let booked = Usage {
            bytes: self.bytes,
            files: self.files,
        };
        let set = self.control.settle_backup_send(
            (&inc.id, &inc.generation),
            named.map(|(bytes, files)| Usage { bytes, files }),
            self.owner,
            booked,
            now_unix(),
        );
        self.keep(); // given back in there, or to stay
        set?.context(GONE)
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Err(e) = self
            .control
            .release_backup(self.owner, self.bytes, self.files, now_unix())
        {
            // Left booked until the next start resets it: refuses early, never over-sends.
            warn!(error = %e, "off-host files: giving back a reservation failed");
        }
    }
}

/// Count `files` in `inc`'s tail by file id, at `now`. `true` if any was new.
pub fn count_files(
    control: &Store,
    inc: &Incarnation,
    files: &[(String, UnnamedSegment)],
    now: u64,
) -> Result<bool> {
    if files.is_empty() {
        return Ok(false);
    }
    let entries: Vec<_> = files
        .iter()
        .map(|(id, r)| TailEntry {
            file_id: id,
            bytes: r.sealed_bytes,
            sent_unix: r.sent_unix,
        })
        .collect();
    match control.add_backup_tail(&inc.id, &inc.generation, &entries, now)? {
        Some(n) => Ok(n > 0),
        None => bail!(GONE),
    }
}

/// Take `files` (file id, and the bytes journalled for each), which the provider never got, back out
/// of `inc`'s tail. `true` if any was in it.
pub fn take_back(
    control: &Store,
    inc: &Incarnation,
    files: &[(&str, u64)],
    now: u64,
) -> Result<bool> {
    if files.is_empty() {
        return Ok(false);
    }
    match control.take_back_tail(&inc.id, &inc.generation, files, now)? {
        Some(n) => Ok(n > 0),
        None => bail!(GONE),
    }
}

/// The sender lets go of `jobs` without naming them (module docs): their files, sent or in flight,
/// to the tail, then what the engine can release to the outbox, then the outbox and the named
/// total (a version named just before the cut, or sent with them, lands there), and with it `held`,
/// their booking if they have one, is given back. Each step is one commit for all of them.
/// `Ok(changed)`; on an error the booking is kept.
pub async fn let_go(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    jobs: &[BackupJob],
    held: Option<Held<'_>>,
) -> Result<bool> {
    let now = now_unix();
    let count = async {
        if jobs.is_empty() {
            return Ok(false);
        }
        let mut uploads = Vec::new();
        for job in jobs {
            uploads.extend(store.job_uploads(job, now).await?);
        }
        let counted = count_files(control, inc, &uploads, now)?;
        store.release_jobs(jobs).await?;
        anyhow::Ok(counted)
    };
    match count.await {
        Ok(counted) => Ok(hand_over_sent(control, store, inc, held).await? | counted),
        Err(e) => {
            if let Some(h) = held {
                h.keep();
            }
            Err(e)
        }
    }
}

/// One page of the sweep, `rows` sent files after segment `after`: orphans to the outbox, live
/// versions' unnamed files to the tail. Returns where the next page starts (`None`: done) and
/// whether the ledger changed. Only with no send in flight.
pub async fn sweep_page(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    after: Option<&str>,
    rows: usize,
) -> Result<(Option<String>, bool)> {
    let page = store.settle_uploads(after, rows).await?;
    let counted = count_files(control, inc, &page.unnamed, now_unix())?;
    Ok((page.next, counted))
}

/// The delete's step before `project_id`'s root goes (P0-LED-2): [`count_all`] for the
/// incarnation its tombstone names. Nothing to do without one: a root with neither row nor
/// tombstone (the create-time purge, the boot sweep of orphans) outlived a delete from before
/// tombstones, and a tombstone without a generation one from before generations; the sender
/// never sends for either (it sends only under a registered generation). `now`: the counting
/// time (the server's clock; a test's own).
pub async fn count_deleted(
    control: &Store,
    store: &ObjectStore,
    project_id: &str,
    now: u64,
) -> Result<()> {
    let Some(tomb) = control.get_project_tombstone(project_id)? else {
        return Ok(());
    };
    let Some(generation) = tomb.generation else {
        return Ok(());
    };
    let inc = Incarnation {
        id: project_id.to_string(),
        generation,
        tenant: tomb.tenant_id,
    };
    count_all(control, store, &inc, now).await
}

/// Before a deleted incarnation's root is removed, under its drained gate: every off-host file
/// its index still knows of and the ledger may not (journalled uploads at their journalled
/// size, unnamed sent files, the outbox, a named total above the retired one) is counted. The
/// ledger dedupes by file id, so a repeat after a crash adds nothing. A journalled upload counts
/// from `now`, not its journalled start: its lock starts when it completes, which under a
/// drained gate it has by now or never will.
async fn count_all(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    now: u64,
) -> Result<()> {
    let mut after: Option<String> = None;
    loop {
        let page = store.pending_sends(after.as_deref(), SWEEP).await?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        let files: Vec<_> = page
            .iter()
            .map(|p| {
                let u = UnnamedSegment {
                    segment: p.segment.clone(),
                    sealed_bytes: p.sealed_size,
                    files: 1,
                    sent_unix: now,
                };
                (p.file_id.clone(), u)
            })
            .collect();
        count_files(control, inc, &files, now)?;
    }
    let mut after: Option<String> = None;
    loop {
        let (next, _) = sweep_page(control, store, inc, after.as_deref(), SWEEP).await?;
        match next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    while !drain_outbox(control, store, inc).await?.1 {}
    named_total(control, store, inc).await?;
    Ok(())
}

/// A hand restore replaced `inc`'s root: count in the tail every off-host file the replaced
/// index at `old_root` knew of and the restored one doesn't name (`kept`, file ids), from `now`:
/// what a sent row says of when isn't read, so a lock is counted long, never short. The server
/// is down, so nothing changes under it, and the ledger dedupes a repeat by file id.
pub async fn count_replaced(
    control: &Store,
    old_root: &std::path::Path,
    kept: &std::collections::HashSet<String>,
    inc: &Incarnation,
    now: u64,
) -> Result<()> {
    let left = |segment: &str, file_id: &str, sealed_bytes: u64| {
        let u = UnnamedSegment {
            segment: segment.to_string(),
            sealed_bytes,
            files: 1,
            sent_unix: now,
        };
        (!kept.contains(file_id)).then(|| (file_id.to_string(), u))
    };
    {
        // The index's own sent rows; the reader's lock goes before the store opens the file.
        let sent = BackupCopyReader::open(&ObjectStore::index_path(old_root))?;
        let mut after: Option<String> = None;
        loop {
            let page = sent.parts(after.as_deref(), SWEEP)?;
            let Some(last) = page.last() else { break };
            after = Some(last.segment.clone());
            let files: Vec<_> = page
                .iter()
                .filter_map(|p| left(&p.segment, &p.sent.file_id, p.sent.sealed_size))
                .collect();
            count_files(control, inc, &files, now)?;
        }
    }
    let store = ObjectStore::open(old_root)?;
    let mut after: Option<String> = None;
    loop {
        let page = store.pending_sends(after.as_deref(), SWEEP).await?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        let files: Vec<_> = page
            .iter()
            .filter_map(|p| left(&p.segment, &p.file_id, p.sealed_size))
            .collect();
        count_files(control, inc, &files, now)?;
    }
    while !drain_outbox(control, &store, inc).await?.1 {}
    Ok(())
}

/// Bytes and files off-host that a replaced root at `old_root` may alone have known of, when its
/// index can't be read to say.
///
/// `held` is the ledger's own account from before the exchange ([`Store::backup_held`]): all the
/// index named or had yet to hand over. It misses what a send cut off by a crash had uploaded, once
/// the next start dropped its booking; those are sealed copies of segments still on disk, so
/// every one there the restored index doesn't name (`kept`, segment ids) counts too. Files both
/// indexes name count twice until the lock runs out.
///
/// **Never less than is locked (P0-LED), but for one case:** a crash cuts off a send, the next
/// start drops its booking, and its object is deleted or overwritten (the segment files go too)
/// before that start's passes have resolved and swept the project. Only the index knew of those
/// uploads then: if it breaks before they are swept, they are counted nowhere until their lock runs
/// out. At most what one send had uploaded, per such crash: one version's files, or those of one
/// group of small ones (`offsite::send_group`: 16 files, 8 MB).
pub fn unread_bound(
    old_root: &std::path::Path,
    kept: &std::collections::HashSet<String>,
    held: Usage,
) -> Result<Usage> {
    let mut on_disk = Usage::default();
    ObjectStore::local_segments(old_root, |id, size| {
        if !kept.contains(id) {
            on_disk = on_disk.plus(Usage {
                bytes: jkbase_seal::sealed_len(size).unwrap_or(u64::MAX),
                files: 1,
            });
        }
    })?;
    Ok(held.plus(on_disk))
}

/// Move `store`'s outbox to the tail of `inc`, then set its named total ([`drained_total`]).
/// `Ok(changed)`: whether the tail or the named total moved.
pub async fn hand_over(control: &Store, store: &ObjectStore, inc: &Incarnation) -> Result<bool> {
    let (named, counted) = drained_total(control, store, inc).await?;
    Ok(match named {
        Some(named) => set_named(control, inc, named)? | counted,
        None => counted,
    })
}

/// [`hand_over`] after a version was sent or let go of, and `held`, its booking if it needed one,
/// given back with the named total that now counts it, in one commit. With outbox rows left over
/// the old total takes the booking over, too high until a later hand-over empties the outbox (a
/// deleted project's: until the lock ends). On an error the booking is kept, as the total may not
/// have grown (P0-LED-1). A crash between naming and this drops the booking at the next start; the
/// total set there counts the version, unless the outbox was that long: then the first one that
/// empties it.
pub async fn hand_over_sent(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    held: Option<Held<'_>>,
) -> Result<bool> {
    let Some(held) = held else {
        return hand_over(control, store, inc).await;
    };
    match drained_total(control, store, inc).await {
        Ok((named, counted)) => Ok(held.settle(inc, named)? | counted),
        Err(e) => {
            held.keep();
            Err(e)
        }
    }
}

/// Move `store`'s outbox to the tail of `inc`; returns the named total that may be set now, and
/// whether the tail moved. The total is read FIRST: a version a tenant unnames meanwhile is then
/// in both, never in neither. With rows left over (a tenant unnaming faster than [`MAX_DRAINS`]
/// reads) there is none to set: the old one still names what those rows hold, and may lack what was
/// named since, which is for the caller to count ([`hand_over_sent`]).
pub async fn drained_total(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
) -> Result<(Option<(u64, u64)>, bool)> {
    let named = store.backup_named().await?;
    let (counted, done) = drain_outbox(control, store, inc).await?;
    Ok((done.then_some(named), counted))
}

/// Up to [`MAX_DRAINS`] outbox reads into the tail: `(any counted, outbox empty)`.
async fn drain_outbox(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
) -> Result<(bool, bool)> {
    let mut counted = false;
    for _ in 0..MAX_DRAINS {
        let rows = store.drain_unnamed(DRAIN).await?;
        counted |= count_files(control, inc, &rows, now_unix())?;
        let ids: Vec<String> = rows.into_iter().map(|(id, _)| id).collect();
        // Recorded first: a crash before this forget re-adds rows the ledger skips by file id.
        store.forget_unnamed(&ids).await?;
        if ids.len() < DRAIN {
            return Ok((counted, true));
        }
    }
    Ok((counted, false))
}

async fn named_total(control: &Store, store: &ObjectStore, inc: &Incarnation) -> Result<bool> {
    let named = store.backup_named().await?;
    set_named(control, inc, named)
}

fn set_named(control: &Store, inc: &Incarnation, (bytes, files): (u64, u64)) -> Result<bool> {
    match control.set_backup_named(&inc.id, &inc.generation, bytes, files)? {
        Some(changed) => Ok(changed),
        None => bail!(GONE),
    }
}
