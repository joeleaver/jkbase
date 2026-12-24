//! The end of all disk copies when a server exits in the planned way, so that the next one finds the
//! VMs on their loops and nothing else, whatever its version (docs/disk-backups-design.md, "If something
//! crashes").

use crate::disk_recovery::Site;
use crate::disk_sweep::sweep_disk;
use crate::platform::PlatformState;
use futures_util::future::join_all;
use jkbase_substrate::SubstrateError;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::warn;

/// How long a server that goes waits for its copies to end.
const LAST: Duration = Duration::from_secs(3);
const LAST_POLL: Duration = Duration::from_millis(20);

/// The server is about to exit: every copy ends, and a VM on one is back on its loop. The next server
/// would do the same, but it may be of an older version. That one boots no app whose disk has a loop
/// bound, as a copy's devices keep one.
pub(crate) async fn end_copies(platform: &Arc<Mutex<PlatformState>>) {
    let Some(site) = Site::of(platform).await else {
        return;
    };
    site.copies.close();
    let mut why = String::new();
    let all = async {
        loop {
            let copies = site.copies.clone();
            // By the devices, as a try of the sweep's may be at one.
            let look = move || Ok::<_, SubstrateError>((copies.left()?, copies.place().devices()?));
            match tokio::task::spawn_blocking(look).await {
                Ok(Ok((_, devices))) if devices.is_empty() => return,
                Ok(Ok((ids, _))) => {
                    let tries = ids.iter().map(|id| sweep_disk(platform, &site, id));
                    let failed = join_all(tries).await.into_iter().find_map(Result::err);
                    why = failed.map(|e| format!("{e:#}")).unwrap_or(why.clone());
                }
                Ok(Err(e)) => return warn!(error = %e, "disk copies can't be listed"),
                Err(e) => return warn!(error = %e, "disk copies can't be listed"),
            }
            tokio::time::sleep(LAST_POLL).await;
        }
    };
    if tokio::time::timeout(LAST, all).await.is_err() {
        warn!(error = %why, "a disk copy's devices stay for the next server");
    }
}
