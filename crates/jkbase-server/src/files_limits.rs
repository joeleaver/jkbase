//! Tells the public files address what the operator set for single projects (`jkbase quota
//! --set-files-*`). The proxy holds it in memory: a stranger's request reads no store.

use jkbase_control::store::Store;
use jkbase_proxy::files::{FilesAddress, OwnLimits};
use std::time::Duration;

/// How long a change takes to be in force, at most.
const TELL_EVERY: Duration = Duration::from_secs(5);

/// Tell `files` every project's own limits, as the store has them now. Unreadable: it keeps what
/// it was told last.
pub(crate) fn tell(store: &Store, files: &FilesAddress) {
    match store.list_quota_overrides() {
        Ok(all) => files.set_own_limits(all.into_iter().filter_map(|(project, quota)| {
            let own = OwnLimits {
                requests_per_sec: quota.files_requests_per_sec,
                downloads: quota.files_downloads,
            };
            (own != OwnLimits::default()).then_some((project, own))
        })),
        Err(e) => tracing::warn!(error = %e, "files address: projects' own limits not readable"),
    }
}

/// Again every few seconds: the whole table, so that a cleared limit and a deleted project's go
/// too.
pub(crate) async fn run(store: Store, files: FilesAddress) {
    loop {
        tokio::time::sleep(TELL_EVERY).await;
        tell(&store, &files);
    }
}
