//! The end of all disk copies when a server exits in the planned way, so that the next one finds the
//! VMs on their loops and no other loop, whatever its version (docs/disk-backups-design.md, "If
//! something crashes").

use crate::disk_recovery::Site;
use crate::disk_sweep::sweep_disk;
use crate::platform::PlatformState;
use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::warn;

/// How long a server that goes waits for its copies to end.
const LAST: Duration = Duration::from_secs(3);
const LAST_POLL: Duration = Duration::from_millis(20);

/// The server is about to exit: every copy ends, and a VM on one is back on its loop. The next server
/// would do the same, but it may be of an older version. That one boots no app whose disk has a loop
/// bound, as a copy's devices keep one.
pub(crate) async fn end_copies(platform: &Arc<Mutex<PlatformState>>) {
    let sites = Site::all(platform).await;
    // All of them before the first look: what one still began would not be waited for.
    for site in &sites {
        site.copies.close();
    }
    let look = || {
        let sites = sites.clone();
        let look = move || left_by(&sites);
        async move {
            let left = tokio::task::spawn_blocking(look).await?;
            left.context("disk copies can't be listed")
        }
    };
    let sweep = |id: String| {
        let platform = platform.clone();
        async move {
            let site = Site::of(&platform, &id).await.context("no copies")?;
            sweep_disk(&platform, &site, &id).await.map(|_| ())
        }
    };
    if let Err(e) = end_each(LAST, look, sweep).await {
        warn!(error = %format!("{e:#}"), "a disk copy's devices stay for the next server");
    }
}

/// `None` once no copy keeps a VM or a loop; else the disks something is left of. By the devices, as a
/// try of the sweep's may be at one.
fn left_by(sites: &[Site]) -> jkbase_substrate::Result<Option<Vec<String>>> {
    let mut left = None;
    for site in sites {
        if !site.copies.over()? {
            left.get_or_insert_with(Vec::new)
                .extend(site.copies.left()?);
        }
    }
    Ok(left)
}

/// Try `sweep` at each disk that `look` names, again and again, until `look` says `None`: nothing that
/// matters is left. A try that hangs holds up no other disk's.
async fn end_each<L, T>(
    wait: Duration,
    look: impl Fn() -> L,
    sweep: impl Fn(String) -> T,
) -> Result<()>
where
    L: Future<Output = Result<Option<Vec<String>>>>,
    T: Future<Output = Result<()>> + Send + 'static,
{
    let mut tries = JoinSet::new();
    let mut trying = HashSet::new();
    // By disk, how its last try failed.
    let mut failed = BTreeMap::new();
    let mut over = false;
    let all = async {
        loop {
            while let Some(done) = tries.try_join_next() {
                let Ok((id, done)) = done else { continue };
                trying.remove(&id);
                match done {
                    Ok(()) => failed.remove(&id),
                    Err(e) => failed.insert(id, e),
                };
            }
            match look().await? {
                // A try may still be deleting the area.
                None if tries.is_empty() => return Ok(()),
                None => over = true,
                Some(ids) => {
                    for id in ids {
                        if trying.insert(id.clone()) {
                            let done = sweep(id.clone());
                            tries.spawn(async move { (id, done.await) });
                        }
                    }
                }
            }
            tokio::time::sleep(LAST_POLL).await;
        }
    };
    let ended = tokio::time::timeout(wait, all).await;
    match ended {
        Ok(done) => done,
        Err(_) if over => Ok(()),
        Err(_) => Err(why(&trying, &failed)),
    }
}

/// Which disks held the exit up, and how. A try that hasn't ended says more than how the one before failed.
fn why(trying: &HashSet<String>, failed: &BTreeMap<String, anyhow::Error>) -> anyhow::Error {
    let hanging = trying.iter().map(|id| format!("{id}: a try hasn't ended"));
    let failed = failed.iter().filter(|(id, _)| !trying.contains(*id));
    let failed = failed.map(|(id, e)| format!("{id}: {e:#}"));
    let mut all: Vec<_> = hanging.chain(failed).collect();
    if all.is_empty() {
        return anyhow!("the look at what is left hasn't ended");
    }
    all.sort();
    anyhow!("{}", all.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as Sync;

    /// Disks that are left, and how a try at each goes.
    #[derive(Clone, Default)]
    struct Left(Arc<Sync<Vec<&'static str>>>);

    impl Left {
        fn look(&self) -> Option<Vec<String>> {
            let left = self.0.lock().unwrap();
            (!left.is_empty()).then(|| left.iter().map(|s| s.to_string()).collect())
        }

        fn gone(&self, id: &str) {
            self.0.lock().unwrap().retain(|l| *l != id);
        }
    }

    /// One disk's try never ends; the other's app was busy at the first.
    #[tokio::test]
    async fn a_try_that_hangs_keeps_no_other_disk_from_its_next() {
        let left = Left(Arc::new(Sync::new(vec!["hangs", "busy"])));
        let tried = Arc::new(Sync::new(0));
        let ended = end_each(
            Duration::from_millis(500),
            || async { Ok(left.look()) },
            |id| {
                let (left, tried) = (left.clone(), tried.clone());
                async move {
                    if id == "hangs" {
                        std::future::pending::<()>().await;
                    }
                    *tried.lock().unwrap() += 1;
                    anyhow::ensure!(*tried.lock().unwrap() > 1, "the VM is busy");
                    left.gone(&id);
                    Ok(())
                }
            },
        );
        let e = ended.await.unwrap_err();
        assert_eq!(left.look().unwrap(), ["hangs"]);
        assert_eq!(e.to_string(), "hangs: a try hasn't ended");
    }

    /// Nothing that matters is left: a try that goes on is given its time, and is no failure.
    #[tokio::test]
    async fn what_is_over_is_no_failure_whatever_still_runs() {
        let left = Left(Arc::new(Sync::new(vec!["a"])));
        let ended = end_each(
            Duration::from_millis(200),
            || async { Ok(left.look()) },
            |id| {
                let left = left.clone();
                async move {
                    left.gone(&id);
                    std::future::pending().await
                }
            },
        );
        ended.await.unwrap();
    }
}
