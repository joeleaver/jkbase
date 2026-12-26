//! Notices on their way into the mailboxes: the loop, on a clock that a test moves, with mail
//! servers that do what the test says.

use super::mail_personal::{JO, X, Y, ready, write};
use super::mail_send::{NOW, SUFFIX, ok};
use super::*;
use crate::mail::inbound::{AppOutcome, InboundEdge, InboundHost};
use crate::mail::letter_notices::letter_notice_loop;
use crate::mail::mailbox_deliver::{MailboxHost, Message, Times, Tried};
use axum::body::Bytes;
use jkbase_common::config::MailInboundConfig;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};

const AL: &str = "al@a.example";
const MINUTE: Duration = Duration::from_secs(60);

struct App;

#[async_trait::async_trait]
impl InboundHost for App {
    fn live_inbound(&self, _: &str) -> Option<MailInboundConfig> {
        None
    }
    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: Bytes,
    ) -> AppOutcome {
        panic!("a notice is for no app")
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Does {
    Take,
    Full,
    Down,
    Hang,
    /// Takes it, after eight seconds.
    Dawdle,
    /// Not the first one it is offered, ever.
    Pick,
}

/// Every try: when, for whom, what.
type Tries = Arc<Mutex<Vec<(Instant, String, String)>>>;

struct Host {
    does: Arc<Mutex<BTreeMap<String, Does>>>,
    tries: Tries,
}

#[async_trait::async_trait]
impl MailboxHost for Host {
    async fn deliver(&self, _: &ReadyCopy, _: &mut Message, _: Times) -> Tried {
        panic!("no mail from outside")
    }

    async fn notify(&self, _: &MailboxPlane, to: &Mailbox, text: &[u8], times: Times) -> Tried {
        let text = String::from_utf8(text.to_vec()).unwrap();
        let new = (Instant::now(), to.address.clone(), text);
        self.tries.lock().unwrap().push(new);
        let does = self.does.lock().unwrap().get(&to.address).copied();
        match does.unwrap_or(Does::Take) {
            Does::Take => Tried::Stored,
            Does::Full => Tried::Held(HeldWhy::NoRoom, "full".into()),
            Does::Dawdle => {
                sleep(Duration::from_secs(8)).await;
                Tried::Stored
            }
            Does::Pick => match self.tries.lock().unwrap().len() {
                1 => Tried::NotThisOne("no".into()),
                _ => Tried::Stored,
            },
            Does::Down => Tried::NoVm("down".into()),
            Does::Hang => {
                sleep_until(times.over_by + MINUTE).await;
                Tried::Stored
            }
        }
    }
}

struct Post {
    _d: tempfile::TempDir,
    s: Store,
    does: Arc<Mutex<BTreeMap<String, Does>>>,
    tries: Tries,
    begun: Instant,
}

/// Project a, whose mail server runs if `on`, and the loop.
fn post(on: bool) -> Post {
    let (_d, s, _) = ready();
    if on {
        run(&s);
    }
    let (does, tries) = (Arc::default(), Tries::default());
    let mut edge = InboundEdge::new(s.clone(), Arc::new(App), SUFFIX);
    edge.mailboxes = true;
    edge.mailbox_host = Some(Arc::new(Host {
        does: Arc::clone(&does),
        tries: tries.clone(),
    }));
    tokio::spawn(letter_notice_loop(Arc::new(edge)));
    let begun = Instant::now();
    Post {
        _d,
        s,
        does,
        tries,
        begun,
    }
}

fn run(s: &Store) {
    let seen = s.mailbox_plane("a").unwrap().unwrap();
    let p = s.record_mail_vm(&seen).unwrap().plane;
    s.step_mailbox_plane(&p, PlaneStep::On).unwrap().unwrap();
}

impl Post {
    fn fail(&self, from: &str, to: &[&str]) {
        let id = ok(write(&self.s, from, to, NOW)).send_id;
        self.s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    }

    fn does(&self, who: &str, what: Does) {
        self.does.lock().unwrap().insert(who.into(), what);
    }

    /// The minute of each try, and for whom, since the last time this was asked.
    fn tried(&self) -> Vec<(u64, String)> {
        let tries = std::mem::take(&mut *self.tries.lock().unwrap());
        let minute = |t: Instant| (t - self.begun).as_secs() / 60;
        tries
            .into_iter()
            .map(|(t, to, _)| (minute(t), to))
            .collect()
    }

    fn waiting(&self) -> usize {
        let w = self.s.letter_notices("a").unwrap().unwrap();
        w.of.iter().map(|(_, n)| n.len()).sum()
    }
}

#[tokio::test(start_paused = true)]
async fn a_notice_goes_to_its_writer_once() {
    let p = post(true);
    p.fail(JO, &[X, Y]);
    p.fail(AL, &[X]);
    sleep(2 * MINUTE).await;
    let texts: Vec<_> = p.tries.lock().unwrap().clone();
    assert_eq!(texts.len(), 3);
    let has = |to: &str, about: &str| {
        let head = format!("To: <{to}>\r\nSubject: Your letter to {about} wasn't sent\r\n");
        texts
            .iter()
            .filter(|t| t.1 == to && t.2.contains(&head))
            .count()
    };
    assert_eq!((has(JO, X), has(JO, Y), has(AL, X)), (1, 1, 1));
    assert_eq!(p.waiting(), 0);
    p.tried();
    sleep(100 * MINUTE).await;
    assert_eq!(p.tried(), []);
}

/// However many letters fail, the VM is asked for once in ten minutes at most.
#[tokio::test(start_paused = true)]
async fn letters_that_fail_dont_keep_a_vm_awake() {
    let p = post(true);
    for _ in 0..60 {
        p.fail(JO, &[X]);
        sleep(MINUTE).await;
    }
    let mut minutes: Vec<u64> = p.tried().into_iter().map(|t| t.0).collect();
    minutes.dedup();
    assert!(minutes.len() <= 6, "{minutes:?}");
    assert!(minutes.windows(2).all(|m| m[1] - m[0] >= 10), "{minutes:?}");
    sleep(11 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_vm_that_is_down_is_left_alone_for_longer_each_time() {
    let p = post(true);
    p.does(JO, Does::Down);
    p.does(AL, Does::Down);
    p.fail(JO, &[X, Y]);
    p.fail(AL, &[X]);
    sleep(150 * MINUTE).await;
    // Ten minutes, twenty, forty, and then an hour, to the next look; one try each,
    // whoever's notice it is.
    let minutes: Vec<u64> = p.tried().into_iter().map(|t| t.0).collect();
    assert_eq!(minutes, [1, 11, 31, 71, 131]);
    p.does(JO, Does::Take);
    p.does(AL, Does::Take);
    sleep(60 * MINUTE).await;
    assert_eq!(p.tried().len(), 3);
    assert_eq!(p.waiting(), 0);
}

/// A full mailbox alone wakes nobody for hours, and holds up no colleague.
#[tokio::test(start_paused = true)]
async fn a_full_mailbox_waits_by_itself() {
    let p = post(true);
    p.does(JO, Does::Full);
    p.fail(JO, &[X, Y]);
    p.fail(AL, &[X]);
    sleep(24 * 60 * MINUTE).await;
    let tried = p.tried();
    assert_eq!(tried.iter().filter(|t| t.1 == AL).count(), 1);
    let jo = tried.iter().filter(|t| t.1 == JO).count();
    assert!((6..=9).contains(&jo), "{jo}");
    assert_eq!(p.waiting(), 2);
    p.does(JO, Does::Take);
    sleep(7 * 60 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

/// A VM that takes all the time there is gets one letter a round, and the loop goes on.
#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_ends() {
    let p = post(true);
    p.does(JO, Does::Hang);
    p.fail(JO, &[X, Y]);
    sleep(8 * MINUTE).await;
    assert_eq!(p.tried(), [(1, JO.to_string())]);
    assert_eq!(p.waiting(), 2, "what it said too late doesn't count");
    p.does(JO, Does::Take);
    sleep(60 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

/// One that takes them slowly doesn't keep its turn for ever.
#[tokio::test(start_paused = true)]
async fn a_round_ends() {
    let p = post(true);
    p.does(JO, Does::Dawdle);
    for _ in 0..6 {
        p.fail(JO, &[X, Y]);
    }
    sleep(8 * MINUTE).await;
    // The last begins in the round's 56th second.
    assert_eq!(p.tried().len(), 8);
    assert_eq!(p.waiting(), 4);
    sleep(12 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

/// The mail server takes the mailbox, but not this message: the others don't wait for it.
#[tokio::test(start_paused = true)]
async fn one_that_isnt_taken_holds_up_no_other() {
    let p = post(true);
    p.does(JO, Does::Pick);
    p.fail(JO, &[X, Y]);
    sleep(2 * MINUTE).await;
    assert_eq!(p.tries.lock().unwrap().len(), 2);
    assert_eq!(p.waiting(), 1);
    sleep(20 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

#[tokio::test(start_paused = true)]
async fn nothing_goes_while_the_mail_server_is_off_or_the_mailbox_deleted() {
    let p = post(false);
    p.fail(JO, &[X]);
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried(), []);
    let by = crate::store::test_support::by("t1");
    p.s.delete_mailbox("a", by, JO, NOW).unwrap().unwrap();
    run(&p.s);
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried(), []);
    let by = crate::store::test_support::by("t1");
    p.s.restore_mailbox("a", by, JO, NOW).unwrap().unwrap();
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried().len(), 1);
    assert_eq!(p.waiting(), 0);
}
