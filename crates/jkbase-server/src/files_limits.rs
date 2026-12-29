//! Tells the public files address what the operator set for single projects (`jkbase quota
//! --set-files-*`). The proxy holds it in memory: a stranger's request reads no store.

use jkbase_control::store::Store;
use jkbase_proxy::files::{FilesAddress, OwnLimits};
use std::time::Duration;

/// How long a change takes to be in force, at most, while the store can be read. A deleted
/// project's limits last as long, also for a new one that takes its name meanwhile.
const TELL_EVERY: Duration = Duration::from_secs(5);

/// Tell `files` every project's own limits, as the store has them now. Unreadable, all or one
/// project's: it keeps what it was told last (after a restart nothing yet: the defaults).
pub(crate) fn tell(store: &Store, files: &FilesAddress) {
    let all = match store.list_quota_overrides() {
        Ok(all) => all,
        Err(e) => {
            tracing::warn!(error = %e, "files address: projects' own limits not readable");
            return;
        }
    };
    files.set_own_limits(all.into_iter().map(|(project, quota)| {
        let own = match quota {
            Ok(quota) => OwnLimits {
                requests_per_sec: quota.files_requests_per_sec,
                downloads: quota.files_downloads,
            },
            Err(e) => {
                tracing::warn!(%project, error = %e, "files address: own limits not readable");
                files.own_limits(&project)
            }
        };
        (project, own)
    }));
}

/// Again every few seconds: the whole table, so that a cleared limit and a deleted project's go
/// too.
pub(crate) async fn run(store: Store, files: FilesAddress) {
    loop {
        tokio::time::sleep(TELL_EVERY).await;
        tell(&store, &files);
    }
}
