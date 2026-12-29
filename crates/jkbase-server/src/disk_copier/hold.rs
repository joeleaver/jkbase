//! What a copy holds of its snapshot, and how its calls get to the main runtime. Knows no devices.

use super::{END_LIMIT, LOOK_LIMIT};
use crate::disk_health::mover::{Look, SETTLES};
use crate::offsite::disk_copy::Hold;
use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::task::spawn_blocking;
use tracing::warn;

/// For how the guest was: a little longer than the look may take.
const WELL_LIMIT: Duration = SETTLES.saturating_add(Duration::from_secs(5));

/// `work` as a task of `runtime` from now on, whether or not the answer is ever polled. It goes to its
/// end whoever waits: past `within`, or with the caller gone, only its result is dropped.
pub(super) fn on_main<T: Send + 'static>(
    runtime: &Handle,
    within: Duration,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> impl Future<Output = Result<T>> + Send + 'static {
    let task = runtime.spawn(work);
    async move {
        match tokio::time::timeout(within, task).await {
            Ok(done) => done.context("it ended early")?,
            Err(_) => bail!("not done after {within:?}"),
        }
    }
}

/// A snapshot that ends once: when it is told to, or else when this is dropped.
pub(super) struct Holding {
    runtime: Handle,
    pid: String,
    exact: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    /// At the guest of a VM that was moved. The way back waits for it, for [`SETTLES`] from the move at
    /// most, and it is over then. Until then all is as while the disk is read: the VM sleeps, boots and
    /// goes as ever, and a server that stops moves it back without this. If the snapshot runs full, only
    /// its view ends, and what was read was found exact before.
    look: Option<Arc<Look>>,
    /// Not begun. Dropped so, with a runtime that is gone, it leaves the snapshot to the sweeper.
    end: Option<BoxFuture<'static, Result<()>>>,
}

/// `end`, once `look` is over.
async fn ended(look: Option<Arc<Look>>, end: BoxFuture<'static, Result<()>>) -> Result<()> {
    if let Some(look) = look {
        look.over().await;
    }
    end.await
}

impl Holding {
    /// `exact` blocks.
    pub(super) fn new(
        runtime: &Handle,
        pid: &str,
        exact: impl Fn() -> Result<()> + Send + Sync + 'static,
        look: Option<Look>,
        end: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Self {
        Self {
            runtime: runtime.clone(),
            pid: pid.to_string(),
            exact: Arc::new(exact),
            look: look.map(Arc::new),
            end: Some(Box::pin(end)),
        }
    }
}

impl Hold for Holding {
    fn still_exact(&self) -> BoxFuture<'_, Result<()>> {
        let exact = self.exact.clone();
        let ask = async move { spawn_blocking(move || exact()).await? };
        Box::pin(on_main(&self.runtime, LOOK_LIMIT, ask))
    }

    fn guest_was_well(&self) -> BoxFuture<'_, Result<()>> {
        let look = self.look.clone();
        let ask = async move {
            match look {
                Some(look) => look.was_well().await,
                // It slept.
                None => Ok(()),
            }
        };
        Box::pin(on_main(&self.runtime, WELL_LIMIT, ask))
    }

    fn end(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        let end = self.end.take().expect("only this and the drop take it");
        let end = ended(self.look.take(), end);
        Box::pin(on_main(&self.runtime, END_LIMIT, end))
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        let Some(end) = self.end.take() else {
            return;
        };
        let end = ended(self.look.take(), end);
        let pid = std::mem::take(&mut self.pid);
        self.runtime.spawn(async move {
            if let Err(e) = end.await {
                warn!(project = %pid, error = %format!("{e:#}"), "the snapshot of a copy that was dropped stays for the sweeper");
            }
        });
    }
}
