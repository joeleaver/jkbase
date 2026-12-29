//! App passwords and whoever lost one, with the reconciler's rig around them.

use super::*;
use crate::boot::mailbox_ports::backend;
use futures_util::future::join_all;
use jkbase_control::api::{MadePassword, MailAccess, PasswordError, PasswordRequest};
use jkbase_control::store::{AppPasswordState, MailboxRefusal};
use jkbase_proxy::WakeError;
use jkbase_proxy::mail_ports::sessions::MailSession;
use jkbase_proxy::mail_ports::{MailBackend, MailLookup};

const JO: &str = "jo@shop.example";
const ID: &str = "shop.mail";
/// The connection a password is made over, from 1: before it come a look whether anyone listens, and
/// the question whose the account is.
const MAKES: usize = 3;

/// Only the shop's VM runs, with an account for jo.
async fn with_jo() -> Rig {
    let r = rig().await;
    r.platform.lock().await.vm_states.remove("blog.mail");
    r.add("shop", "jo");
    assert_eq!(r.round(&r.vms()).await, 1);
    r
}

impl Rig {
    async fn make_over(&self, connect: &impl Connect) -> Result<MadePassword, PasswordError> {
        let what = PasswordRequest {
            project_id: "shop".into(),
            tenant_id: "t1".into(),
            operator: false,
            mailbox_id: self.row("shop", "jo").id,
            name: "phone".into(),
        };
        self.reconciler.password(&what, connect).await
    }

    async fn make(&self) -> MadePassword {
        let made = self.make_over(&self.vms()).await;
        made.unwrap_or_else(|e| panic!("{}", told(&e)))
    }

    fn revoke(&self, tag: &str) {
        let done = (self.store).revoke_app_password("shop", by("t1"), JO, tag, 1);
        done.unwrap().unwrap();
    }

    fn ports(&self) -> Arc<dyn MailBackend> {
        let wake = self.reconciler.wake.clone();
        backend(self.store.clone(), self.platform.clone(), wake)
    }

    fn open(&self) -> bool {
        match self.ports().find(&self.plane("shop").mbx_id) {
            MailLookup::Serve(_) => true,
            MailLookup::TryAgain => false,
            MailLookup::Unknown => panic!("unknown"),
        }
    }

    fn lets_in(&self, made: &MadePassword) -> bool {
        self.shop.state.lock().unwrap().lets_in(&made.secret)
    }

    fn listed(&self) -> Vec<String> {
        let jo = self.row("shop", "jo");
        jo.active_passwords().map(|p| p.tag.clone()).collect()
    }

    fn tags(&self) -> Vec<String> {
        self.shop.state.lock().unwrap().tags()
    }

    fn session(&self) -> MailSession {
        let from = "192.0.2.77:4000".parse().unwrap();
        let open = self.reconciler.sessions.open(ID, from, 9, 9);
        open.unwrap_or_else(|_| panic!("no slot"))
    }

    async fn sleeps(&self) {
        let mut plat = self.platform.lock().await;
        plat.vm_states.insert(ID.into(), VmLifecycle::Hibernated);
    }

    fn woken(&self) -> usize {
        self.woken.lock().unwrap().len()
    }

    /// The shop's VM, and `at` is called before the nth connection to it, from 1.
    fn vm_and<F>(&self, at: F) -> impl Connect<Stream = DuplexStream> + use<F>
    where
        F: Fn(usize) + Clone + Send + Sync + 'static,
    {
        let (shop, n) = (self.shop, Arc::new(AtomicU64::new(0)));
        At(move |_| {
            at(n.fetch_add(1, Ordering::Relaxed) as usize + 1);
            async move { (&shop).dial().await }
        })
    }
}

fn told(e: &PasswordError) -> String {
    match e {
        PasswordError::Refused(r) => format!("{r:?}"),
        PasswordError::Unavailable => "unavailable".into(),
    }
}

/// Takes a connection, and never says anything.
fn hangs() -> impl Connect {
    let lines: Arc<SyncMutex<Vec<DuplexStream>>> = Arc::default();
    At(move |_| {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        lines.lock().unwrap().push(theirs);
        async move { Ok(ours) }
    })
}

#[tokio::test(start_paused = true)]
async fn one_is_made_listed_and_told_and_the_host_keeps_no_secret() {
    let r = with_jo().await;
    let made = r.make().await;
    assert_eq!((&*made.address, &*made.name), (JO, "phone"));
    assert!(r.lets_in(&made));
    assert_eq!(r.listed(), [made.tag.as_str()]);
    let kept = std::fs::read(r.dir.path().join("s.redb")).unwrap();
    let has = |what: &str| kept.windows(what.len()).any(|w| w == what.as_bytes());
    assert!(has(&made.tag) && !has(&made.secret));
    assert!(r.open(), "nobody lost anything");
    r.round(&r.vms()).await;
    assert!(r.lets_in(&made) && r.listed().len() == 1);

    // Asleep: woken for it, and for one that would be refused it isn't.
    r.sleeps().await;
    r.make().await;
    assert_eq!(r.woken(), 1);
    r.sleeps().await;
    r.change("jo", suspend(true));
    let refused = r.make_over(&r.vms()).await.err().unwrap();
    assert_eq!(told(&refused), "Suspended");
    assert_eq!(r.woken(), 1);
}

/// Awake, and its mail server listens only later: longer than one call may take.
#[tokio::test(start_paused = true)]
async fn a_vm_that_starts_from_cold_is_waited_for() {
    let r = with_jo().await;
    let slow = || {
        let (shop, up) = (r.shop, Instant::now() + Duration::from_secs(20));
        At(move |_| async move {
            if Instant::now() < up {
                return Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused).into());
            }
            (&shop).dial().await
        })
    };
    r.sleeps().await;
    let before = calls(r.shop);
    let made = r.make_over(&slow()).await;
    let made = made.unwrap_or_else(|e| panic!("{}", told(&e)));
    assert!(r.lets_in(&made) && r.tags() == [made.tag.as_str()]);
    assert_eq!(calls(r.shop) - before, MAKES, "each call once");

    // To take it away again, one round wakes the VM and the next is through.
    r.round(&r.vms()).await;
    r.revoke(&made.tag);
    r.sleeps().await;
    let slow = slow();
    assert_eq!(r.round(&slow).await, 1);
    assert_eq!(r.round(&slow).await, 1);
    assert!(r.open() && !r.lets_in(&made));

    // One that never listens.
    let nobody = At(|_| async {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        Err::<DuplexStream, _>(anyhow::Error::from(refused))
    });
    let begun = Instant::now();
    let none = r.make_over(&nobody).await.err().unwrap();
    assert_eq!(told(&none), "unavailable");
    assert!(begun.elapsed() <= crate::mail_vm::passwords::LISTENS_MOST + Duration::from_secs(1));
}

/// Whether it was done isn't known then. Asked again, the VM would have answered.
#[tokio::test(start_paused = true)]
async fn a_password_whose_answer_is_lost_isnt_asked_for_again() {
    let r = with_jo().await;
    *r.shop.cut.lock().unwrap() = Some((calls(r.shop) + MAKES, Cut::Unheard));
    assert!(r.make_over(&r.vms()).await.is_err());
    assert!(r.tags().is_empty() && r.listed().is_empty());
}

#[tokio::test]
async fn a_mailbox_the_vm_doesnt_have_yet_gets_none() {
    let r = rig().await;
    r.add("shop", "jo");
    let refused = r.make_over(&r.vms()).await.err().unwrap();
    assert_eq!(told(&refused), format!("{:?}", MailboxRefusal::NotReady));
    assert_eq!(calls(r.shop), 0);
}

/// The host stops, or a call gets lost, at any point: the VM is left with none that isn't listed.
#[tokio::test(start_paused = true)]
async fn cut_short_anywhere_it_leaves_none_the_store_doesnt_list() {
    for how in [None, Some(Cut::Unsent), Some(Cut::Unheard)] {
        // The first connection asks nothing, so it has no answer to lose.
        let first = if how == Some(Cut::Unheard) { 2 } else { 1 };
        for at in first.. {
            let r = with_jo().await;
            let made = match how {
                Some(how) => {
                    *r.shop.cut.lock().unwrap() = Some((calls(r.shop) + at, how));
                    r.make_over(&r.vms()).await.ok()
                }
                // The whole host, as the nth connection was to be made.
                None => {
                    let (shop, n) = (r.shop, Arc::new(AtomicU64::new(0)));
                    let stops = At(move |_| {
                        let stop = n.fetch_add(1, Ordering::Relaxed) as usize + 1 == at;
                        async move {
                            if stop {
                                std::future::pending::<()>().await;
                            }
                            (&shop).dial().await
                        }
                    });
                    let within = Duration::from_secs(5);
                    let made = tokio::time::timeout(within, r.make_over(&stops)).await;
                    made.ok().and_then(Result::ok)
                }
            };
            let was_cut = made.is_none();
            assert_eq!(r.listed().len(), usize::from(!was_cut), "{how:?} {at}");
            let r = rig_on(r.dir, r.store, r.platform, (r.shop, r.blog)).await;
            r.round(&r.vms()).await;
            r.round(&r.vms()).await;
            assert_eq!(r.tags(), r.listed(), "{how:?} {at}");
            if let Some(made) = made {
                assert!(r.lets_in(&made));
                assert!(at > MAKES, "it was never cut");
                break;
            }
        }
    }
}

/// Without a restart too: whatever failed, the next round looks.
#[tokio::test(start_paused = true)]
async fn one_that_couldnt_be_undone_goes_at_the_next_round() {
    let r = with_jo().await;
    let mut lost = false;
    for at in 2..=4 {
        // From the nth connection on nothing gets through.
        let (shop, n) = (r.shop, Arc::new(AtomicU64::new(0)));
        let breaks = At(move |_| {
            let nth = n.fetch_add(1, Ordering::Relaxed) + 1;
            async move {
                ensure!(nth < at, "no way there");
                (&shop).dial().await
            }
        });
        *r.shop.cut.lock().unwrap() = Some((calls(r.shop) + MAKES, Cut::Unheard));
        assert!(r.make_over(&breaks).await.is_err());
        lost |= !r.tags().is_empty();
        assert!(r.listed().is_empty());
        assert_eq!(r.round(&r.vms()).await, 1, "due at once");
        assert!(r.tags().is_empty(), "{at}");
    }
    assert!(lost, "nothing was ever left to clean up");
}

#[tokio::test(start_paused = true)]
async fn suspended_while_it_is_made_nobody_gets_it() {
    for at in 1.. {
        let r = with_jo().await;
        let (store, change) = (r.store.clone(), suspend(true));
        let connect = r.vm_and(move |n| {
            if n == at {
                let done = store.change_mailbox("shop", by("t1"), JO, &change, FREE, 1);
                done.unwrap().unwrap();
            }
        });
        match r.make_over(&connect).await {
            Err(e) => assert_eq!(told(&e), "Suspended", "{at}"),
            Ok(_) => {
                assert!(at > MAKES, "never suspended meanwhile");
                break;
            }
        }
        assert!(r.tags().is_empty() && r.listed().is_empty(), "{at}");
        assert!(!r.open());
    }
}

#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_ends_it_in_time_and_holds_no_lock() {
    let r = with_jo().await;
    let hung = hangs();
    let begun = Instant::now();
    let make = r.make_over(&hung);
    let looks = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(r.platform.try_lock().is_ok());
    };
    let (made, ()) = tokio::join!(make, looks);
    assert_eq!(told(&made.err().unwrap()), "unavailable");
    assert!(begun.elapsed() <= Duration::from_secs(40));

    // Nor does it wait for a run that takes its time.
    let turn = r.reconciler.turns.of(&r.plane("shop").mbx_id);
    let _held = turn.lock().await;
    let begun = Instant::now();
    assert!(r.make_over(&r.vms()).await.is_err());
    assert_eq!(begun.elapsed().as_secs(), 20);
}

/// A tenant who asks and asks, of a VM of theirs that never answers.
#[tokio::test(start_paused = true)]
async fn only_a_few_wait_at_one_plane() {
    let r = with_jo().await;
    let hung = hangs();
    let ask = async || {
        let begun = Instant::now();
        assert!(r.make_over(&hung).await.is_err());
        begun.elapsed()
    };
    let mut took: Vec<Duration> = join_all((0..7).map(|_| ask())).await;
    took.sort();
    assert!(took[..3].iter().all(Duration::is_zero), "{took:?}");
    assert!(took[3..].iter().all(|t| !t.is_zero()), "{took:?}");
    // Their places are free again.
    r.make().await;
}

#[tokio::test(start_paused = true)]
async fn a_revoked_one_is_out_before_the_ports_open_again() {
    let r = with_jo().await;
    let made = r.make().await;
    r.round(&r.vms()).await;
    let session = r.session();
    r.revoke(&made.tag);
    assert!(!r.open(), "by the row alone");
    r.reconciler.close("shop");
    assert!(session.cut.is_cancelled(), "at once");

    // It hangs, then it is down: shut all the while.
    assert_eq!(r.round(&hangs()).await, 1);
    assert!(!r.open() && r.lets_in(&made));
    let nobody = At(|_| async { Err::<DuplexStream, _>(anyhow::anyhow!("no route")) });
    tokio::time::advance(RETRY_MOST).await;
    assert_eq!(r.round(&nobody).await, 1);
    assert!(!r.open());
    // Asked again, it isn't paced.
    r.reconciler.close("shop");
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(r.open() && !r.lets_in(&made));
    assert_eq!(
        r.row("shop", "jo").passwords[0].state,
        AppPasswordState::Revoked
    );
}

/// It hangs for long, and is well again: the project's ports aren't shut much longer for that. What
/// isn't about a way in goes on being tried less and less.
#[tokio::test(start_paused = true)]
async fn while_the_ports_are_shut_the_pauses_stay_short() {
    let r = with_jo().await;
    let made = r.make().await;
    r.round(&r.vms()).await;
    r.revoke(&made.tag);
    let hung = hangs();
    let until_next = async |connect: &_| {
        let ended = Instant::now();
        while r.round(connect).await == 0 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        // The call takes ten.
        ended.elapsed().as_secs() - 10
    };
    assert_eq!(until_next(&hung).await, 0);
    for _ in 0..8 {
        assert_eq!(until_next(&hung).await, 30);
        assert!(!r.open());
    }
    tokio::time::advance(RETRY_SHUT).await;
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(r.open() && !r.lets_in(&made));

    r.add("shop", "al");
    assert_eq!(until_next(&hung).await, 0);
    for pause in [30, 60, 120] {
        assert_eq!(until_next(&hung).await, pause);
        assert!(r.open());
    }
}

/// Nobody told the server, as after a crash between the row and the cut.
#[tokio::test(start_paused = true)]
async fn the_cut_comes_before_the_ports_open() {
    let r = with_jo().await;
    let made = r.make().await;
    r.round(&r.vms()).await;
    let session = r.session();
    r.revoke(&made.tag);
    r.round(&r.vms()).await;
    assert!(r.open() && session.cut.is_cancelled());

    r.change("jo", suspend(true));
    let rows = r.store.list_mailboxes("shop").unwrap().unwrap();
    let report = Report {
        shut: vec![rows[0].id.clone()],
        ..Default::default()
    };
    let cuts = AtomicU64::new(0);
    let cut = || {
        assert!(!r.open());
        cuts.fetch_add(1, Ordering::Relaxed);
    };
    enter(&r.store, &r.plane("shop").mbx_id, rows, report, 1, cut);
    assert!(r.open() && cuts.into_inner() == 1);
}

#[tokio::test(start_paused = true)]
async fn a_run_that_began_before_doesnt_open_the_ports() {
    let r = with_jo().await;
    let made = r.make().await;
    r.round(&r.vms()).await;
    for again in [false, true] {
        // The second time over one that is shut already.
        let second = r.make().await;
        if again {
            r.revoke(&second.tag);
        }
        let (store, tag) = (
            r.store.clone(),
            if again { &made } else { &second }.tag.clone(),
        );
        let connect = r.vm_and(move |n| {
            if n == 1 {
                let done = store.revoke_app_password("shop", by("t1"), JO, &tag, 1);
                done.unwrap().unwrap();
            }
        });
        assert_eq!(r.round(&connect).await, 1);
        assert!(!r.open(), "{again}");
        assert_eq!(r.round(&r.vms()).await, 1);
        assert!(r.open(), "{again}");
    }
    assert!(r.tags().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_that_sleeps_is_woken_to_hear_of_it() {
    let r = with_jo().await;
    let made = r.make().await;
    r.round(&r.vms()).await;
    r.sleeps().await;
    assert_eq!(r.round(&r.vms()).await, 0);
    assert_eq!(r.woken(), 0, "for nothing else");
    r.revoke(&made.tag);
    assert_eq!(r.round(&r.vms()).await, 1);
    assert_eq!((r.woken(), r.open()), (1, false));
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(r.open() && !r.lets_in(&made));
    r.sleeps().await;
    assert_eq!(r.round(&r.vms()).await, 0);
    assert_eq!(r.woken(), 1);
}

#[tokio::test(start_paused = true)]
async fn one_that_doesnt_wake_is_tried_less_and_less_until_someone_asks_again() {
    let mut r = with_jo().await;
    let tries = Arc::new(AtomicU64::new(0));
    let wake: WakeCallback = {
        let tries = tries.clone();
        Arc::new(move |_| {
            tries.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err(WakeError::Unavailable("no".into())) })
        })
    };
    let sessions = MailSessions::new();
    let (p, s) = (r.platform.clone(), r.store.clone());
    r.reconciler = Reconciler::with_clock(p, s, sessions, wake, unix_now);
    r.change("jo", suspend(true));
    r.sleeps().await;
    let mut pauses = Vec::new();
    r.round(&r.vms()).await;
    for _ in 0..6 {
        let last = Instant::now();
        while r.round(&r.vms()).await == 0 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        pauses.push(last.elapsed().as_secs());
    }
    assert_eq!(pauses, [30, 60, 120, 240, 480, 600]);
    assert_eq!(r.round(&r.vms()).await, 0);
    r.reconciler.close("shop");
    assert_eq!(r.round(&r.vms()).await, 1);
    assert_eq!(tries.load(Ordering::Relaxed), 8);
}

/// The disk may have lost the last of it with the guest's page cache.
#[tokio::test(start_paused = true)]
async fn a_cold_start_lets_nobody_in_until_a_run_is_through() {
    let r = with_jo().await;
    let made = r.make().await;
    r.revoke(&made.tag);
    r.round(&r.vms()).await;
    let ports = r.ports();
    assert!(r.open() && ports.wake(ID).await.is_ok());
    // What the wake does, after the session that caused it was let through.
    r.store.mail_vm_starts_cold("shop").unwrap();
    assert!(ports.wake(ID).await.is_err());
    assert!(!r.open());
    r.round(&r.vms()).await;
    assert!(r.open() && ports.wake(ID).await.is_ok());
}

/// Calendar requests ask whether the address they reached is still the VM's. It is in the
/// allocation alone: a mail VM has no route.
#[tokio::test]
async fn a_mail_vm_runs_at_its_address_only_while_it_runs() {
    let r = rig().await;
    let ports = r.ports();
    let given = r.store.get_vm_allocation(ID).unwrap().unwrap().ip;
    let is = async |state: Option<VmLifecycle>| {
        let mut plat = r.platform.lock().await;
        plat.vm_states.remove(ID);
        plat.vm_states.extend(state.map(|s| (ID.to_string(), s)));
        drop(plat);
        ports.running(ID).await.map(|vm| vm.address)
    };
    assert_eq!(is(Some(VmLifecycle::Running)).await, Some(given));
    for state in [
        VmLifecycle::Hibernated,
        VmLifecycle::Waking,
        VmLifecycle::Hibernating,
    ] {
        assert_eq!(is(Some(state)).await, None, "{state:?}");
    }
    assert_eq!(is(None).await, None);
    // Started anew at the same address, it is another.
    is(Some(VmLifecycle::Running)).await;
    let before = ports.running(ID).await.unwrap();
    assert_eq!(ports.running(ID).await.as_ref(), Some(&before));
    r.platform.lock().await.vm_incarnations.commit(ID);
    let after = ports.running(ID).await.unwrap();
    assert!(after != before && after.address == before.address);
    // One that is gone, whose address the next may get.
    r.store.remove_vm_allocation(ID).unwrap();
    assert_eq!(ports.running(ID).await, None);
}
