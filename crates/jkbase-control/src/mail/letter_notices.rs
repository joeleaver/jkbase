//! Managed mailboxes: takes the notices about letters that failed to the mailboxes of who wrote them
//! (docs/managed-mailboxes-design.md §6.3). Which there are and whose is the store's to say
//! ([`crate::store::LetterNotice`]); here is when, and what if it can't be done.
//!
//! A notice goes like mail from outside: through the same [`MailboxHost`], in the same places
//! ([`super::mailbox_places`]), into that mailbox alone. It is deleted once the VM has it. If the
//! server stops in between, it goes again and the mail program drops the second.
//!
//! **A notice may wake a VM, but not as often as letters fail:** once in [`PROJECT_EVERY`], and what
//! has come together by then goes at once. A VM that doesn't wake is left alone for longer each
//! time, and so is a mailbox that takes nothing, as a full one: nobody wakes a VM for it alone in the
//! meantime. A mailbox that is deleted gets its notices if it comes back.
//!
//! The pace is only in memory: a restart costs a try.

use super::inbound::InboundEdge;
use super::letter_notice_text::message;
use super::mailbox_deliver::{MailboxHost, OVER_AFTER, PLACE_WAIT, SEND_WITHIN, Times, Tried};
use crate::store::{LetterNotice, Mailbox, MailboxPlane, PlaneState, Store};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout, timeout_at};

/// Between two looks for new ones.
const LOOK_EVERY: Duration = Duration::from_secs(60);
/// Between two rounds of one project, and at first between two tries with a mailbox.
pub(crate) const PROJECT_EVERY: Duration = Duration::from_secs(600);
const PROJECT_REST_MOST: Duration = Duration::from_secs(3600);
const MAILBOX_REST_MOST: Duration = Duration::from_secs(6 * 3600);
/// Projects served at once.
const AT_ONCE: usize = 8;
/// No further notice of a round is begun after this: a VM that takes its time holds up others.
const ROUND: Duration = Duration::from_secs(60);

/// How long something is left alone.
struct Rest {
    until: Instant,
    /// The next time.
    next: Duration,
}

/// By project, and by mailbox within it.
#[derive(Default)]
struct Pace(HashMap<(String, String), Rest>);

impl Pace {
    fn rests(&self, project: &str, mailbox: &str) -> bool {
        let rest = self.0.get(&(project.into(), mailbox.into()));
        rest.is_some_and(|r| Instant::now() < r.until)
    }

    /// For [`PROJECT_EVERY`], and if it went `ill`, twice as long each time up to `most`.
    fn rest(&mut self, project: &str, mailbox: &str, ill: bool, most: Duration) {
        let key = (project.into(), mailbox.into());
        let was = self.0.get(&key).map_or(PROJECT_EVERY, |r| r.next);
        let (time, next) = match ill {
            true => (was, (was * 2).min(most)),
            false => (PROJECT_EVERY, PROJECT_EVERY),
        };
        let until = Instant::now() + time;
        self.0.insert(key, Rest { until, next });
    }
}

/// What a round learnt.
#[derive(Default)]
struct Round {
    /// The VM didn't take part.
    no_vm: bool,
    /// By mailbox: whether it took all it was given.
    mailboxes: Vec<(String, bool)>,
}

/// For ever.
pub async fn letter_notice_loop(edge: Arc<InboundEdge>) {
    let mut pace = Pace::default();
    loop {
        sleep(LOOK_EVERY).await;
        if let Err(e) = look(&edge, &mut pace).await {
            tracing::error!(error = %format_args!("{e:#}"),
                "notices about letters that failed can't be looked at");
        }
    }
}

async fn look(edge: &Arc<InboundEdge>, pace: &mut Pace) -> Result<()> {
    let Some(host) = edge.mailbox_host.clone().filter(|_| edge.mailboxes) else {
        return Ok(());
    };
    let projects = ask(&edge.store, |s| s.letter_notice_projects()).await?;
    {
        let has: HashSet<&String> = projects.iter().collect();
        let now = Instant::now();
        pace.0.retain(|(p, _), r| now < r.until || has.contains(p));
    }
    let due = projects.into_iter().filter(|p| !pace.rests(p, ""));
    let due: Vec<String> = due.collect();
    let known = &*pace;
    let rounds = futures_util::stream::iter(due).map(|project| {
        let host = host.clone();
        async move {
            let went = round(edge, &*host, known, &project).await;
            (project, went)
        }
    });
    let rounds: Vec<_> = rounds.buffer_unordered(AT_ONCE).collect().await;
    for (project, went) in rounds {
        let round = match went {
            Ok(Some(round)) => round,
            // Nothing was asked of the VM.
            Ok(None) => Round::default(),
            Err(e) => {
                tracing::error!(%project, error = %format_args!("{e:#}"),
                    "notices about letters that failed wait");
                pace.rest(&project, "", true, PROJECT_REST_MOST);
                continue;
            }
        };
        pace.rest(&project, "", round.no_vm, PROJECT_REST_MOST);
        for (mailbox, well) in round.mailboxes {
            if well {
                pace.0.remove(&(project.clone(), mailbox));
            } else {
                pace.rest(&project, &mailbox, true, MAILBOX_REST_MOST);
            }
        }
    }
    Ok(())
}

async fn ask<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let store = store.clone();
    let asked = tokio::task::spawn_blocking(move || f(store)).await;
    asked.context("asking the store")?
}

/// One project's. `None` if there is nobody to give one to now.
async fn round(
    edge: &InboundEdge,
    host: &dyn MailboxHost,
    pace: &Pace,
    project: &str,
) -> Result<Option<Round>> {
    let id = project.to_string();
    let found = ask(&edge.store, move |s| s.letter_notices(&id)).await?;
    let Some(mut waiting) = found.filter(|w| w.plane.state == PlaneState::On) else {
        return Ok(None);
    };
    waiting.of.retain(|(m, _)| !pace.rests(project, &m.id));
    if waiting.of.is_empty() || edge.places.rests(&waiting.plane.mbx_id) {
        return Ok(None);
    }
    let begun = Instant::now();
    let mut round = Round::default();
    'mailboxes: for (mailbox, notices) in &waiting.of {
        let mut well = true;
        for notice in notices {
            if begun.elapsed() > ROUND {
                break 'mailboxes;
            }
            let (id, n) = (project.to_string(), notice.clone());
            let closed = ask(&edge.store, move |s| s.close_letter_notice(&id, &n)).await?;
            let Some(notice) = closed else {
                continue;
            };
            let Some(tried) = offer(edge, host, &waiting.plane, mailbox, &notice).await else {
                // Mail from outside has the VM's places.
                break 'mailboxes;
            };
            let (why, all) = match tried {
                Tried::Stored => {
                    let (id, told) = (project.to_string(), notice);
                    ask(&edge.store, move |s| s.letter_notice_delivered(&id, &told)).await?;
                    continue;
                }
                Tried::NoVm(why) => {
                    tracing::info!(%project, %why, "notices about letters that failed wait");
                    round.no_vm = true;
                    break 'mailboxes;
                }
                // The next may be taken: it is about another letter.
                Tried::NotThisOne(why) => (why, false),
                Tried::Held(_, why) => (why, true),
                Tried::Answer(_) => ("the mailbox has changed".into(), true),
            };
            tracing::info!(%project, mailbox = %mailbox.id, %why,
                "a notice about a letter that failed waits");
            well = false;
            if all {
                break;
            }
        }
        round.mailboxes.push((mailbox.id.clone(), well));
    }
    Ok(Some(round))
}

/// `None`: there was no place for it, and nothing was tried.
async fn offer(
    edge: &InboundEdge,
    host: &dyn MailboxHost,
    plane: &MailboxPlane,
    mailbox: &Mailbox,
    notice: &LetterNotice,
) -> Option<Tried> {
    let Some(text) = message(notice, &mailbox.address) else {
        return Some(Tried::NotThisOne("it can't be written".into()));
    };
    let to = MailboxTarget {
        mbx_id: plane.mbx_id.clone(),
        mailbox_id: mailbox.id.clone(),
    };
    let place = timeout(PLACE_WAIT, edge.places.take(&to)).await.ok();
    let _place = place.flatten().filter(|_| !edge.places.rests(&to.mbx_id))?;
    let began = Instant::now();
    let times = Times {
        send_by: began + SEND_WITHIN,
        over_by: began + OVER_AFTER,
    };
    let tried = timeout_at(times.over_by, host.notify(plane, mailbox, &text, times)).await;
    let tried = tried.unwrap_or_else(|_| Tried::NoVm("it took too long".into()));
    let stored = matches!(tried, Tried::Stored);
    edge.places.took(&to.mbx_id, began.elapsed(), stored);
    Some(tried)
}
