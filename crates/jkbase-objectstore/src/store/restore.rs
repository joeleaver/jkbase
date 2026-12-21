//! What a hand restore from the off-host backup asks of the root it builds in staging
//! (`index::restore` checks the index copy itself). The server drives it, and swaps the root in
//! only once it is whole.

use super::*;
use crate::segments::local_path;
use std::collections::HashSet;
use std::path::PathBuf;

/// A live object, as a restore reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedObject {
    pub bucket: String,
    pub key: String,
    pub size: u64,
}

impl ObjectStore {
    /// Where the root at `root` keeps its index.
    pub fn index_path(root: &Path) -> PathBuf {
        root.join(INDEX_FILE)
    }

    /// Where the root at `root` keeps local segment `id`, for a file put there before the
    /// store is opened. An id that isn't one this engine mints is refused: it becomes a path.
    pub fn segment_path(root: &Path, id: &str) -> Result<PathBuf> {
        Ok(local_path(&root.join(SEGMENTS_DIR), id)?)
    }

    /// The live objects naming any of segments `ids`, in key order. A full scan.
    pub async fn objects_naming(&self, ids: HashSet<String>) -> Result<Vec<NamedObject>> {
        self.inner.ix(move |ix| ix.objects_naming(&ids)).await
    }

    /// Make this restored root another incarnation's: forget what is off-host under the deleted
    /// one's key, queue every local object to be sent again, and drop the slow-tier objects,
    /// which that key alone opened. Returns those.
    pub async fn adopt_as_new_project(&self) -> Result<Vec<NamedObject>> {
        self.inner.ixw(|ix| ix.adopt_as_new_project()).await
    }
}
