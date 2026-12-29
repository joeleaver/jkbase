//! One asker per VM: a question with another number would begin the open one anew.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Clone, Default)]
pub(super) struct Turns(Arc<StdMutex<HashMap<String, Arc<Mutex<()>>>>>);

impl Turns {
    fn of(&self, id: &str) -> Arc<Mutex<()>> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Whoever has or waits for a turn has a share.
        all.retain(|_, t| Arc::strong_count(t) > 1);
        all.entry(id.into()).or_default().clone()
    }

    /// For a move, which waits for a check that goes on.
    pub(super) async fn take(&self, id: &str) -> OwnedMutexGuard<()> {
        self.of(id).lock_owned().await
    }

    /// For a check, which comes again. `None`: somebody asks.
    pub(super) fn try_take(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        self.of(id).try_lock_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_at_a_time_for_each_vm() {
        let turns = Turns::default();
        let first = turns.take("a").await;
        assert!(turns.try_take("a").is_none());
        assert!(turns.try_take("b").is_some());
        let waits = tokio::spawn({
            let turns = turns.clone();
            async move { drop(turns.take("a").await) }
        });
        tokio::task::yield_now().await;
        drop(first);
        waits.await.unwrap();
        assert!(turns.try_take("a").is_some());
        assert_eq!(turns.0.lock().unwrap().len(), 1, "what nobody has goes");
    }
}
