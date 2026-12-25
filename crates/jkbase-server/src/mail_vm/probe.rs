//! Does a project's mail VM take mail at all? Asked with a letter of the host's own, every five
//! minutes while something waits for it or it is shut (docs/managed-mailboxes-design.md §5.4). What
//! follows from the answers is the store's to say ([`jkbase_control::store::Probed`]).
//!
//! It takes none of the places letters have. Each VM has a task and a deadline of its own, shorter than
//! the time to the next. The plane's turn is only waited for once the answer is written down, to clean
//! up in the VM.
//!
//! **Not all at once**: after a restart of the server every VM may want one, and each is woken for it.
//! One is asked at a time in a project, [`AT_ONCE`] together, whoever waited longest first. Those that
//! said nothing the last time, or took long over it, get [`SUSPECTS`] of these and no more: VMs that
//! hang wait for each other, and the rest go on. One that comes late loses nothing by it: the hour
//! counts what was listened to.
//!
//! A stopped VM (revoked, upgrading) isn't probed: that it takes no mail is known.

use super::available;
use super::deliver::Deliverer;
use super::reconcile::{Connect, Tcp};
use anyhow::{Context, Result};
use jkbase_common::mailbox::{HTTP_PORT, INTERNAL_DOMAIN, PROBE_ADDRESS};
use jkbase_control::auth::generate_mailbox_id;
use jkbase_control::store::{Gate, MailboxPlane, PROBE_EVERY_SECS, Probed};
use jkbase_mail_admin::{Client, Delivery, Letter, Step, clear_probe, remake_probe};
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

/// VMs that are asked at the same time.
pub(super) const AT_ONCE: usize = 8;
/// Of these, such as may well use up all their time.
pub(super) const SUSPECTS: usize = 4;
/// An answer that took this long makes its VM one of them.
const SLOW: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Now {
    Idle,
    /// It has one of the places.
    Asked {
        suspect: bool,
    },
    Cleaned,
}

/// What is known of one plane, by `mbx_id`.
struct Known {
    /// It is due from then on.
    next: Instant,
    now: Now,
    /// Its last answer took long.
    slow: bool,
    /// The operator has heard that its internal mailbox can't be mended.
    told: bool,
}

/// A plane's probe, until it is over, however it ends.
struct Turn<'a> {
    known: &'a Mutex<HashMap<String, Known>>,
    mbx_id: &'a str,
}

impl Turn<'_> {
    fn is(&self, now: Now) {
        if let Some(k) = self.known.lock().unwrap().get_mut(self.mbx_id) {
            k.now = now;
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.is(Now::Idle);
    }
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

    /// Begin a probe of the planes that want one and had none for five minutes, as many as there are
    /// places for.
    pub(super) async fn round(self: &Arc<Self>) -> JoinSet<()> {
        let mut probes = JoinSet::new();
        let store = self.host.reconciler.store.clone();
        let Ok(planes) = store.list_mailbox_planes() else {
            return probes; // the keeper says so
        };
        let now = Instant::now();
        let due: Vec<MailboxPlane> = {
            let mut known = self.known.lock().unwrap();
            known.retain(|id, k| k.now != Now::Idle || planes.iter().any(|p| p.mbx_id == *id));
            let due = |p: &MailboxPlane| {
                let k = known.get(&p.mbx_id);
                k.is_none_or(|k| k.now == Now::Idle && now >= k.next)
            };
            planes.into_iter().filter(due).collect()
        };
        let sorted = tokio::task::spawn_blocking(move || {
            due.into_iter().partition(|p| {
                store.wants_probe(p).unwrap_or_else(|e| {
                    warn!(project = %p.project_id, error = format!("{e:#}"), "is its mail VM to be probed?");
                    false
                })
            })
        });
        let (wanting, others): (Vec<_>, Vec<_>) = sorted.await.unwrap_or_default();
        for plane in self.first_in_line(wanting, &others, now) {
            let this = self.clone();
            probes.spawn(async move { this.probe(&plane).await });
        }
        probes
    }

    /// Those of `wanting` that are asked now. `others` don't want to be, and begin to wait only once
    /// they do.
    fn first_in_line(
        &self,
        wanting: Vec<MailboxPlane>,
        others: &[MailboxPlane],
        now: Instant,
    ) -> Vec<MailboxPlane> {
        let mut known = self.known.lock().unwrap();
        for p in others {
            if let Some(k) = known.get_mut(&p.mbx_id) {
                k.next = now;
            }
        }
        let mut line = Vec::new();
        for p in wanting {
            let new = Known {
                next: now,
                now: Now::Idle,
                slow: false,
                told: false,
            };
            let k = known.entry(p.mbx_id.clone()).or_insert(new);
            line.push((k.next, k.slow || p.shut || p.silent.is_some(), p));
        }
        line.sort_by_key(|(since, ..)| *since);
        let asked = |s: bool| {
            let is = |k: &&Known| k.now == Now::Asked { suspect: s };
            known.values().filter(is).count()
        };
        let (mut suspects, mut all) = (asked(true), asked(true) + asked(false));
        line.retain(|(_, suspect, p)| {
            if all >= AT_ONCE || (*suspect && suspects >= SUSPECTS) {
                return false;
            }
            all += 1;
            suspects += usize::from(*suspect);
            if let Some(k) = known.get_mut(&p.mbx_id) {
                k.now = Now::Asked { suspect: *suspect };
                k.next = now + Duration::from_secs(PROBE_EVERY_SECS);
            }
            true
        });
        line.into_iter().map(|(.., p)| p).collect()
    }

    async fn probe(&self, plane: &MailboxPlane) {
        let project = &plane.project_id;
        let turn = Turn {
            known: &self.known,
            mbx_id: &plane.mbx_id,
        };
        let begun = Instant::now();
        let by = begun + PROBE_MOST;
        let (went, vm) = match timeout(PROBE_MOST, self.ask(plane, by)).await {
            Ok(went) => went,
            Err(_) => (Probed::Silent, None),
        };
        debug!(%project, ?went, "mail VM probed");
        if let Some(k) = self.known.lock().unwrap().get_mut(&plane.mbx_id) {
            k.slow = begun.elapsed() >= SLOW;
        }
        turn.is(Now::Cleaned);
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
        let (envelope, mut message) = letter.parts();
        let said = self.host.offer(plane, envelope, &mut message, vm, by);
        let went = match said.await {
            Some(Delivery::Stored) => Probed::Good,
            // Before `RCPT` it hasn't heard whose mailbox it is: a no there is one to all mail.
            Some(Delivery::Refused {
                at: Step::Mailbox | Step::Message | Step::Answer,
                ..
            }) => Probed::Refused,
            Some(_) | None => Probed::Silent,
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

#[cfg(test)]
#[path = "probe_line_tests.rs"]
mod tests;
