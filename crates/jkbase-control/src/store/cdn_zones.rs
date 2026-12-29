//! The CDN's zone pool (docs/static-edge-cdn-design.md, "Zones and the server's key").
//!
//! The provider account holds other projects' zones too, so **P0-CDN-3: the server acts only on
//! zone ids in this table**, which the platform admin entered, and never finds one by its name.
//!
//! **P0-CDN-4: a zone belongs to one incarnation of one project, once.** Its cache, usage and
//! token key are that project's, so it goes free → assigned → retiring → parked and never back;
//! the operator deletes parked zones at the provider. Assigning, and retiring at project delete,
//! are each one transaction with the project's row, so neither a race nor a crash can give one
//! zone to two projects or leave one behind.

use super::*;
use std::fmt;

/// A secret as stored: never printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StoredSecret(pub String);

impl fmt::Debug for StoredSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoredSecret(..)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnZoneRow {
    pub zone_id: u64,
    pub added_unix: u64,
    pub state: CdnZoneState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum CdnZoneState {
    Free,
    Assigned(CdnAssignment),
    Retiring(CdnRetirement),
    /// Done with. `owner` is whose usage it holds; none if it was never anybody's.
    Parked {
        at_unix: u64,
        #[serde(default)]
        owner: Option<CdnOwner>,
        #[serde(default)]
        note: Option<String>,
        /// The provider has it no more, so nobody looks at it again.
        #[serde(default)]
        gone: bool,
    },
}

/// A zone whose row can't be read, and the project it is assigned to, if any.
pub type CdnDamaged = (u64, Option<String>);

/// One incarnation of a project ([`Project::generation`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnOwner {
    pub project_id: String,
    pub generation: String,
}

/// How far a zone is. Every step may be done again; what is recorded here has been read back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CdnPhase {
    /// Assigned, and not looked at yet.
    Taken,
    /// Blocked until it is ready.
    SettingUp,
    /// Hostname and certificate are on and it answers; DNS may not lead there yet.
    Ready,
    /// DNS leads there.
    Serving,
    /// DNS leads away, once `dns_clear_unix` is set nobody is told of the zone any more.
    Leaving { dns_clear_unix: Option<u64> },
    /// Switched off: no hostname, and blocked if it was ever `checked`. It waits for the same
    /// project to switch on again. **An older copy of the store says so of a zone that serves**,
    /// so it is looked at like the others (P0-CDN-10).
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnAssignment {
    pub owner: CdnOwner,
    pub taken_unix: u64,
    pub phase: CdnPhase,
    /// The provider's zone was read after it was assigned, and was unused: what is in it since is
    /// ours. **Until then nothing is written to it on any path, nor is its use anybody's**
    /// (P0-CDN-8): records and provider can disagree, as after restoring an older control store.
    /// Of its own, as the phase goes back and forth when the CDN is switched off and on.
    pub checked: bool,
    /// 128 bits, hex. With the zone's id it is what the zone sends to origin
    /// ([`Self::origin_header`]).
    pub origin_secret: StoredSecret,
    /// 128 bits as 32 hex characters, the most Bunny takes.
    pub token_key: StoredSecret,
    /// Recorded before the zone is given it, so a crash can't leave one nobody takes off.
    #[serde(default)]
    pub hostname: Option<String>,
    /// SHA-256 of the certificate the zone has.
    #[serde(default)]
    pub certificate: Option<String>,
    /// Every request is refused because the budget is used up. Recorded before the zone is
    /// blocked, and cleared after it answers again.
    #[serde(default)]
    pub over_budget: bool,
    /// The provider had stopped the zone by itself when last read, and why.
    #[serde(default)]
    pub stopped: Option<CdnStop>,
    /// When its cap was raised last, until the zone is seen serving after that: the provider takes
    /// a while to bring one back, which is no stop.
    #[serde(default)]
    pub raised_unix: Option<u64>,
    /// What the last pass waits for, for the owner.
    #[serde(default)]
    pub waiting_for: Option<String>,
    /// What it failed on, for the operator: it may be about the provider's account.
    #[serde(default)]
    pub failing: Option<String>,
    #[serde(default)]
    pub usage_read_unix: Option<u64>,
    /// The provider's figures as they moved lately, oldest first ([`crate::cdn::pace`]).
    #[serde(default)]
    pub figures: Vec<CdnFigure>,
    /// What the hold after a restore found out about it.
    #[serde(default)]
    pub held: Option<CdnHeld>,
}

/// Of one hold ([`CdnHold::Restored`]); it says nothing in a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnHeld {
    pub line: u64,
    /// The most the project may have been given, by the cap its zone had
    /// ([`crate::cdn`], `held`). None: not worked out.
    #[serde(default)]
    pub budget: Option<u64>,
    /// The zone is stopped, and visitors are led back to jkbase.
    #[serde(default)]
    pub away: bool,
}

/// Why a zone doesn't serve though jkbase lets it. The provider only says that it doesn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CdnStop {
    /// Its use is at its cap.
    Cap,
    /// It isn't: the account has no funds, or the provider suspended it.
    Account,
}

/// A figure of the provider's, and how long it stood.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnFigure {
    pub from_unix: u64,
    pub until_unix: u64,
    pub delivered: u64,
    /// `delivered` and what was fetched from us, at `from_unix`.
    pub spent: u64,
}

impl CdnAssignment {
    /// The header value: the zone's id, which finds the row, and the secret, which proves it.
    pub fn origin_header(&self, zone_id: u64) -> String {
        format!("{zone_id}.{}", self.origin_secret.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnRetirement {
    pub owner: CdnOwner,
    pub since_unix: u64,
    /// [`CdnAssignment::checked`] of what it was. `false`: not ours to touch.
    pub checked: bool,
    /// [`CdnAssignment::token_key`]: a zone that holds it is surely the one given to them.
    pub token_key: StoredSecret,
    pub hostname: Option<String>,
    #[serde(default)]
    pub dns_clear_unix: Option<u64>,
}

/// Why a project gets no zone. For people.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdnRefusal {
    NoProject,
    NoBudget,
    PoolEmpty,
    StillRetiring,
    /// The records may not be acted on ([`CdnHold`]).
    Held,
    OutdatedBudget,
}

impl fmt::Display for CdnRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoProject => "there is no such project",
            Self::NoBudget => {
                "the project has no CDN budget: the platform admin has to set one first"
            }
            Self::PoolEmpty => {
                "no CDN zone is free, so the CDN can't be switched on now. Files are still served \
                 by jkbase. The platform admin has to add zones to the pool"
            }
            Self::StillRetiring => {
                "an earlier project's CDN zone is still being taken off this name; try again in a \
                 while"
            }
            Self::Held => {
                "the CDN is held, so nothing new is put on it: `jkbase cdn zones` says why \
                 (docs/cdn-operations.md, \"After restoring the control store\")"
            }
            Self::OutdatedBudget => {
                "the project's CDN budget is from before the control store was restored: set it \
                 again first"
            }
        })
    }
}

fn key(zone_id: u64) -> String {
    format!("{zone_id:020}")
}

fn get_in(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
    zone_id: u64,
) -> Result<Option<CdnZoneRow>> {
    t.get(key(zone_id).as_str())?
        .map(|v| decode(v.value()))
        .transpose()
}

/// The project `zone_id` is assigned to.
fn project_in(t: &impl ReadableTable<&'static str, u64>, zone_id: u64) -> Result<Option<String>> {
    for e in t.iter()? {
        let (k, v) = e?;
        if v.value() == zone_id {
            return Ok(Some(k.value().into()));
        }
    }
    Ok(None)
}

/// Every row that can be read, and the ids of those that can't. One bad row must not leave the
/// other zones unwatched.
fn readable_in(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<(Vec<CdnZoneRow>, Vec<u64>)> {
    let (mut rows, mut bad) = (Vec::new(), Vec::new());
    for e in t.iter()? {
        let (k, v) = e?;
        match decode(v.value()) {
            Ok(r) => rows.push(r),
            Err(_) => bad.push(k.value().parse().unwrap_or(0)),
        }
    }
    Ok((rows, bad))
}

fn decode(bytes: &[u8]) -> Result<CdnZoneRow> {
    serde_json::from_slice(bytes).context("a CDN zone's row can't be read")
}

fn all_in(t: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<Vec<CdnZoneRow>> {
    t.iter()?.map(|e| decode(e?.1.value())).collect()
}

fn put_in(txn: &redb::WriteTransaction, row: &CdnZoneRow) -> Result<()> {
    txn.open_table(CDN_ZONES)?.insert(
        key(row.zone_id).as_str(),
        serde_json::to_vec(row)?.as_slice(),
    )?;
    Ok(())
}

/// Start taking `project_id`'s zone out of use, whichever incarnation has it, and drop its
/// budget, so a later project of that name starts without one. `false`: it had neither.
pub(super) fn retire_in(txn: &redb::WriteTransaction, project_id: &str, now: u64) -> Result<bool> {
    let had_budget = txn.open_table(CDN_BUDGETS)?.remove(project_id)?.is_some();
    let zone = txn
        .open_table(CDN_ZONE_OF_PROJECT)?
        .remove(project_id)?
        .map(|v| v.value());
    let Some(zone) = zone else {
        return Ok(had_budget);
    };
    let row = get_in(&txn.open_table(CDN_ZONES)?, zone)?;
    if let Some(mut row) = row
        && let CdnZoneState::Assigned(a) = row.state
    {
        row.state = CdnZoneState::Retiring(CdnRetirement {
            owner: a.owner,
            since_unix: now,
            checked: a.checked,
            token_key: a.token_key,
            hostname: a.hostname,
            dns_clear_unix: None,
        });
        put_in(txn, &row)?;
    }
    Ok(true)
}

/// The project's present generation, read in `txn`.
pub(super) fn generation_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
) -> Result<Option<String>> {
    let t = txn.open_table(PROJECTS)?;
    let Some(v) = t.get(project_id)? else {
        return Ok(None);
    };
    Ok(serde_json::from_slice::<Project>(v.value())?.generation)
}

impl Store {
    /// Every zone whose row can be read. [`Self::cdn_unreadable_zones`] has the others, which the
    /// watch reports at each pass.
    pub fn cdn_zones(&self) -> Result<Vec<CdnZoneRow>> {
        Ok(readable_in(&self.db.begin_read()?.open_table(CDN_ZONES)?)?.0)
    }

    /// The zones whose row is damaged, and the project each is assigned to, if any is.
    pub fn cdn_unreadable_zones(&self) -> Result<Vec<CdnDamaged>> {
        Ok(self.cdn_zones_and_damaged()?.1)
    }

    /// Both, as of one moment.
    pub fn cdn_zones_and_damaged(&self) -> Result<(Vec<CdnZoneRow>, Vec<CdnDamaged>)> {
        let txn = self.db.begin_read()?;
        let (rows, bad) = readable_in(&txn.open_table(CDN_ZONES)?)?;
        let of = txn.open_table(CDN_ZONE_OF_PROJECT)?;
        let bad = bad.into_iter().map(|z| Ok((z, project_in(&of, z)?)));
        Ok((rows, bad.collect::<Result<_>>()?))
    }

    /// Put a zone whose row is damaged out of use for good. What it used stays its project's, if
    /// it is still known whose it was.
    pub fn cdn_set_aside_damaged(&self, zone_id: u64, now: u64) -> Result<()> {
        let txn = self.cdn_write()?;
        anyhow::ensure!(
            get_in(&txn.open_table(CDN_ZONES)?, zone_id).is_err(),
            "the record of CDN zone {zone_id} isn't damaged"
        );
        let project = project_in(&txn.open_table(CDN_ZONE_OF_PROJECT)?, zone_id)?;
        let mut owner = None;
        if let Some(project_id) = project {
            txn.open_table(CDN_ZONE_OF_PROJECT)?
                .remove(project_id.as_str())?;
            owner = generation_in(&txn, &project_id)?.map(|generation| CdnOwner {
                project_id,
                generation,
            });
        }
        let row = CdnZoneRow {
            zone_id,
            added_unix: now,
            state: CdnZoneState::Parked {
                at_unix: now,
                owner,
                note: Some("its record was damaged".into()),
                gone: false,
            },
        };
        put_in(&txn, &row)?;
        txn.open_table(CDN_PURGES)?.remove(key(zone_id).as_str())?;
        txn.commit()?;
        Ok(())
    }

    pub fn cdn_zone(&self, zone_id: u64) -> Result<Option<CdnZoneRow>> {
        get_in(&self.db.begin_read()?.open_table(CDN_ZONES)?, zone_id)
    }

    /// The zone assigned to `project_id`, whatever its phase. Never one of an earlier project of
    /// that name.
    pub fn cdn_zone_of(&self, project_id: &str) -> Result<Option<(u64, CdnAssignment)>> {
        let txn = self.db.begin_read()?;
        let zone = txn.open_table(CDN_ZONE_OF_PROJECT)?.get(project_id)?;
        let Some(zone) = zone.map(|v| v.value()) else {
            return Ok(None);
        };
        let Some(CdnZoneRow {
            state: CdnZoneState::Assigned(a),
            ..
        }) = get_in(&txn.open_table(CDN_ZONES)?, zone)?
        else {
            return Ok(None);
        };
        let generation = match txn.open_table(PROJECTS)?.get(project_id)? {
            Some(p) => serde_json::from_slice::<Project>(p.value())?.generation,
            None => None,
        };
        Ok((generation.as_ref() == Some(&a.owner.generation)).then_some((zone, a)))
    }

    /// Enter a zone the operator made. `false`: it is on record already, in whatever state, and
    /// stays as it is.
    pub fn cdn_add_zone(&self, zone_id: u64, now: u64) -> Result<bool> {
        let txn = self.cdn_write()?;
        if get_in(&txn.open_table(CDN_ZONES)?, zone_id)?.is_some() {
            return Ok(false);
        }
        let row = CdnZoneRow {
            zone_id,
            added_unix: now,
            state: CdnZoneState::Free,
        };
        put_in(&txn, &row)?;
        txn.commit()?;
        Ok(true)
    }

    /// Give `project_id` a zone, or its own back if it has one. Its budget must not be 0.
    pub fn cdn_take_zone(
        &self,
        project_id: &str,
        now: u64,
    ) -> Result<std::result::Result<u64, CdnRefusal>> {
        let hold = self.cdn_hold()?;
        let txn = self.cdn_write()?;
        let Some(generation) = generation_in(&txn, project_id)? else {
            return Ok(Err(CdnRefusal::NoProject));
        };
        if hold != CdnHold::No {
            return Ok(Err(CdnRefusal::Held));
        }
        let owner = CdnOwner {
            project_id: project_id.into(),
            generation,
        };
        match cdn_budget::budget_in(&txn, &owner)? {
            Some(b) if b.outdated => return Ok(Err(CdnRefusal::OutdatedBudget)),
            Some(b) if b.bytes > 0 => {}
            _ => return Ok(Err(CdnRefusal::NoBudget)),
        }
        // All of them: a damaged one may be this project's, or an earlier one's of its name.
        let rows = all_in(&txn.open_table(CDN_ZONES)?)?;
        let old = |r: &CdnZoneRow| match &r.state {
            // An older server deleted the project without knowing of the zone.
            CdnZoneState::Assigned(a) => a.owner.project_id == project_id && a.owner != owner,
            CdnZoneState::Retiring(t) => t.owner.project_id == project_id,
            _ => false,
        };
        if rows.iter().any(old) {
            return Ok(Err(CdnRefusal::StillRetiring));
        }
        let mine =
            |r: &&CdnZoneRow| matches!(&r.state, CdnZoneState::Assigned(a) if a.owner == owner);
        let mut row = match rows.iter().find(mine) {
            Some(r) => r.clone(),
            None => match rows.iter().find(|r| r.state == CdnZoneState::Free) {
                Some(r) => r.clone(),
                None => return Ok(Err(CdnRefusal::PoolEmpty)),
            },
        };
        match &mut row.state {
            CdnZoneState::Assigned(a) => {
                if matches!(a.phase, CdnPhase::Leaving { .. } | CdnPhase::Off) {
                    // Still serving, if it has its certificate: only DNS has to lead there again.
                    let ready = a.hostname.is_some() && a.certificate.is_some();
                    a.phase = match a.checked {
                        false => CdnPhase::Taken,
                        true if ready => CdnPhase::Ready,
                        true => CdnPhase::SettingUp,
                    };
                    a.waiting_for = None;
                }
            }
            state => {
                *state = CdnZoneState::Assigned(CdnAssignment {
                    owner,
                    taken_unix: now,
                    phase: CdnPhase::Taken,
                    checked: false,
                    origin_secret: StoredSecret(random_hex()),
                    token_key: StoredSecret(random_hex()),
                    hostname: None,
                    certificate: None,
                    over_budget: false,
                    stopped: None,
                    raised_unix: None,
                    waiting_for: None,
                    failing: None,
                    usage_read_unix: None,
                    figures: Vec::new(),
                    held: None,
                });
            }
        }
        put_in(&txn, &row)?;
        txn.open_table(CDN_ZONE_OF_PROJECT)?
            .insert(project_id, row.zone_id)?;
        txn.commit()?;
        Ok(Ok(row.zone_id))
    }

    /// Change `owner`'s assignment, if the zone is still theirs: the project may have been deleted
    /// while the provider was asked. Returns it as changed.
    pub fn cdn_change(
        &self,
        zone_id: u64,
        owner: &CdnOwner,
        f: impl FnOnce(&mut CdnAssignment),
    ) -> Result<CdnAssignment> {
        let txn = self.cdn_write()?;
        let row = get_in(&txn.open_table(CDN_ZONES)?, zone_id)?;
        let Some(CdnZoneRow {
            added_unix,
            state: CdnZoneState::Assigned(was),
            ..
        }) = row
        else {
            anyhow::bail!("CDN zone {zone_id} is no longer assigned");
        };
        anyhow::ensure!(was.owner == *owner, "CDN zone {zone_id} is another's");
        let mut a = was.clone();
        f(&mut a);
        if a != was {
            let row = CdnZoneRow {
                zone_id,
                added_unix,
                state: CdnZoneState::Assigned(a.clone()),
            };
            put_in(&txn, &row)?;
            txn.commit()?;
        }
        Ok(a)
    }

    /// Change the record of a zone that is being retired. Returns it as changed; `None`: it isn't
    /// any more.
    pub fn cdn_change_retiring(
        &self,
        zone_id: u64,
        f: impl FnOnce(&mut CdnRetirement),
    ) -> Result<Option<CdnRetirement>> {
        let txn = self.cdn_write()?;
        let row = get_in(&txn.open_table(CDN_ZONES)?, zone_id)?;
        let Some(mut row) = row else { return Ok(None) };
        let CdnZoneState::Retiring(t) = &mut row.state else {
            return Ok(None);
        };
        let was = t.clone();
        f(t);
        let now = t.clone();
        if now != was {
            put_in(&txn, &row)?;
            txn.commit()?;
        }
        Ok(Some(now))
    }

    /// The provider has the parked zone no more. `false`: it isn't parked.
    pub fn cdn_parked_gone(&self, zone_id: u64) -> Result<bool> {
        let txn = self.cdn_write()?;
        let row = get_in(&txn.open_table(CDN_ZONES)?, zone_id)?;
        let Some(mut row) = row else { return Ok(false) };
        let CdnZoneState::Parked { gone, .. } = &mut row.state else {
            return Ok(false);
        };
        if !std::mem::replace(gone, true) {
            put_in(&txn, &row)?;
            txn.commit()?;
        }
        Ok(true)
    }

    /// The zone is out of use for good: its secrets go, whose it was stays.
    pub fn cdn_park(&self, zone_id: u64, note: Option<&str>, now: u64) -> Result<()> {
        self.park(zone_id, note, now, false).map(drop)
    }

    /// Put aside a zone nothing was written to yet, unless it has been set up since. `true`: done.
    pub fn cdn_park_unchecked(&self, zone_id: u64, note: &str, now: u64) -> Result<bool> {
        self.park(zone_id, Some(note), now, true)
    }

    fn park(
        &self,
        zone_id: u64,
        note: Option<&str>,
        now: u64,
        only_unchecked: bool,
    ) -> Result<bool> {
        let txn = self.cdn_write()?;
        let row = get_in(&txn.open_table(CDN_ZONES)?, zone_id)?;
        let unchecked = |r: &CdnZoneRow| match &r.state {
            CdnZoneState::Free => true,
            CdnZoneState::Assigned(a) => !a.checked,
            _ => false,
        };
        let Some(mut row) = row.filter(|r| !only_unchecked || unchecked(r)) else {
            return Ok(false);
        };
        let owner = match row.state {
            CdnZoneState::Assigned(a) => {
                let mut of = txn.open_table(CDN_ZONE_OF_PROJECT)?;
                of.remove(a.owner.project_id.as_str())?;
                // It was found in use by somebody else: its traffic isn't this project's.
                a.checked.then_some(a.owner)
            }
            CdnZoneState::Retiring(t) => t.checked.then_some(t.owner),
            CdnZoneState::Free => None,
            CdnZoneState::Parked { .. } => return Ok(false),
        };
        row.state = CdnZoneState::Parked {
            at_unix: now,
            owner,
            note: note.map(Into::into),
            gone: false,
        };
        put_in(&txn, &row)?;
        txn.open_table(CDN_PURGES)?.remove(key(zone_id).as_str())?;
        txn.commit()?;
        Ok(true)
    }

    /// Retire every zone whose project is gone or another incarnation by now: a server from before
    /// the CDN deleted it. Returns how many.
    pub fn cdn_retire_orphans(&self, now: u64) -> Result<usize> {
        let txn = self.cdn_write()?;
        let mut n = 0;
        // Read first: in the loop's head the table would stay open, and retiring opens it again.
        let (rows, _) = readable_in(&txn.open_table(CDN_ZONES)?)?;
        for row in rows {
            if let CdnZoneState::Assigned(a) = &row.state {
                let id = a.owner.project_id.as_str();
                if generation_in(&txn, id)?.as_ref() != Some(&a.owner.generation) {
                    // Keep a budget the new project may have been given meanwhile.
                    let budget = txn
                        .open_table(CDN_BUDGETS)?
                        .get(id)?
                        .map(|v| v.value().to_vec());
                    retire_in(&txn, id, now)?;
                    if let Some(b) = budget {
                        txn.open_table(CDN_BUDGETS)?.insert(id, b.as_slice())?;
                    }
                    n += 1;
                }
            }
        }
        if n > 0 {
            txn.commit()?;
        }
        Ok(n)
    }
}

/// 128 random bits as 32 hex characters.
pub(crate) fn random_hex() -> String {
    let bytes = auth::generate_secret_bytes();
    bytes[..16].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
impl Store {
    /// A zone's assignment as a server without this code leaves it at a delete.
    pub(crate) fn put_cdn_assignment(&self, zone_id: u64, a: CdnAssignment) {
        let txn = self.db.begin_write().unwrap();
        let of = a.owner.project_id.clone();
        let row = CdnZoneRow {
            zone_id,
            added_unix: 0,
            state: CdnZoneState::Assigned(a),
        };
        put_in(&txn, &row).unwrap();
        (txn.open_table(CDN_ZONE_OF_PROJECT).unwrap())
            .insert(of.as_str(), zone_id)
            .unwrap();
        txn.commit().unwrap();
    }
}
