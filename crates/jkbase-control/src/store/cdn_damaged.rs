//! CDN zones whose record can't be read. **Whose a zone is, is on record beside it as well**: in
//! [`CDN_ZONE_OF_PROJECT`] while it is assigned, and in the project's tombstone once that is being
//! deleted. So a damaged one holds up its own project's delete and no other.

use super::cdn_zones::{generation_in, get_in, key, put_in, readable_in};
use super::*;
use redb::ReadableTable;

/// A zone whose row can't be read, and the project it is or was assigned to, if that is known.
pub type CdnDamaged = (u64, Option<String>);

/// Whose `zone_id` is, by what stands beside its row; the generation if the project is being deleted.
fn whose_in(
    of: &impl ReadableTable<&'static str, u64>,
    tombs: &impl ReadableTable<&'static str, &'static [u8]>,
    zone_id: u64,
) -> Result<Option<(String, Option<String>)>> {
    for e in of.iter()? {
        let (k, v) = e?;
        if v.value() == zone_id {
            return Ok(Some((k.value().into(), None)));
        }
    }
    for e in tombs.iter()? {
        // One that can't be read is its own delete's trouble.
        if let Ok(t) = serde_json::from_slice::<ProjectTombstone>(e?.1.value())
            && t.cdn_zone == Some(zone_id)
        {
            return Ok(Some((t.project_id, t.generation)));
        }
    }
    Ok(None)
}

/// Note in `project_id`'s tombstone, if it has one, which zone it had.
pub(super) fn note_in(txn: &redb::WriteTransaction, project_id: &str, zone_id: u64) -> Result<()> {
    let mut tombs = txn.open_table(PROJECT_TOMBSTONES)?;
    let tomb = (tombs.get(project_id)?)
        .map(|v| serde_json::from_slice::<ProjectTombstone>(v.value()))
        .transpose()?;
    if let Some(mut tomb) = tomb {
        tomb.cdn_zone = Some(zone_id);
        tombs.insert(project_id, serde_json::to_vec(&tomb)?.as_slice())?;
    }
    Ok(())
}

impl Store {
    /// The zones whose row is damaged.
    pub fn cdn_unreadable_zones(&self) -> Result<Vec<CdnDamaged>> {
        Ok(self.cdn_zones_and_damaged()?.1)
    }

    /// Those that can be read, and the damaged ones, as of one moment.
    pub fn cdn_zones_and_damaged(&self) -> Result<(Vec<CdnZoneRow>, Vec<CdnDamaged>)> {
        let txn = self.db.begin_read()?;
        let (rows, bad) = readable_in(&txn.open_table(CDN_ZONES)?)?;
        let of = txn.open_table(CDN_ZONE_OF_PROJECT)?;
        let tombs = txn.open_table(PROJECT_TOMBSTONES)?;
        let bad = (bad.into_iter())
            .map(|z| Ok((z, whose_in(&of, &tombs, z)?.map(|(project, _)| project))));
        Ok((rows, bad.collect::<Result<_>>()?))
    }

    /// Put a zone whose row is damaged out of use for good. What it used stays its project's, if
    /// it is still known whose it was. **The caller sees to it that it serves nobody.**
    pub fn cdn_set_aside_damaged(&self, zone_id: u64, now: u64) -> Result<()> {
        let txn = self.cdn_write()?;
        anyhow::ensure!(
            get_in(&txn.open_table(CDN_ZONES)?, zone_id).is_err(),
            "the record of CDN zone {zone_id} isn't damaged"
        );
        let whose = whose_in(
            &txn.open_table(CDN_ZONE_OF_PROJECT)?,
            &txn.open_table(PROJECT_TOMBSTONES)?,
            zone_id,
        )?;
        let mut owner = None;
        if let Some((project_id, deleted)) = whose {
            let generation = match deleted {
                Some(g) => Some(g),
                None => generation_in(&txn, &project_id)?,
            };
            let mut of = txn.open_table(CDN_ZONE_OF_PROJECT)?;
            if of.get(project_id.as_str())?.map(|v| v.value()) == Some(zone_id) {
                of.remove(project_id.as_str())?;
            }
            owner = generation.map(|generation| CdnOwner {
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

    #[cfg(test)]
    pub(crate) fn damage_cdn_zone(&self, zone_id: u64) {
        let txn = self.db.begin_write().unwrap();
        (txn.open_table(CDN_ZONES).unwrap())
            .insert(key(zone_id).as_str(), &b"{"[..])
            .unwrap();
        txn.commit().unwrap();
    }
}
