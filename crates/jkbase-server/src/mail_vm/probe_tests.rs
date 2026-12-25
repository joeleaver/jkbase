//! Probes of mail VMs, with the letters' rig around them.

use super::*;
use crate::mail_vm::probe::Prober;
use jkbase_common::mailbox::PROBE_ADDRESS;
use jkbase_control::store::{MailboxRcpt, PROBE_EVERY_SECS, PlaneStep, SHUT_AFTER_SECS};

const REFUSED: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "550 no\r\n"];
const LATER: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "451 no\r\n"];
const EVERY: Duration = Duration::from_secs(PROBE_EVERY_SECS);

impl Mail {
    fn prober<F, R>(&self, says: Says, on: F) -> Arc<Prober<Vms<F>>>
    where
        F: Fn(IpAddr, u16) -> R + Clone + Send + Sync + 'static,
        R: Future<Output = Result<()>> + Send,
    {
        Prober::new(Arc::new(self.by(says, on)))
    }

    /// A letter of jo's waits after a failed try.
    fn waits(&self) {
        let copy = self.copy("shop", "jo", "in_01").copy;
        let t = self.target("shop", "jo");
        let store = &self.r.store;
        let held = store.hold_mailbox_copy(&t, &copy.in_id, HeldWhy::Failed, false, 1);
        assert!(held.unwrap());
    }

    fn takes(&self, address: &str) -> bool {
        let said = self.r.store.mailbox_rcpt(address).unwrap();
        matches!(said, MailboxRcpt::Take { .. })
    }

    fn later(&self, by: u64) {
        self.r.clock.fetch_add(by, Ordering::Relaxed);
    }
}

/// A round and all its probes. How many those were.
async fn round<C: Connect>(p: &Arc<Prober<C>>) -> usize {
    let mut probes = p.round().await;
    let n = probes.len();
    while let Some(end) = probes.join_next().await {
        end.unwrap();
    }
    n
}

/// Rounds for `secs`, by both clocks.
async fn rounds<C: Connect>(m: &Mail, p: &Arc<Prober<C>>, secs: u64) -> usize {
    let (until, mut n) = (Instant::now() + Duration::from_secs(secs), 0);
    while Instant::now() < until {
        let begun = Instant::now();
        n += round(p).await;
        sleep(EVERY.saturating_sub(begun.elapsed())).await;
        m.later(begun.elapsed().as_secs());
    }
    n
}

#[tokio::test(start_paused = true)]
async fn it_is_asked_only_while_something_waits_and_cleaned_up_after() {
    let m = mail().await;
    let p = m.prober(WELL, plain);
    assert_eq!(round(&p).await, 0);
    m.waits();
    (m.r.platform.lock().await.vm_states).insert(ID.into(), VmLifecycle::Hibernated);
    let left = {
        let mut vm = m.r.shop.state.lock().unwrap();
        vm.letter("jo@shop.example", "hers").unwrap();
        vm.letter(PROBE_ADDRESS, "probe").unwrap()
    };
    assert_eq!(round(&p).await, 1);
    assert_eq!(*m.r.woken.lock().unwrap(), [ID]);
    let heard = m.letters();
    let said = format!("MAIL FROM:<>\r\nRCPT TO:<{PROBE_ADDRESS}>\r\nDATA\r\n");
    assert!(heard.len() == 1 && heard[0].contains(&said), "{heard:?}");
    {
        let vm = m.r.shop.state.lock().unwrap();
        let all: Vec<_> = vm.letters.values().flat_map(|l| l.keys()).collect();
        assert!(all.len() == 1 && *all[0] != left, "jo's stays");
    }
    // Not again before its time, and then with another letter.
    assert_eq!(round(&p).await, 0);
    sleep(EVERY).await;
    assert_eq!(round(&p).await, 1);
    let heard = m.letters();
    assert_ne!(heard[0], heard[1]);
}

#[tokio::test(start_paused = true)]
async fn an_hour_without_an_answer_shuts_that_project_and_a_good_probe_opens_it() {
    let silent: Says = &["220 hi\r\n"];
    // One that turns everybody away takes no mail either, whatever it says to the probe's address.
    let nobody: Says = &["554 no\r\n"];
    let hello: Says = &["220 hi\r\n", "550 no\r\n"];
    let sender: Says = &["220 hi\r\n", "250 hi\r\n", "550 no\r\n"];
    for says in [silent, LATER, nobody, hello, sender] {
        let m = mail().await;
        m.waits();
        let p = m.prober(says, plain);
        rounds(&m, &p, SHUT_AFTER_SECS - 2 * PROBE_EVERY_SECS).await;
        assert!(m.takes("jo@shop.example"));
        // Another process goes on counting where this one was.
        let p = m.prober(says, plain);
        rounds(&m, &p, 4 * PROBE_EVERY_SECS).await;
        assert!(!m.takes("jo@shop.example") && m.takes("bo@blog.example"));
        // Stopped, it isn't asked.
        let shop = m.r.plane("shop");
        m.r.store
            .step_mailbox_plane(&shop, PlaneStep::Starting)
            .unwrap();
        sleep(EVERY).await;
        assert_eq!(round(&p).await, 0);
        let shop = m.r.plane("shop");
        m.r.store.step_mailbox_plane(&shop, PlaneStep::On).unwrap();
        assert_eq!(round(&m.prober(WELL, plain)).await, 1);
        assert!(m.takes("jo@shop.example"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_probe_never_shuts_and_has_its_mailbox_made_anew() {
    let m = mail().await;
    m.waits();
    let old = (m.r.shop.state.lock().unwrap()).account_at(PROBE_ADDRESS);
    let p = m.prober(REFUSED, plain);
    assert!(rounds(&m, &p, 2 * SHUT_AFTER_SECS).await > 20);
    assert!(m.takes("jo@shop.example"));
    let new = (m.r.shop.state.lock().unwrap()).account_at(PROBE_ADDRESS);
    assert!(new.is_some() && new != old);
    // Nor one that can't be made anew, and a project that is shut opens.
    let shut = m.prober(LATER, plain);
    rounds(&m, &shut, SHUT_AFTER_SECS + 2 * PROBE_EVERY_SECS).await;
    assert!(!m.takes("jo@shop.example"));
    m.r.shop.state.lock().unwrap().refuses = Some("probe");
    assert_eq!(round(&m.prober(REFUSED, plain)).await, 1);
    assert!(m.takes("jo@shop.example"));
}

/// One probe hangs at every step there is, the cleaning included; the other project's is done.
#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_holds_up_no_other_probe_and_no_lock_for_long() {
    let m = mail().await;
    m.waits();
    let bo = m.copy("blog", "bo", "in_02").copy;
    let t = m.target("blog", "bo");
    let store = &m.r.store;
    store
        .hold_mailbox_copy(&t, &bo.in_id, HeldWhy::Failed, false, 1)
        .unwrap();
    for hung in [LMTP_PORT, HTTP_PORT] {
        let p = m.prober(WELL, move |ip: IpAddr, port| async move {
            if ip.to_string() == SHOP && port == hung {
                std::future::pending::<()>().await;
            }
            Ok(())
        });
        let begun = Instant::now();
        let mut probes = p.round().await;
        assert_eq!(probes.len(), 2);
        probes.join_next().await.unwrap().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(5));
        drop(m.r.platform.lock().await);
        probes.join_next().await.unwrap().unwrap();
        assert!(begun.elapsed() < EVERY);
        let turn = m.r.reconciler.turns.of(&m.r.plane("shop").mbx_id);
        assert!(turn.try_lock().is_ok());
    }
}

/// The errors the operator reads, as text.
#[derive(Clone, Default)]
struct Alerts(Arc<SyncMutex<Vec<u8>>>);

impl std::io::Write for Alerts {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Alerts {
    fn of_the_mailbox(&self) -> usize {
        let all = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        all.matches("can't be put in order").count()
    }
}

/// A VM that refuses for ever would write a line every five minutes.
#[tokio::test(start_paused = true)]
async fn a_probe_mailbox_that_cant_be_mended_is_said_once() {
    let alerts = Alerts::default();
    let to = alerts.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_writer(move || to.clone())
        .finish();
    let _on = tracing::subscriber::set_default(sub);
    let m = mail().await;
    m.waits();
    let p = m.prober(REFUSED, plain);
    let refuses = |what| m.r.shop.state.lock().unwrap().refuses = what;
    refuses(Some("probe"));
    rounds(&m, &p, 4 * PROBE_EVERY_SECS).await;
    assert_eq!(alerts.of_the_mailbox(), 1);
    // Mended, and broken once more: that is news.
    refuses(None);
    rounds(&m, &p, PROBE_EVERY_SECS).await;
    refuses(Some("probe"));
    rounds(&m, &p, 2 * PROBE_EVERY_SECS).await;
    assert_eq!(alerts.of_the_mailbox(), 2);
}
