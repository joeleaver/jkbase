//! The copy, fetched and opened into staging, and whether it was taken when it was uploaded.

use super::super::restore::cli::utc;
use super::super::restore::room::{Room, SPARE_BYTES, on_disk};
use super::Request;
use anyhow::{Context, Result, ensure};
use jkbase_backup::fetch_control_store;
use jkbase_control::store::SnapshotFacts;
use jkbase_seal::{HostKey, Identity};
use std::io::ErrorKind;
use std::path::Path;

/// How far a copy's own date may be from its upload: a send is retried within hours.
pub(super) const MAX_AGE_GAP: u64 = 24 * 3600;

/// Fetch the copy to `staged`, opened. The recovery key is lent to the one doing it.
pub(super) async fn fetch(
    req: &Request<'_>,
    recovery: Identity,
    staged: &Path,
) -> Result<Identity> {
    let dir = staged.parent().context("staging has no parent")?;
    let room = Room::new(req.disk, dir)?;
    let sealed = req.copy.size;
    // Nothing says how large it is opened, so at least that it isn't smaller than sealed.
    room.ensure(room.to_fetch(sealed, sealed))?;
    // It may grow as its rows are rewritten: half of what is free.
    let free = (req.disk)(dir)?.bytes;
    let max = free
        .saturating_sub(SPARE_BYTES)
        .saturating_sub(on_disk(sealed, room.block))
        / 2;
    let lent = Identity::from_file_text(&recovery.to_secret_string())?;
    fetch_control_store(req.s3, &req.copy.version_id, sealed, max, lent, dir, staged)
        .await
        .map_err(|e| {
            let id = &req.copy.version_id;
            let why = match e {
                jkbase_backup::Error::TooLarge { .. } => {
                    format!("copy {id} is too large for the free space on this disk")
                }
                _ => {
                    format!("copy {id} can't be fetched whole and opened with this recovery key")
                }
            };
            anyhow::Error::new(e).context(why)
        })?;
    Ok(recovery)
}

/// Refuse a copy that wasn't taken when it was uploaded: an old one, sent again by whoever wants
/// revoked keys and deleted projects back, is as genuine as the day it was made.
pub(super) fn check_age(facts: &SnapshotFacts, uploaded: u64) -> Result<()> {
    let taken = facts.taken_unix.context(
        "that copy doesn't say when it was taken, so it may be an old one uploaded again. \
         Add --accept-age if you know better",
    )?;
    ensure!(
        taken.abs_diff(uploaded) <= MAX_AGE_GAP,
        "that copy was taken {}, but uploaded {}: it may be an old one uploaded again. \
         Choose another with --version, or add --accept-age if you know better",
        utc(taken),
        utc(uploaded)
    );
    Ok(())
}

/// This machine's host key, made if there is none (`true`): readable by its owner only, and never
/// over an existing file.
pub(super) fn host_key(path: &Path) -> Result<(HostKey, bool)> {
    let what = || format!("host key {}", path.display());
    match path.symlink_metadata() {
        Ok(_) => Ok((HostKey::load(path).with_context(what)?, false)),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Ok((HostKey::create_file(path).with_context(what)?, true))
        }
        Err(e) => Err(e).with_context(what),
    }
}
