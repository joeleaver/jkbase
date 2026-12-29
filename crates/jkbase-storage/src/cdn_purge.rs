//! What the CDN must be told of a project's files (docs/cdn-operations.md).

use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectChange, ObjectChangedHook};
use std::sync::Arc;

/// Tells the CDN of every object of `project_id` that is written or deleted. The write fails if
/// that can't be put on record, or the old file would stay in the cache unnoticed.
pub(crate) fn changed_hook(control: Store, project_id: String) -> ObjectChangedHook {
    Arc::new(move |change, bucket, key| {
        let told = match change {
            ObjectChange::Coming => control.cdn_file_changing(&project_id, bucket, key),
            ObjectChange::Made => control.cdn_file_changed(&project_id, bucket, key),
        };
        told.map_err(|e| std::io::Error::other(format!("{e:#}")))
    })
}
