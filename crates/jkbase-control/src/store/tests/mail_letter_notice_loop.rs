//! Notices on their way into the mailboxes: the loop, on a clock that a test moves, with mail
//! servers that do what the test says.

use super::mail_personal::{JO, X, Y, ready, write};
use super::mail_send::{NOW, SUFFIX, ok, sender};
use super::mailboxes::{FREE, ROOM};
use super::*;
use crate::mail::inbound::{AppOutcome, InboundEdge, InboundHost};
use crate::mail::letter_notices::{AT_ONCE, letter_notice_loop};
use crate::mail::mailbox_deliver::{MailboxHost, Message, Times, Tried};
use crate::store::test_support::by;
use axum::body::Bytes;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::{Instant, sleep};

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

#[derive(Clone, Copy)]
enum Does {
    Take,
    /// Not this one.
    No,
    Full,
    Down,
    /// Never answers.
    Hang,
    /// After so many seconds.
    Late(u64, &'static Does),
}

/// Every try: when, for whom, what.
type Tries = Arc<Mutex<Vec<(Instant, String, String)>>>;
type During = Box<dyn FnMut(&str) + Send>;

#[derive(Clone, Default)]
struct Host {
    /// By whom a notice is about, else by whose it is.
    does: Arc<Mutex<BTreeMap<String, Does>>>,
    tries: Tries,
    /// Is told the text of each notice while the VM is at it.
    during: Arc<Mutex<Option<During>>>,
}

#[async_trait::async_trait]
impl MailboxHost for Host {
    async fn deliver(&self, _: &ReadyCopy, _: &mut Message, _: Times) -> Tried {
        panic!("no mail from outside")
    }

    async fn notify(&self, _: &MailboxPlane, to: &Mailbox, text: &[u8], _: Times) -> Tried {
        let text = String::from_utf8(text.to_vec()).unwrap();
        if let Some(during) = &mut *self.during.lock().unwrap() {
            during(&text);
        }
        let mut does = {
            let does = self.does.lock().unwrap();
            let about = does
                .iter()
                .find(|(who, _)| text.contains(&format!("Your letter to {who} ")));
            let does = about.map(|a| a.1).or(does.get(&to.address));
            does.copied().unwrap_or(Does::Take)
        };
        let new = (Instant::now(), to.address.clone(), text);
        self.tries.lock().unwrap().push(new);
        loop {
            does = match does {
                Does::Take => return Tried::Stored,
                Does::No => return Tried::NotThisOne("no".into()),
                Does::Full => return Tried::Held(HeldWhy::NoRoom, "full".into()),
                Does::Down => return Tried::NoVm("down".into()),
                Does::Hang => std::future::pending().await,
                Does::Late(secs, then) => {
                    sleep(Duration::from_secs(secs)).await;
                    *then
                }
            };
        }
    }
}

struct Post {
    _d: tempfile::TempDir,
    s: Store,
    host: Host,
    edge: Arc<InboundEdge>,
    looks: tokio::task::JoinHandle<()>,
    begun: Instant,
    /// The store's clock.
    now: AtomicU64,
}

/// Project a, whose mail server runs if `on`, and the loop.
fn post(on: bool) -> Post {
    let (_d, s, _) = ready();
    if on {
        run(&s, "a");
    }
    let host = Host::default();
    let mut edge = InboundEdge::new(s.clone(), Arc::new(App), SUFFIX);
    edge.mailboxes = true;
    edge.mailbox_host = Some(Arc::new(host.clone()));
    let edge = Arc::new(edge);
    Post {
        _d,
        s,
        host,
        looks: tokio::spawn(letter_notice_loop(edge.clone())),
        edge,
        begun: Instant::now(),
        now: NOW.into(),
    }
}

pub(super) fn run(s: &Store, project: &str) {
    let seen = s.mailbox_plane(project).unwrap().unwrap();
    let p = s.record_mail_vm(&seen).unwrap().plane;
    s.step_mailbox_plane(&p, PlaneStep::On).unwrap().unwrap();
}

impl Post {
    /// Each a second after the last, so it is known whose waits longest.
    fn fail(&self, from: &str, to: &[&str]) {
        fail(&self.s, from, to, self.now.fetch_add(1, Ordering::Relaxed));
    }

    fn does(&self, who: &str, what: Does) {
        self.host.does.lock().unwrap().insert(who.into(), what);
    }

    fn during(&self, f: impl FnMut(&str) + Send + 'static) {
        *self.host.during.lock().unwrap() = Some(Box::new(f));
    }

    /// Since the last time this was asked: the second of each try, and for whom.
    fn tried_at(&self) -> Vec<(u64, String)> {
        let tries = std::mem::take(&mut *self.host.tries.lock().unwrap());
        let second = |t: Instant| (t - self.begun).as_secs();
        tries
            .into_iter()
            .map(|(t, to, _)| (second(t), to))
            .collect()
    }

    /// The minute of each.
    fn tried(&self) -> Vec<(u64, String)> {
        let tries = self.tried_at().into_iter();
        tries.map(|(t, to)| (t / 60, to)).collect()
    }

    /// By mailbox.
    fn waits(&self) -> Vec<(String, usize)> {
        let w = self.s.letter_notices("a").unwrap().unwrap();
        w.of.into_iter().map(|(m, n)| (m.address, n)).collect()
    }

    fn waiting(&self) -> usize {
        self.waits().iter().map(|w| w.1).sum()
    }

    fn target(&self, address: &str) -> MailboxTarget {
        let all = self.s.list_mailboxes("a").unwrap().unwrap();
        MailboxTarget {
            mbx_id: self.s.mailbox_plane("a").unwrap().unwrap().mbx_id,
            mailbox_id: all.into_iter().find(|m| m.address == address).unwrap().id,
        }
    }

    /// Another project like a, `{p}.example`, with one notice for jo.
    fn other(&self, p: &str) {
        let (tenant, jo) = (format!("t-{p}"), format!("jo@{p}.example"));
        sender(&self.s, p, &tenant, &format!("{p}.example"));
        let plane = self.s.enable_mailboxes(p, &tenant, ROOM, NOW).unwrap();
        assert!(matches!(plane, PlaneEnable::Enabled(_)));
        let jo = self.s.add_mailbox(p, by(&tenant), &jo, None, FREE, NOW);
        let jo = jo.unwrap().unwrap().id;
        run(&self.s, p);
        let n = serde_json::json!({
            "id": "n1", "mailbox": jo, "recipient": X, "from": JO,
            "written_unix": NOW, "at_unix": NOW, "why": "not_sent",
        });
        let key = format!("letter_notice:{p}:{jo}:{NOW:020}:n1");
        put(&self.s, MAIL_GLOBAL, &key, n.to_string().as_bytes());
    }
}

fn fail(s: &Store, from: &str, to: &[&str], now: u64) {
    let id = ok(write(s, from, to, now)).send_id;
    s.fail_mail_send(&id, None, "expired", now).unwrap();
}

/// The row that was there.
fn put(
    s: &Store,
    table: redb::TableDefinition<&'static str, &'static [u8]>,
    key: &str,
    row: &[u8],
) -> Option<Vec<u8>> {
    let txn = s.db.begin_write().unwrap();
    let was = {
        let mut t = txn.open_table(table).unwrap();
        let was = t.insert(key, row).unwrap();
        was.map(|v| v.value().to_vec())
    };
    txn.commit().unwrap();
    was
}

fn each(tries: &[(u64, &str)]) -> Vec<(u64, String)> {
    tries.iter().map(|(t, to)| (*t, to.to_string())).collect()
}

#[tokio::test(start_paused = true)]
async fn a_notice_goes_to_its_writer_once() {
    let p = post(true);
    p.fail(JO, &[X, Y]);
    p.fail(AL, &[X]);
    sleep(2 * MINUTE).await;
    let texts: Vec<_> = p.host.tries.lock().unwrap().clone();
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

/// However many letters fail, the VM is asked for once in ten minutes at most: also if they come so
/// far apart that there is nothing to do at some looks, when the project's rest must not be forgotten.
#[tokio::test(start_paused = true)]
async fn letters_that_fail_dont_keep_a_vm_awake() {
    for apart in [1, 3] {
        let p = post(true);
        // Between two looks, so it is known which of them sees a letter first.
        sleep(MINUTE / 2).await;
        for _ in 0..60 / apart {
            p.fail(JO, &[X]);
            sleep(apart * MINUTE).await;
        }
        let mut minutes: Vec<u64> = p.tried().into_iter().map(|t| t.0).collect();
        minutes.dedup();
        assert!(minutes.len() <= 6, "{apart} apart: {minutes:?}");
        assert!(
            minutes.windows(2).all(|m| m[1] - m[0] >= 10),
            "{apart} apart: {minutes:?}"
        );
        sleep(11 * MINUTE).await;
        assert_eq!(p.waiting(), 0, "{apart} apart");
        p.looks.abort();
    }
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

/// One that takes them slowly has its round and no more, and in it the mailboxes take turns.
#[tokio::test(start_paused = true)]
async fn a_round_ends_and_is_shared() {
    let p = post(true);
    p.does(JO, Does::Late(8, &Does::Take));
    for _ in 0..6 {
        p.fail(JO, &[X, Y]);
    }
    p.fail(AL, &[X, Y]);
    sleep(8 * MINUTE).await;
    let tried = p.tried_at();
    let als: Vec<_> = tried.iter().filter(|t| t.1 == AL).map(|t| t.0).collect();
    assert_eq!(als, [68, 76], "one of jo's before each");
    // The last begins in the round's 56th second.
    assert_eq!(tried.last(), Some(&(116, JO.to_string())));
    assert_eq!(p.waits(), [(JO.to_string(), 4)]);
    sleep(12 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

/// Not this one, at once: the mailbox's others go in the same round, and it alone is tried again,
/// later each time.
#[tokio::test(start_paused = true)]
async fn one_that_isnt_taken_holds_up_no_other() {
    let p = post(true);
    p.does(X, Does::No);
    p.fail(JO, &[X]);
    for _ in 0..60 {
        p.fail(JO, &[Y]);
    }
    p.fail(AL, &[Y]);
    sleep(2 * MINUTE).await;
    assert_eq!(p.waits(), [(JO.to_string(), 1)]);
    assert_eq!(p.tried().len(), 62, "each once");
    sleep(150 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(11, JO), (21, JO), (41, JO), (81, JO)]));
    p.does(X, Does::Take);
    sleep(100 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
}

/// Not this one, slowly, however often: the round ends there, and the next begins with whose turn
/// it is.
#[tokio::test(start_paused = true)]
async fn slow_refusals_take_one_turn_each() {
    for secs in [30, 61] {
        let p = post(true);
        p.does(JO, Does::Late(secs, &Does::No));
        p.fail(JO, &[X, Y]);
        p.fail(AL, &[X, Y]);
        sleep(8 * MINUTE).await;
        let first = p.host.tries.lock().unwrap()[0].2.clone();
        assert_eq!(p.tried(), each(&[(1, JO)]), "{secs}");
        sleep(20 * MINUTE).await;
        assert_eq!(p.waits(), [(JO.to_string(), 2)], "{secs}");
        let texts = p.host.tries.lock().unwrap().clone();
        assert_eq!(texts[0].1, AL, "{secs}");
        let jos: Vec<_> = texts.iter().filter(|t| t.1 == JO).collect();
        assert_eq!(jos.len(), 1, "{secs}");
        assert_ne!(jos[0].2, first, "{secs}: the other one's turn");
    }
}

/// The notices of one mailbox take turns from round to round.
#[tokio::test(start_paused = true)]
async fn a_notice_that_ends_every_round_isnt_always_first() {
    for bad in [
        Does::Late(61, &Does::No),
        Does::Full,
        Does::Down,
        Does::Hang,
    ] {
        let p = post(true);
        // Whichever is first.
        p.fail(JO, &[X, Y]);
        let first = Arc::new(Mutex::new(None));
        let (does, seen) = (p.host.does.clone(), first.clone());
        p.during(move |text| {
            let about = if text.contains(X) { X } else { Y };
            seen.lock().unwrap().get_or_insert_with(|| {
                does.lock().unwrap().insert(about.into(), bad);
                about
            });
        });
        sleep(5 * MINUTE).await;
        assert!(first.lock().unwrap().is_some());
        assert_eq!(p.waiting(), 2);
        sleep(10 * MINUTE).await;
        assert_eq!(p.waiting(), 1);
    }
}

/// The VM is lost over one mailbox's notice, or never says how it went: a colleague's goes first
/// next time, and what is said too late doesn't count.
#[tokio::test(start_paused = true)]
async fn who_ended_a_round_isnt_first_in_the_next() {
    for bad in [Does::Down, Does::Hang, Does::Late(80, &Does::Take)] {
        let p = post(true);
        p.does(JO, bad);
        p.fail(JO, &[X]);
        p.fail(AL, &[X]);
        sleep(8 * MINUTE).await;
        assert_eq!(p.tried(), each(&[(1, JO)]));
        assert_eq!(p.waiting(), 2);
        sleep(10 * MINUTE).await;
        assert_eq!(p.waits(), [(JO.to_string(), 1)]);
        let to: Vec<_> = p.tried().into_iter().map(|t| t.1).collect();
        assert_eq!(to, [AL, JO]);
        p.does(JO, Does::Take);
        // The round brought something, so the VM isn't one that is down.
        sleep(8 * MINUTE).await;
        assert_eq!(p.waiting(), 0);
    }
}

/// Mail from outside is on its way into jo's mailbox, for hours.
#[tokio::test(start_paused = true)]
async fn a_mailbox_that_is_busy_holds_up_no_other() {
    let p = post(true);
    let place = p.edge.place_of(&p.target(JO)).await;
    p.fail(JO, &[X]);
    p.fail(AL, &[X]);
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried_at(), each(&[(65, AL)]));
    drop(place);
    sleep(11 * MINUTE).await;
    assert_eq!(p.waiting(), 0, "it never failed, so it doesn't rest");
}

/// Nothing is tried while the VM is left alone, and that costs the project no round.
#[tokio::test(start_paused = true)]
async fn a_vm_that_was_slow_gets_its_notices_after_its_rest() {
    let p = post(true);
    let vm = p.target(JO).mbx_id;
    p.edge.was_slow(&vm, 3 * MINUTE);
    p.fail(JO, &[X]);
    sleep(8 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(3, JO)]));
}

/// Mail from outside makes the VM slow while al waits for a place: that was no turn.
#[tokio::test(start_paused = true)]
async fn who_was_kept_waiting_in_vain_is_first_in_the_next_round() {
    let p = post(true);
    let (al, vm) = (p.target(AL), p.target(JO).mbx_id);
    let place = p.edge.place_of(&al).await;
    p.does(JO, Does::Full);
    p.fail(JO, &[X]);
    p.fail(AL, &[X]);
    sleep(Duration::from_secs(62)).await;
    assert_eq!(p.tried(), each(&[(1, JO)]));
    p.edge.was_slow(&vm, MINUTE);
    drop(place);
    sleep(15 * MINUTE).await;
    let to: Vec<_> = p.tried().into_iter().map(|t| t.1).collect();
    assert_eq!(to, [AL, JO]);
}

/// The store can't say whose the project's mailboxes are: later each time, and only this project.
#[tokio::test(start_paused = true)]
async fn a_store_that_fails_is_asked_less_and_less() {
    let p = post(true);
    p.fail(JO, &[X]);
    p.other("b");
    let row = put(&p.s, MAILBOX_PLANE, "a", b"{").unwrap();
    sleep(15 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(1, "jo@b.example")]));
    // It failed in minutes 1 and 11.
    put(&p.s, MAILBOX_PLANE, "a", &row);
    sleep(20 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(31, JO)]));
    assert_eq!(p.waiting(), 0);
}

/// The server stops after the VM took it and before that is written down.
#[tokio::test(start_paused = true)]
async fn a_restart_loses_none_and_repeats_it_as_the_same() {
    let mut p = post(true);
    p.does(JO, Does::Late(9, &Does::Take));
    p.fail(JO, &[X]);
    sleep(Duration::from_secs(65)).await;
    p.looks.abort();
    assert!((&mut p.looks).await.unwrap_err().is_cancelled());
    assert_eq!(p.waiting(), 1);
    p.looks = tokio::spawn(letter_notice_loop(p.edge.clone()));
    sleep(20 * MINUTE).await;
    let texts = p.host.tries.lock().unwrap().clone();
    assert_eq!(texts.len(), 2);
    assert!(texts[0].2.contains("Message-ID: <"));
    assert_eq!(texts[0].2, texts[1].2);
    assert_eq!(p.waiting(), 0);
}

/// Al's mailbox is deleted, or has a new address, while the VM is at jo's notice.
#[tokio::test(start_paused = true)]
async fn a_round_goes_by_what_the_mailboxes_are_now() {
    let p = post(true);
    p.fail(JO, &[X]);
    p.fail(AL, &[X]);
    let s = p.s.clone();
    p.during(move |_| {
        s.delete_mailbox("a", by("t1"), AL, NOW).unwrap().unwrap();
    });
    sleep(5 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(1, JO)]));
    *p.host.during.lock().unwrap() = None;
    p.s.restore_mailbox("a", by("t1"), AL, NOW)
        .unwrap()
        .unwrap();
    sleep(10 * MINUTE).await;
    assert_eq!(p.tried(), each(&[(11, AL)]));

    // The project's mailboxes are made anew: nothing is for the new jo.
    p.fail(JO, &[X, Y]);
    let s = p.s.clone();
    let mut again = Some(());
    p.during(move |_| {
        if again.take().is_some() {
            s.delete_mailbox_plane("a", NOW).unwrap();
            s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
            let jo = s.add_mailbox("a", by("t1"), JO, None, FREE, NOW);
            jo.unwrap().unwrap();
        }
    });
    sleep(60 * MINUTE).await;
    assert_eq!(p.tried().len(), 1);
    assert_eq!(p.waiting(), 0);
}

/// What fails while the VM has the count is in the next one, and none is told twice or not at all.
#[tokio::test(start_paused = true)]
async fn every_failure_is_told_or_counted_once() {
    let p = post(true);
    p.does(JO, Does::Full);
    for _ in 0..52 {
        p.fail(JO, &[X, Y]);
    }
    let s = p.s.clone();
    let counts = Arc::new(Mutex::new(Vec::new()));
    let seen = counts.clone();
    p.during(move |text| {
        let Some((before, _)) = text.split_once(" more letters") else {
            return;
        };
        let count = before.rsplit([' ', '\n']).next().unwrap();
        let count: usize = count.parse().unwrap();
        let mut seen = seen.lock().unwrap();
        if seen.is_empty() {
            // There has to be no room for them.
            for _ in 0..51 {
                fail(&s, JO, &[X, Y], NOW + 99);
            }
        }
        seen.push(count);
    });
    p.does(JO, Does::Take);
    sleep(30 * MINUTE).await;
    assert_eq!(p.waiting(), 0);
    let counts = counts.lock().unwrap().clone();
    let singly = p.tried().len() - counts.len();
    assert_eq!(counts.len(), 2);
    assert_eq!(singly + counts.iter().sum::<usize>(), 104 + 102);
}

/// Neither a project whose VM hangs nor a line of them keeps the others from their turn.
#[tokio::test(start_paused = true)]
async fn projects_that_hang_hold_up_no_other() {
    let p = post(true);
    let slow: Vec<String> = (0..AT_ONCE - 1).map(|i| format!("b{i}")).collect();
    for b in &slow {
        p.does(&format!("jo@{b}.example"), Does::Hang);
        p.other(b);
    }
    sleep(Duration::from_secs(90)).await;
    assert_eq!(p.tried_at().len(), slow.len());
    // All but one place is taken until 135.
    p.fail(JO, &[X]);
    sleep(Duration::from_secs(35)).await;
    assert_eq!(p.tried_at(), each(&[(120, JO)]));

    // As many as there are places, and one behind them.
    for i in 0..AT_ONCE {
        p.does(&format!("jo@c{i}.example"), Does::Hang);
        p.other(&format!("c{i}"));
    }
    p.other("d");
    sleep(5 * MINUTE).await;
    let tried = p.tried_at();
    let at = |who: &str| tried.iter().find(|t| t.1 == who).unwrap().0;
    assert_eq!((at("jo@c0.example"), at("jo@d.example")), (180, 255));
}

#[tokio::test(start_paused = true)]
async fn nothing_goes_while_the_mail_server_is_off_or_the_mailbox_deleted() {
    let p = post(false);
    p.fail(JO, &[X]);
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried(), []);
    p.s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    run(&p.s, "a");
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried(), []);
    p.s.restore_mailbox("a", by("t1"), JO, NOW)
        .unwrap()
        .unwrap();
    sleep(30 * MINUTE).await;
    assert_eq!(p.tried().len(), 1);
    assert_eq!(p.waiting(), 0);
}
