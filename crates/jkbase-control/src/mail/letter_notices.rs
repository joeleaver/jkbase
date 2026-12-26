//! Managed mailboxes: takes the notices about letters that failed to the mailboxes of who wrote them
//! (docs/managed-mailboxes-design.md §6.3). Which there are and whose is the store's to say
//! ([`crate::store::LetterNotice`]); here is when, and what if it can't be done.
//!
//! A notice goes like mail from outside: through the same [`MailboxHost`], in the same places
//! ([`super::mailbox_places`]), into that mailbox alone. It is deleted once the VM has it, and
//! stays however else a try ends.
//!
//! **Whose turn it is doesn't depend on how the last try ended.** Projects stand in one line, and who
//! was served goes to its end. In a project the mailbox whose last turn is longest ago is next, for
//! one notice; the turn is written down *before* anything is tried. A mailbox's own notices take
//! turns too: after one that wasn't taken comes the one behind it, also in the next round.
//!
//! How a try can end, and what it costs beside the turn:
//!
//! | | the mailbox | the round | the project's next |
//! |---|---|---|---|
//! | the VM has it | rests no more | goes on | in [`PROJECT_EVERY`] |
//! | not this one: refused or silent once the VM had taken the mailbox, or it can't be written | rests, unless another of its notices is taken | goes on, also with its other notices | same |
//! | not this mailbox: full, refused, no account, deleted, or the VM went away over it | rests | goes on without it | same |
//! | no VM: doesn't wake, isn't ready, or says nothing at all in time | – | ends | later each time, if the round brought nothing |
//! | no place: mail from outside is on its way into this mailbox or VM | – | goes on without it | in [`PROJECT_EVERY`] |
//! | the VM was slow and gets nothing for a while | keeps its turn | ends | at the next look, if that was so from the start |
//! | [`ROUND`] is over | – | ends | in [`PROJECT_EVERY`] |
//! | the store fails | – | ends | later each time |
//! | the server stops | all is forgotten | | at the first look |
//!
//! A mailbox rests for longer each time, up to [`MAILBOX_REST_MOST`], and nobody wakes a VM for it
//! alone in the meantime; a project up to [`PROJECT_REST_MOST`]. So a VM is asked for once in
//! [`PROJECT_EVERY`] at most, however many letters fail.
//!
//! If the VM took a notice and that wasn't written down (its answer was lost, the store failed, the
//! server stopped), it goes again and the mail program drops the second. A mailbox that is deleted
//! gets its notices if it comes back.

use super::inbound::InboundEdge;
use super::letter_notice_text::message;
use super::mailbox_deliver::{MailboxHost, OVER_AFTER, PLACE_WAIT, SEND_WITHIN, Times, Tried};
use crate::store::{LetterNotice, Mailbox, MailboxPlane, PlaneState, Store};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout, timeout_at};

/// Between two looks for new ones.
const LOOK_EVERY: Duration = Duration::from_secs(60);
/// Between two rounds of one project, and at first between two tries with a mailbox.
pub(crate) const PROJECT_EVERY: Duration = Duration::from_secs(600);
const PROJECT_REST_MOST: Duration = Duration::from_secs(3600);
const MAILBOX_REST_MOST: Duration = Duration::from_secs(6 * 3600);
/// Projects served at once. The others stand in line.
pub(crate) const AT_ONCE: usize = 8;
/// No further notice of a round is begun after this: a VM that takes its time holds up others.
const ROUND: Duration = Duration::from_secs(60);

/// How long something is left alone.
struct Rest {
    until: Instant,
    /// The next time.
    next: Duration,
}

impl Rest {
    fn usual() -> Self {
        Self {
            until: Instant::now() + PROJECT_EVERY,
            next: PROJECT_EVERY,
        }
    }

    /// Twice as long as after `last`, up to `most`.
    fn longer(last: Option<&Self>, most: Duration) -> Self {
        let time = last.map_or(PROJECT_EVERY, |r| r.next);
        Self {
            until: Instant::now() + time,
            next: (time * 2).min(most),
        }
    }

    fn lasts(rest: Option<&Self>) -> bool {
        rest.is_some_and(|r| Instant::now() < r.until)
    }
}

/// What is known of a project between its rounds, as long as it has notices. Only in memory: a
/// restart costs a try.
#[derive(Default)]
struct Pace {
    rest: Option<Rest>,
    /// Turns given so far.
    turns: u64,
    /// By id. One that had its turn stays, also when it has no notices left: it isn't new next time.
    mailboxes: HashMap<String, OfMailbox>,
}

#[derive(Default)]
struct OfMailbox {
    /// Its last turn; 0: none yet.
    turn: u64,
    rest: Option<Rest>,
    /// The place of the last notice that wasn't taken: the one behind it is next.
    after: Option<String>,
}

impl Pace {
    fn of(&mut self, mailbox: &str) -> &mut OfMailbox {
        self.mailboxes.entry(mailbox.into()).or_default()
    }

    /// Its last one before this.
    fn begin_turn(&mut self, mailbox: &str) -> u64 {
        self.turns += 1;
        let turn = self.turns;
        std::mem::replace(&mut self.of(mailbox).turn, turn)
    }
}

/// When a project is next, after a round.
enum Next {
    Usual,
    /// Its VM didn't take part.
    Later,
    /// Nothing was tried, and that was known at once.
    Soon,
}

/// For ever.
pub async fn letter_notice_loop(edge: Arc<InboundEdge>) {
    let Some(host) = edge.mailbox_host.clone().filter(|_| edge.mailboxes) else {
        return std::future::pending().await;
    };
    let mut paces: HashMap<String, Pace> = HashMap::new();
    let mut line = VecDeque::new();
    // In the line, or being served.
    let mut known: HashSet<String> = HashSet::new();
    let mut rounds = FuturesUnordered::new();
    let mut looks = interval_at(Instant::now() + LOOK_EVERY, LOOK_EVERY);
    looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            Some((project, pace)) = rounds.next() => {
                known.remove(&project);
                paces.insert(project, pace);
            }
            _ = looks.tick() => match ask(&edge.store, |s| s.letter_notice_projects()).await {
                Ok(have) => {
                    let have: Vec<String> = have;
                    let has: HashSet<&String> = have.iter().collect();
                    paces.retain(|p, pace| Rest::lasts(pace.rest.as_ref()) || has.contains(p));
                    for project in have {
                        let rest = paces.get(&project).and_then(|p| p.rest.as_ref());
                        if !Rest::lasts(rest) && known.insert(project.clone()) {
                            line.push_back(project);
                        }
                    }
                }
                Err(e) => tracing::error!(error = %format_args!("{e:#}"),
                    "notices about letters that failed can't be looked at"),
            },
        }
        while rounds.len() < AT_ONCE
            && let Some(project) = line.pop_front()
        {
            let pace = paces.remove(&project).unwrap_or_default();
            rounds.push(serve(&edge, &*host, project, pace));
        }
    }
}

async fn serve(
    edge: &InboundEdge,
    host: &dyn MailboxHost,
    project: String,
    mut pace: Pace,
) -> (String, Pace) {
    let next = round(edge, host, &mut pace, &project).await;
    let next = next.unwrap_or_else(|e| {
        tracing::error!(%project, error = %format_args!("{e:#}"),
            "notices about letters that failed wait");
        Next::Later
    });
    pace.rest = match next {
        Next::Usual => Some(Rest::usual()),
        Next::Later => Some(Rest::longer(pace.rest.as_ref(), PROJECT_REST_MOST)),
        Next::Soon => pace.rest,
    };
    (project, pace)
}

async fn ask<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let store = store.clone();
    let asked = tokio::task::spawn_blocking(move || f(store)).await;
    asked.context("asking the store")?
}

/// One project's. What it learns is in `pace` at once, so it may end anywhere.
async fn round(
    edge: &InboundEdge,
    host: &dyn MailboxHost,
    pace: &mut Pace,
    project: &str,
) -> Result<Next> {
    let id = project.to_string();
    let found = ask(&edge.store, move |s| s.letter_notices(&id)).await?;
    let Some(waiting) = found.filter(|w| w.plane.state == PlaneState::On) else {
        return Ok(Next::Usual);
    };
    let plane = waiting.plane;
    let mut line: Vec<String> = waiting.of.into_iter().map(|(m, _)| m.id).collect();
    line.retain(|m| !Rest::lasts(pace.of(m).rest.as_ref()));
    if line.is_empty() {
        return Ok(Next::Usual);
    }
    if edge.places.rests(&plane.mbx_id) {
        return Ok(Next::Soon);
    }
    // Of those that had none yet, the one that waited longest.
    line.sort_by_key(|m| pace.of(m).turn);
    let mut line = VecDeque::from(line);
    let begun = Instant::now();
    let mut stored = false;
    // Notices, each tried once a round, and mailboxes, which rest once for all of a round.
    let (mut refused, mut rested) = (HashSet::new(), HashSet::new());
    while begun.elapsed() <= ROUND
        && !edge.places.rests(&plane.mbx_id)
        && let Some(id) = line.pop_front()
    {
        let last = pace.begin_turn(&id);
        let (of, m, after) = (plane.clone(), id.clone(), pace.of(&id).after.clone());
        let next = ask(&edge.store, move |s| {
            s.next_letter_notice(&of, &m, after.as_deref())
        });
        let Some((mailbox, notice)) = next.await?.filter(|(_, n)| !refused.contains(&n.id)) else {
            continue;
        };
        let Some(tried) = offer(edge, host, &plane, &mailbox, &notice).await else {
            if edge.places.rests(&plane.mbx_id) {
                // Whoever has the VM's places made it slow meanwhile: that was no turn.
                pace.of(&id).turn = last;
            }
            continue;
        };
        if !matches!(tried, Tried::Stored) {
            pace.of(&id).after = Some(notice.place());
        }
        let (why, others) = match tried {
            Tried::Stored => {
                stored = true;
                pace.of(&id).rest = None;
                let project = project.to_string();
                ask(&edge.store, move |s| {
                    s.letter_notice_delivered(&project, &notice)
                })
                .await?;
                line.push_back(id);
                continue;
            }
            Tried::NoVm(why) => {
                tracing::info!(%project, %why, "notices about letters that failed wait");
                return Ok(if stored { Next::Usual } else { Next::Later });
            }
            // The next may be taken: it is about another letter.
            Tried::NotThisOne(why) => (why, true),
            Tried::Held(_, why) => (why, false),
            Tried::Answer(_) => ("the mailbox has changed".into(), false),
        };
        tracing::info!(%project, mailbox = %id, %why,
            "a notice about a letter that failed waits");
        let of = pace.of(&id);
        if rested.insert(id.clone()) {
            of.rest = Some(Rest::longer(of.rest.as_ref(), MAILBOX_REST_MOST));
        }
        refused.insert(notice.id);
        if others {
            line.push_back(id);
        }
    }
    Ok(Next::Usual)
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
