//! What a copy holds of its snapshot, and how its calls get to the main runtime. Knows no devices.

use super::{END_LIMIT, LOOK_LIMIT};
use crate::disk_health::mover::Look;
use crate::offsite::disk_copy::Hold;
use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::task::spawn_blocking;
use tracing::warn;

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
    /// At the guest of a VM that was moved. Over before the way back begins.
    look: Option<Arc<Look>>,
    /// Not begun. Dropped so, with a runtime that is gone, it leaves the snapshot to the sweeper.
    end: Option<BoxFuture<'static, Result<()>>>,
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
        Box::pin(on_main(&self.runtime, LOOK_LIMIT, ask))
    }

    fn end(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        self.look = None;
        let end = self.end.take().expect("only this and the drop take it");
        Box::pin(on_main(&self.runtime, END_LIMIT, end))
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        let Some(end) = self.end.take() else {
            return;
        };
        self.look = None;
        let pid = std::mem::take(&mut self.pid);
        self.runtime.spawn(async move {
            if let Err(e) = end.await {
                warn!(project = %pid, error = %format!("{e:#}"), "the snapshot of a copy that was dropped stays for the sweeper");
            }
        });
    }
}
