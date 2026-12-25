//! Does a project's mail VM take mail at all? Asked with a letter of the host's own, every five
//! minutes while something waits for it or it is shut (docs/managed-mailboxes-design.md §5.4). What
//! follows from the answers is the store's to say ([`jkbase_control::store::Probed`]).
//!
//! It takes none of the places letters have, and holds up nobody: each VM has a task and a deadline
//! of its own, shorter than the time to the next. The plane's turn is only waited for once the answer
//! is written down, to clean up in the VM.
//!
//! A stopped VM (revoked, upgrading) isn't probed: that it takes no mail is known.

use super::available;
use super::deliver::Deliverer;
use super::reconcile::{Connect, Tcp};
use anyhow::{Context, Result};
use jkbase_common::mailbox::{HTTP_PORT, INTERNAL_DOMAIN, PROBE_ADDRESS};
use jkbase_control::auth::generate_mailbox_id;
use jkbase_control::store::{Gate, MailboxPlane, PROBE_EVERY_SECS, Probed};
use jkbase_mail_admin::{Client, Delivery, Letter, clear_probe, remake_probe};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tracing::{debug, error, info, warn};

const ROUND: Duration = Duration::from_secs(10);
/// For waking the VM and the letter, as a customer's has.
const PROBE_MOST: Duration = Duration::from_secs(75);
/// For what is done in the VM after it, the wait for the plane's turn included.
const CLEAN_MOST: Duration = Duration::from_secs(60);

/// What is known of one plane, by `mbx_id`.
struct Known {
    next: Instant,
    /// The operator has heard that its internal mailbox can't be mended.
    told: bool,
}

pub(crate) struct Prober<C = Tcp> {
    host: Arc<Deliverer<C>>,
    known: Mutex<HashMap<String, Known>>,
}

impl<C: Connect> Prober<C> {
    pub(crate) fn new(host: Arc<Deliverer<C>>) -> Arc<Self> {
        Arc::new(Self {
            host,
            known: Mutex::default(),
        })
    }

    /// Begin a probe of every plane that wants one and had none for five minutes.
    pub(super) async fn round(self: &Arc<Self>) -> JoinSet<()> {
        let mut probes = JoinSet::new();
        let store = self.host.reconciler.store.clone();
        let Ok(planes) = store.list_mailbox_planes() else {
            return probes; // the keeper says so
        };
        let now = Instant::now();
        let due: Vec<MailboxPlane> = {
            let mut known = self.known.lock().unwrap();
            known.retain(|id, _| planes.iter().any(|p| p.mbx_id == *id));
            let due = |p: &MailboxPlane| known.get(&p.mbx_id).is_none_or(|k| now >= k.next);
            planes.into_iter().filter(due).collect()
        };
        let wanting = tokio::task::spawn_blocking(move || {
            let mut due = due;
            due.retain(|p| {
                store.wants_probe(p).unwrap_or_else(|e| {
                    warn!(project = %p.project_id, error = format!("{e:#}"), "is its mail VM to be probed?");
                    false
                })
            });
            due
        });
        for plane in wanting.await.unwrap_or_default() {
            let next = now + Duration::from_secs(PROBE_EVERY_SECS);
            {
                let mut known = self.known.lock().unwrap();
                let k = known
                    .entry(plane.mbx_id.clone())
                    .or_insert(Known { next, told: false });
                k.next = next;
            }
            let this = self.clone();
            probes.spawn(async move { this.probe(&plane).await });
        }
        probes
    }

    async fn probe(&self, plane: &MailboxPlane) {
        let project = &plane.project_id;
        let by = Instant::now() + PROBE_MOST;
        let (went, vm) = match timeout(PROBE_MOST, self.ask(plane, by)).await {
            Ok(went) => went,
            Err(_) => (Probed::Silent, None),
        };
        debug!(%project, ?went, "mail VM probed");
        let (store, p) = (self.host.reconciler.store.clone(), plane.clone());
        let now = (self.host.reconciler.clock)();
        let noted = tokio::task::spawn_blocking(move || store.note_probe(&p, went, now)).await;
        match noted.context("stopped").and_then(|gate| gate) {
            Ok(Gate::AsBefore) => {}
            Ok(Gate::Shut) => error!(%project,
                "a mail VM took no mail for an hour: its mailboxes take none until it does"),
            Ok(Gate::Opened) => info!(%project, "a mail VM takes mail again"),
            Err(e) => error!(%project, error = format!("{e:#}"), "a probe isn't written down"),
        }
        let Some(incarnation) = vm.filter(|_| went != Probed::Silent) else {
            return;
        };
        let cleaned = timeout(CLEAN_MOST, self.clean(plane, incarnation, went)).await;
        let cleaned = cleaned.context("it takes too long").and_then(|done| done);
        let failed = cleaned.is_err();
        let mut known = self.known.lock().unwrap();
        let Some(k) = known.get_mut(&plane.mbx_id) else {
            return;
        };
        // Once: a VM can't have it said again and again.
        if let Err(e) = cleaned
            && !k.told
        {
            error!(%project, ?went, error = format!("{e:#}"),
                "the internal mailbox of a mail VM can't be put in order");
        }
        k.told = failed;
    }

    /// Wake the VM and offer it the letter. Which start of it answered, with the answer.
    async fn ask(&self, plane: &MailboxPlane, by: Instant) -> (Probed, Option<u64>) {
        self.host.stamp(plane).await;
        let vm = match self.host.awake(plane).await {
            Ok(vm) => vm,
            Err(why) => {
                debug!(project = %plane.project_id, %why, "a probe wakes no mail VM");
                return (Probed::Silent, None);
            }
        };
        // Each is a letter of its own, or the mail program may take it for the one before.
        let id = generate_mailbox_id("probe");
        let text = format!(
            "From: <host@{INTERNAL_DOMAIN}>\r\nTo: <{PROBE_ADDRESS}>\r\n\
             Message-ID: <{id}@{INTERNAL_DOMAIN}>\r\nSubject: probe\r\n\r\nprobe\r\n"
        );
        let letter = Letter::new("", PROBE_ADDRESS, PROBE_ADDRESS, text.as_bytes())
            .expect("the host's own letter is a sound one");
        let went = match self.host.offer(plane, &letter, vm, by).await {
            Some(Delivery::Stored) => Probed::Good,
            Some(Delivery::Refused { .. }) => Probed::Refused,
            Some(Delivery::Later { .. } | Delivery::Silent { .. }) | None => Probed::Silent,
        };
        self.host.stamp(plane).await;
        (went, Some(vm))
    }

    /// Take the letter away again; make the mailbox anew if it was refused.
    async fn clean(&self, plane: &MailboxPlane, incarnation: u64, went: Probed) -> Result<()> {
        let reconciler = &self.host.reconciler;
        let by = Instant::now() + CLEAN_MOST;
        let turn = reconciler.turns.of(&plane.mbx_id);
        let _turn = turn.lock().await;
        let secret = reconciler
            .store
            .mail_management_secret(&plane.project_id, &plane.mbx_id)?;
        let door = self.host.door(plane, incarnation, HTTP_PORT, by);
        let client = Client::new(door, secret.expose());
        let done = match went {
            Probed::Refused => remake_probe(&client).await,
            Probed::Good | Probed::Silent => clear_probe(&client).await,
        };
        done.map_err(|e| anyhow::anyhow!("{e}"))
    }
}

pub(crate) async fn run(prober: Arc<Prober>) {
    if !available() {
        return;
    }
    loop {
        let mut probes = prober.round().await;
        tokio::spawn(async move {
            while let Some(end) = probes.join_next().await {
                if let Err(e) = end {
                    error!(error = %e, "a probe of a mail VM ended early");
                }
            }
        });
        tokio::time::sleep(ROUND).await;
    }
}
