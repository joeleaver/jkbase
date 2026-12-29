//! App passwords at the mail VMs (docs/managed-mailboxes-design.md §4.4): making one, and seeing to
//! it that whoever lost a way in is out.
//!
//! **Making one:** the VM makes it, the store lists it, and only then is it told, to whoever asked
//! and nobody else. Whatever goes wrong or stops in between leaves one that no human knows, and
//! the next run over the accounts destroys what the store doesn't list.
//!
//! **Taking one away** is the store's, which shuts the client ports with it; then the VM is told,
//! the sessions are cut and the ports open, in this order ([`super::reconcile`]). A VM that sleeps
//! is woken for it here, because the ports that would wake it are shut.
//!
//! The guest is hostile: all that waits for one has a deadline, and holds only its own plane's turn.

use super::available;
use super::deliver::Patient;
use super::keeper::blocked;
use super::pace::doubled;
use super::reconcile::{Connect, Door, Reconciler, Tcp, incarnation, is_on};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_control::api::{MadePassword, MailAccess, PasswordError, PasswordRequest};
use jkbase_control::store::{
    By, Mailbox, MailboxPlane, MailboxRefusal, NewAppPassword, PlaneState, Store,
};
use jkbase_mail_admin::{Client, Dial, add_password, remove_password};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use tracing::{info, warn};

/// For its VM to be awake.
const WAKE_MOST: Duration = Duration::from_secs(60);
/// For its mail server to listen, which after a cold start comes later than the VM is awake.
pub(super) const LISTENS_MOST: Duration = Duration::from_secs(60);
/// For whoever else is at the plane's accounts. A run may take longer: then try again later.
const TURN_MOST: Duration = Duration::from_secs(20);
/// No call begins later than this into making one, or into undoing it.
const CALLS_MOST: Duration = Duration::from_secs(20);
/// For one plane, how many may wait for a password at once: each goes on to its end though whoever
/// asked is gone, and looks at the platform's state while the VM wakes.
const ASKING_MOST: usize = 4;
/// After the first wake that led to no good run; twice as long after each more.
const WAKE_AGAIN: Duration = Duration::from_secs(30);
const WAKE_AGAIN_MOST: Duration = Duration::from_secs(600);

/// Why none was made.
enum Not {
    Allowed(MailboxRefusal),
    /// For the log; whoever asked hears only that the mail server is away.
    Now(anyhow::Error),
}

impl From<anyhow::Error> for Not {
    fn from(e: anyhow::Error) -> Self {
        Self::Now(e)
    }
}

impl From<MailboxRefusal> for Not {
    fn from(r: MailboxRefusal) -> Self {
        Self::Allowed(r)
    }
}

#[async_trait]
impl MailAccess for Reconciler {
    async fn add_password(&self, what: PasswordRequest) -> Result<MadePassword, PasswordError> {
        if !available() {
            return Err(PasswordError::Unavailable);
        }
        self.password(&what, &Tcp).await
    }

    fn close(&self, project_id: &str) {
        self.cut(project_id);
        // The row's new revision makes a run due by itself; this is for a wake that is being paced,
        // and for one who asks again.
        if let Ok(Some(plane)) = self.store.mailbox_plane(project_id) {
            self.ask(&plane.mbx_id);
        }
    }
}

/// One of the few that may wait at a plane; its place is free again when this goes.
struct Asking<'a>(&'a Reconciler, &'a str);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let mut notes = self.0.notes.lock().unwrap();
        if let Some(n) = notes.asking.get_mut(self.1) {
            *n -= 1;
            if *n == 0 {
                notes.asking.remove(self.1);
            }
        }
    }
}

impl Reconciler {
    fn asking<'a>(&'a self, mbx_id: &'a str) -> Option<Asking<'a>> {
        let mut notes = self.notes.lock().unwrap();
        let n = notes.asking.entry(mbx_id.into()).or_default();
        if *n >= ASKING_MOST {
            return None;
        }
        *n += 1;
        Some(Asking(self, mbx_id))
    }

    /// End the project's mail sessions.
    pub(super) fn cut(&self, project: &str) {
        let n = self.sessions.cut_vm(&vm_id(project, VmRole::Mail));
        if n > 0 {
            info!(%project, sessions = n, "mail sessions cut: a way in was taken away");
        }
    }

    /// Have the plane looked at at the next round, and its VM woken for it if need be.
    pub(super) fn ask(&self, mbx_id: &str) {
        let mut notes = self.notes.lock().unwrap();
        notes.asked.insert(mbx_id.into());
        notes.wakes.remove(mbx_id);
    }

    pub(super) async fn password(
        &self,
        what: &PasswordRequest,
        connect: &impl Connect,
    ) -> Result<MadePassword, PasswordError> {
        self.make(what, connect).await.map_err(|not| match not {
            Not::Allowed(r) => PasswordError::Refused(r),
            Not::Now(e) => {
                let e = format!("{e:#}");
                warn!(project = %what.project_id, error = %e, "no app password made");
                PasswordError::Unavailable
            }
        })
    }

    async fn make(
        &self,
        what: &PasswordRequest,
        connect: &impl Connect,
    ) -> Result<MadePassword, Not> {
        let project = &what.project_id;
        let store = &self.store;
        let plane = store.mailbox_plane(project)?;
        let plane = plane.ok_or(MailboxRefusal::NotEnabled)?;
        if !is_on(&plane) {
            return Err(anyhow!("its mail server isn't on").into());
        }
        // Refused without waking anything for it; and asked again below.
        ready(store, what)?;
        let place = self.asking(&plane.mbx_id);
        let _place = place.context("too many ask for one at once")?;
        if self.marker(project).await.is_none() {
            let wake = (self.wake)(vm_id(project, VmRole::Mail));
            let woken = timeout(WAKE_MOST, wake).await;
            let woken = woken.context("its VM takes too long to wake")?;
            woken.map_err(|e| anyhow!("its VM didn't wake: {e:?}"))?;
        }
        // Before the turn, which others need meanwhile.
        self.listens(&plane, connect).await?;

        let turn = self.turns.of(&plane.mbx_id);
        let turn = timeout(TURN_MOST, turn.lock()).await;
        let _turn = turn.context("its accounts are being changed")?;
        let account = ready(store, what)?;
        let incarnation = self.marker(project).await;
        let incarnation = incarnation.context("its VM is down")?;
        let secret = store.mail_management_secret(project, &plane.mbx_id)?;
        let client = || {
            let door = Door {
                platform: &self.platform,
                store,
                plane: &plane,
                while_it_is: PlaneState::On,
                incarnation,
                until: Instant::now() + CALLS_MOST,
                port: HTTP_PORT,
                connect,
            };
            Client::new(door, secret.expose())
        };
        let tag = jkbase_control::auth::generate_mailbox_id("pw");
        // Before the VM is told: however this ends, the next run finds what the store doesn't list.
        // It waits for this turn.
        self.ask(&plane.mbx_id);
        let made = add_password(&client(), &what.mailbox_id, &account, &tag).await;
        let listed = match made {
            Ok(secret) => list(store, what, &tag).map(|m| (secret, m)),
            Err(e) => Err(anyhow::Error::from(e).into()),
        };
        match listed {
            Ok((secret, m)) => Ok(MadePassword {
                name: what.name.clone(),
                address: m.address,
                secret: secret.expose().to_string(),
                tag,
            }),
            Err(why) => {
                if let Err(e) = remove_password(&client(), &account, &tag).await {
                    let e = format!("{:#}", anyhow::Error::from(e));
                    warn!(%project, error = %e, "an app password nobody knows may stay until the next run");
                }
                Err(why)
            }
        }
    }

    /// Wait until the mail server of the VM that is up takes connections. Nothing is sent, so this
    /// may try again and again, as a call that makes something may not.
    async fn listens(&self, plane: &MailboxPlane, connect: &impl Connect) -> Result<()> {
        let incarnation = self.marker(&plane.project_id).await;
        let door = Patient(Door {
            platform: &self.platform,
            store: &self.store,
            plane,
            while_it_is: PlaneState::On,
            incarnation: incarnation.context("its VM is down")?,
            until: Instant::now() + LISTENS_MOST,
            port: HTTP_PORT,
            connect,
        });
        let dialed = timeout(LISTENS_MOST, door.dial()).await;
        dialed.context("its mail server takes too long to listen")??;
        Ok(())
    }

    pub(super) async fn marker(&self, project: &str) -> Option<u64> {
        let plat = self.platform.lock().await;
        incarnation(&plat, &vm_id(project, VmRole::Mail))
    }

    /// Whether to wake `plane`, whose VM is down: only where the ports are shut until it has run.
    /// Then it is entered as one that is being woken.
    pub(super) fn begin_wake(&self, plane: &MailboxPlane) -> bool {
        let store = &self.store;
        // Rows that can't be read shut the ports too, but no run would change that.
        if !store.mail_sign_in_shut(&plane.mbx_id).unwrap_or(false)
            || blocked(store, &plane.project_id)
        {
            return false;
        }
        let mut notes = self.notes.lock().unwrap();
        let now = Instant::now();
        let woken = notes.wakes.get(&plane.mbx_id).copied();
        let (n, next) = woken.unwrap_or((0, now));
        if now < next || !notes.busy.insert(plane.mbx_id.clone()) {
            return false;
        }
        let n = n.saturating_add(1);
        let next = now + doubled(WAKE_AGAIN, WAKE_AGAIN_MOST, n);
        notes.wakes.insert(plane.mbx_id.clone(), (n, next));
        true
    }

    /// The next round finds it up and listening, and sees to its accounts.
    pub(super) async fn wake_shut(&self, plane: &MailboxPlane, connect: &impl Connect) {
        let project = &plane.project_id;
        info!(%project, "waking the mail VM: it has to hear of what was taken away");
        if let Err(e) = (self.wake)(vm_id(project, VmRole::Mail)).await {
            warn!(%project, error = ?e, "mail VM not woken; its client ports stay shut");
            return;
        }
        // Or that round's run fails, and the ports stay shut for a pause more.
        if let Err(e) = self.listens(plane, connect).await {
            warn!(%project, error = format!("{e:#}"), "mail VM woken, but its mail server doesn't answer");
        }
    }
}

/// The account of the mailbox, if it can be given an app password now.
fn ready(store: &Store, what: &PasswordRequest) -> Result<String, Not> {
    let rows = store.list_mailboxes(&what.project_id)?;
    let rows = rows.ok_or(MailboxRefusal::NotEnabled)?;
    let m = rows.into_iter().find(|m| m.id == what.mailbox_id);
    let m = m.ok_or(MailboxRefusal::NotFound)?;
    m.can_have_password()?;
    Ok(m.vm_account_id.ok_or(MailboxRefusal::NotReady)?)
}

fn list(store: &Store, what: &PasswordRequest, tag: &str) -> Result<Mailbox, Not> {
    let by = By {
        tenant_id: &what.tenant_id,
        platform_domain: "", // no rule for this asks
        operator: what.operator,
        first: None,
    };
    let new = NewAppPassword {
        mailbox_id: &what.mailbox_id,
        tag,
        name: &what.name,
    };
    let now = jkbase_control::auth::timestamp();
    Ok(store.add_app_password(&what.project_id, by, new, now)??)
}
