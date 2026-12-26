//! What an upgrade asks of the mail server itself, the old version and then the new one
//! (docs/managed-mailboxes-design.md §3.6): start, say what you hold, take a letter.
//!
//! The guest is hostile: whatever it says ends no later than the limits here, and decides over
//! nothing but its own upgrade.

use super::boot;
use super::deliver::{Patient, gone};
use super::keeper::Keeper;
use super::reconcile::{Connect, Door, incarnation};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, bail, ensure};
use jkbase_common::mailbox::{HTTP_PORT, INTERNAL_DOMAIN, LMTP_PORT, PROBE_ADDRESS};
use jkbase_control::auth::generate_mailbox_id;
use jkbase_control::store::{MailboxPlane, PlaneState};
use jkbase_mail_admin::{
    Client, Delivery, Holds, Letter, clear_probe, deliver, holds, probe_arrived,
};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};
use tracing::debug;

/// For what a version holds, or for all its checks, once its server answers.
const ANSWERS_MOST: Duration = Duration::from_secs(120);
/// Of these, for a letter to be taken; and, on its own, for the clean-up, which decides nothing.
const LETTER_MOST: Duration = Duration::from_secs(60);
const CLEAN_MOST: Duration = Duration::from_secs(15);
/// The mail program answers for a letter first and puts it in the mailbox after.
const ARRIVED_YET: Duration = Duration::from_secs(1);

/// Where an upgrade is, as its tests see it: each time something on the disk or on record changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reached {
    Cleared,
    BaselineRead,
    CopyOnRecord,
    Stopped,
    CopyWhole,
    TryOnRecord,
    NewImage,
    NewVersionUp,
    Checked,
    Proven,
}

#[async_trait::async_trait]
pub(super) trait Versions: Send + Sync {
    /// Bring the VM up from cold, with the image it has. `Ok` once its mail server answers.
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()>;
    /// What the version that runs says it holds.
    async fn holds(&self, k: &Keeper, plane: &MailboxPlane) -> Result<Holds>;
    /// `Ok` if the version that runs holds what was there `before`, and takes mail.
    async fn check(&self, k: &Keeper, plane: &MailboxPlane, before: &Holds) -> Result<()>;
    /// For a test to stop at.
    async fn reached(&self, _at: Reached) {}
}

/// The VM of the project.
pub(super) struct Guest<C>(pub(super) C);

/// One start of a VM, which it is asked of.
struct Up<'a, C> {
    k: &'a Keeper,
    store: jkbase_control::store::Store,
    plane: &'a MailboxPlane,
    incarnation: u64,
    connect: &'a C,
    until: Instant,
}

impl<C: Connect> Up<'_, C> {
    fn door(&self, port: u16) -> Patient<'_, C> {
        Patient(Door {
            platform: &self.k.platform,
            store: &self.store,
            plane: self.plane,
            while_it_is: PlaneState::Upgrading,
            incarnation: self.incarnation,
            until: self.until,
            port,
            connect: self.connect,
        })
    }

    fn client(&self) -> Result<Client<Patient<'_, C>>> {
        let p = self.plane;
        let secret = self
            .store
            .mail_management_secret(&p.project_id, &p.mbx_id)?;
        Ok(Client::new(self.door(HTTP_PORT), secret.expose()))
    }

    async fn holds(&self) -> Result<Holds> {
        let holds = holds(&self.client()?).await;
        holds.context("the mail server doesn't say what it holds")
    }

    /// A letter to the host's own mailbox arrives there and can be read.
    async fn takes_a_letter(&self) -> Result<()> {
        let client = self.client()?;
        clear_probe(&client).await.context("the probe's mailbox")?;
        let name = format!("{}@{INTERNAL_DOMAIN}", generate_mailbox_id("probe"));
        let text = format!(
            "From: <host@{INTERNAL_DOMAIN}>\r\nTo: <{PROBE_ADDRESS}>\r\n\
             Message-ID: <{name}>\r\nSubject: probe\r\n\r\nprobe\r\n"
        );
        let letter = Letter::new("", PROBE_ADDRESS, PROBE_ADDRESS, text.as_bytes())
            .expect("the host's own letter is a sound one");
        match deliver(&self.door(LMTP_PORT), &letter, LETTER_MOST).await {
            Delivery::Stored => {}
            Delivery::Refused { at, code } | Delivery::Later { at, code } => {
                bail!("it answered {code} to a letter, at {at:?}")
            }
            Delivery::Silent { at, .. } => bail!("it takes no letter, at {at:?}"),
            Delivery::BrokenOff | Delivery::Unsendable(_) => bail!("a letter couldn't be sent"),
        }
        while !probe_arrived(&client, &name).await.context("the letter")? {
            sleep(ARRIVED_YET).await;
        }
        Ok(())
    }
}

impl<C: Connect> Guest<C> {
    /// The answer of the start of the VM that is up now, and of no other.
    async fn ask<T>(
        &self,
        k: &Keeper,
        plane: &MailboxPlane,
        what: impl AsyncFnOnce(&Up<'_, C>) -> Result<T>,
    ) -> Result<T> {
        let id = vm_id(&plane.project_id, VmRole::Mail);
        let (store, incarnation) = {
            let plat = k.platform.lock().await;
            (plat.store.clone(), incarnation(&plat, &id))
        };
        let up = Up {
            k,
            store,
            plane,
            incarnation: incarnation.context("its VM is down")?,
            connect: &self.0,
            until: Instant::now() + ANSWERS_MOST,
        };
        tokio::select! {
            biased;
            said = timeout(ANSWERS_MOST, what(&up)) => said.context("the mail server takes too long")?,
            () = gone(&k.platform, &id, up.incarnation) => bail!("its VM went away"),
        }
    }
}

#[async_trait::async_trait]
impl<C: Connect> Versions for Guest<C> {
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        boot::boot(k, plane).await
    }

    async fn holds(&self, k: &Keeper, plane: &MailboxPlane) -> Result<Holds> {
        self.ask(k, plane, async |up| up.holds().await).await
    }

    async fn check(&self, k: &Keeper, plane: &MailboxPlane, before: &Holds) -> Result<()> {
        let checked = self.ask(k, plane, async |up| {
            let differs = before.differs(&up.holds().await?);
            ensure!(differs.is_none(), "{}", differs.unwrap_or_default());
            up.takes_a_letter().await
        });
        checked.await?;
        // Or the next probe does it.
        let cleaned = self.ask(k, plane, async |up| {
            Ok(timeout(CLEAN_MOST, clear_probe(&up.client()?)).await??)
        });
        if let Err(e) = cleaned.await {
            debug!(project = %plane.project_id, error = format!("{e:#}"), "a probe's letter stays");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "versions_tests.rs"]
mod tests;
