//! What a person is told of the CDN by the check outside the server (`GET /backup/watch`,
//! docs/keeper.md). It goes to another company's log, so it is our own fixed words, never a project,
//! a zone or the provider's text: those are in the server's log, on the lines with `ALARM`.

use super::*;
use crate::store::{CdnAlarm, TOLD_SECS};

fn sentence(what: CdnAlarm) -> &'static str {
    match what {
        CdnAlarm::StillServes => {
            "a zone that should be stopped still served, held by nothing but the provider's cap"
        }
        CdnAlarm::UsageUnread => {
            "a zone's use couldn't be read, so only the provider's cap held its cost"
        }
        CdnAlarm::StoppedByProvider => "the provider stopped a zone that was below its cap",
        CdnAlarm::NotSurelyOurs => {
            "a zone may be open or in use that isn't surely ours, and nobody meters it"
        }
        CdnAlarm::CapAboveBudget => "a zone's cap didn't fit its budget after a restore",
        CdnAlarm::PurgesUnread => {
            "a zone's purges can't be read, so deleted files may still be served from it"
        }
        CdnAlarm::NameFreed => {
            "a deleted project's name is free again, and a zone may still answer to it"
        }
    }
}

/// Everything about the CDN that needs a person now. `configured`: this server has a provider key.
pub fn alarms_told(store: &Store, configured: bool, now: u64) -> Vec<String> {
    let mut out = match standing(store, configured, now) {
        Ok(lines) => lines,
        Err(_) => vec!["its records can't be read".to_string()],
    };
    match store.cdn_alarms(now) {
        Ok(raised) => out.extend(raised.into_iter().map(|(what, at)| {
            let hours = now.saturating_sub(at) / 3600;
            format!("{} (last seen {hours} hours ago)", sentence(what))
        })),
        Err(_) => out.push("its alarms can't be read".into()),
    }
    let whole = |line| format!("the CDN: {line}; the server's log says more, look for ALARM");
    out.into_iter().map(whole).collect()
}

/// What is so for as long as the records say it. **Each has an end that a person can bring about,
/// with or without a key**: the check outside fails while anything is told, so one that never went
/// away would hide the next.
fn standing(store: &Store, configured: bool, now: u64) -> anyhow::Result<Vec<String>> {
    let (zones, bad) = store.cdn_zones_and_damaged()?;
    let mut out = Vec::new();
    if !bad.is_empty() {
        let n = bad.len();
        out.push(format!(
            "the records of {n} zones are damaged, so nobody watches those"
        ));
    }
    match store.cdn_hold()? {
        CdnHold::Restored { .. } if configured => {
            out.push("it is held after a restore, until `jkbase cdn resume`".into());
        }
        // Nobody can end that hold without a key, so it is told as something that happened.
        CdnHold::Restored { since_unix, .. }
            if !zones.is_empty() && now.saturating_sub(since_unix) < TOLD_SECS =>
        {
            out.push(
                "its records were restored on a server without a provider key, so a zone that is \
                 free or off by them may be in use"
                    .into(),
            );
        }
        CdnHold::Unwritten(_) if configured => {
            out.push("the mark that would show a restore can't be written, so it is held".into());
        }
        _ => {}
    }
    let used = zones.iter().filter(|r| r.is_in_use()).count();
    if !configured && used > 0 {
        out.push(format!(
            "{used} zones are in use and the server has no provider key: nobody watches their cost"
        ));
    }
    Ok(out)
}
