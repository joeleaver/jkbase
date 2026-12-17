use super::ids::now_secs;
use super::shared::Shared;
use std::sync::Arc;

/// A segment recorded pending whose write hasn't been committed into a row yet. If the
/// request is cancelled (client gone) before [`take`](Self::take), the drop releases it
/// to garbage instead of leaving a pending row for the orphan sweep.
pub(super) struct PendingSegment {
    pub(super) shared: Arc<Shared>,
    pub(super) id: Option<String>,
}

impl PendingSegment {
    pub(super) fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    /// The row referencing it is committed (or its failure handled): nothing to release.
    pub(super) fn take(mut self) -> String {
        self.id.take().unwrap_or_default()
    }

    pub(super) async fn discard(mut self) {
        if let Some(id) = self.id.take() {
            release(&self.shared, id).await;
        }
    }
}

impl Drop for PendingSegment {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let shared = self.shared.clone();
            rt.spawn(async move { release(&shared, id).await });
        }
    }
}

/// Retire a pending segment nothing will reference and delete its bytes at once — but
/// only if it was still pending: a cancelled request's release can run after its commit
/// referenced the segment, and then there is nothing to release.
pub(super) async fn release(shared: &Arc<Shared>, id: String) {
    if let Ok(retired) = shared
        .ixw(move |ix| ix.discard_pending(&[id], now_secs()))
        .await
    {
        let _ = shared.reclaim(retired).await;
    }
}
