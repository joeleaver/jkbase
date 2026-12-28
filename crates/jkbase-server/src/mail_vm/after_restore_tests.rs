use super::super::keeper::tests::{Rig, enable, rig_of};
use super::super::restored::tests::{AT, held_in};
use super::*;
use crate::platform::VmLifecycle;
use jkbase_common::storage::StorageInUse;
use jkbase_control::store::test_support::{by, edit_mailbox_plane, mail_sender, put_raw_mailbox};
use jkbase_control::store::{MailboxState, Restore, UpgradeBegin};
use jkbase_mail_admin::add_password;
use jkbase_mail_admin::fake::queue::letter;
use jkbase_mail_admin::fake::{Cut, SECRET, Vm};
use serde_json::Value;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::DuplexStream;
use tokio::sync::Notify;

#[path = "after_restore_limits_tests.rs"]
mod limits;

const JO: &str = "jo@a.example";
const FRIEND: &str = "friend@else.example";
/// Deleted then: its mail would be purged at once, but for the restore.
const LONG_AGO: u64 = 1_000_000;
const ID: &str = "shop.mail";

type Act = Box<dyn Fn() + Send + Sync>;

/// The real steps, against a VM that is up as soon as it is started. Its `Vm` is what the disk holds.
struct Fake {
    vm: &'static Vm,
    starts: AtomicUsize,
    stops_at: Option<Reached>,
    /// The call to the VM that never gets anywhere.
    hangs_at: Option<usize>,
    /// Before each connection.
    slow: Option<Duration>,
    acts_at: Option<(Reached, Act)>,
    is_there: Arc<Notify>,
}

#[derive(Clone)]
struct Line {
    vm: &'static Vm,
    hangs_at: Option<usize>,
    slow: Option<Duration>,
    is_there: Arc<Notify>,
}

impl Connect for Line {
    type Stream = DuplexStream;
    async fn connect(&self, _: IpAddr, _: u16) -> Result<DuplexStream> {
        use jkbase_mail_admin::Dial;
        if let Some(slow) = self.slow {
            sleep(slow).await;
        }
        if self.hangs_at == Some(self.vm.calls.load(Ordering::Relaxed) + 1) {
            self.is_there.notify_one();
            std::future::pending::<()>().await;
        }
        (&self.vm).dial().await
    }
}

impl Fake {
    fn new(vm: &'static Vm) -> Self {
        Self {
            vm,
            starts: AtomicUsize::new(0),
            stops_at: None,
            hangs_at: None,
            slow: None,
            acts_at: None,
            is_there: Arc::default(),
        }
    }

    fn by_vm(&self) -> ByVm<Line> {
        ByVm(Line {
            vm: self.vm,
            hangs_at: self.hangs_at,
            slow: self.slow,
            is_there: self.is_there.clone(),
        })
    }
}

async fn runs(k: &Keeper) {
    let mut plat = k.platform.lock().await;
    plat.vm_states.insert(ID.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(ID);
}

#[async_trait::async_trait]
impl AfterRestore for Fake {
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        assert!(plane.in_restore() && plane.state == PlaneState::Starting);
        assert_eq!(k.platform.lock().await.mail_steps.of("shop"), Some(AT));
        assert_eq!(k.boots.available_permits(), 1);
        self.starts.fetch_add(1, Ordering::Relaxed);
        runs(k).await;
        Ok(())
    }

    async fn carry_out(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        assert_eq!(k.boots.available_permits(), 2, "others may boot");
        self.by_vm().carry_out(k, plane).await?;
        // Up to here nobody else got in: that is what the state says to all of them.
        let (store, _) = k.store_and_dir().await;
        let now = store.mailbox_plane("shop")?.unwrap();
        assert!(now.in_restore() && now.state == PlaneState::Starting);
        Ok(())
    }

    async fn clear_parked(&self, k: &Keeper, plane: &MailboxPlane) -> Result<usize> {
        self.by_vm().clear_parked(k, plane).await
    }

    async fn reached(&self, at: Reached) {
        if let Some((_, act)) = self.acts_at.as_ref().filter(|(when, _)| *when == at) {
            act();
        }
        if self.stops_at == Some(at) {
            self.is_there.notify_one();
            std::future::pending().await
        }
    }
}

/// `shop`, whose disk was put back. The copy has `jo`, with an app password revoked since; `del`, deleted
/// long ago; and an account of a mailbox the store knows nothing of. It hasn't `kim`, who had one.
struct World {
    r: Rig,
    vm: &'static Vm,
    fake: Arc<Fake>,
}

async fn world(kims_account: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    mail_sender(&store, "shop", "t1", "a.example", false, 1);
    let plane = enable(&store);
    let slot = |o: u8| (format!("tap{o}"), format!("127.0.0.{o}"), format!("m{o}"));
    store.allocate_vm(ID, "", &slot).unwrap();
    let add = |name: &str| {
        let (address, free) = (format!("{name}@a.example"), StorageInUse::default());
        let added = store.add_mailbox("shop", by("t1"), &address, None, free, LONG_AGO);
        added.unwrap().unwrap()
    };
    let jo = add("jo");
    add("del");
    let gone = store.delete_mailbox("shop", by("t1"), "del@a.example", LONG_AGO);
    gone.unwrap().unwrap();

    let vm: &'static Vm = Box::leak(Box::default());
    let client = Client::new(vm, SECRET);
    let rows = store.list_mailboxes("shop").unwrap().unwrap();
    let mut copy: Vec<Wanted> = rows.iter().map(|m| wanted(&plane, m, LONG_AGO)).collect();
    let stranger = Wanted {
        id: jkbase_control::auth::generate_mailbox_id("mb"),
        address: "old@a.example".into(),
        aliases: Vec::new(),
        ..copy.iter().find(|w| w.id == jo.id).unwrap().clone()
    };
    copy.push(stranger.clone());
    let report = reconcile(&client, &copy, |_| None).await;
    let (broken, refused) = (&report.broken, &report.refused);
    assert!(
        broken.is_none() && refused.is_empty(),
        "{broken:?} {refused:?}"
    );
    for (id, account) in &report.applied {
        if let Some(m) = rows.iter().find(|m| m.id == *id) {
            store
                .mailbox_applied(&plane.mbx_id, id, m.revision, account)
                .unwrap();
        }
        if [&jo.id, &stranger.id].contains(&id) {
            add_password(&client, id, account, "revoked").await.unwrap();
        }
    }
    let kim = add("kim");
    store
        .mailbox_applied(&plane.mbx_id, &kim.id, kim.revision, kims_account)
        .unwrap();
    vm.state.lock().unwrap().queued = vec![
        letter("out", JO, &[FRIEND]),
        letter("in", FRIEND, &[JO]),
        letter("both", JO, &[JO, FRIEND]),
        letter("del", FRIEND, &["del@a.example"]),
    ];
    vm.calls.store(0, Ordering::Relaxed);
    let r = held_in(rig_of(dir, store)).await;
    let mut w = World {
        r,
        vm,
        fake: Arc::new(Fake::new(vm)),
    };
    w.with(|_| ());
    w
}

const KIMS: &str = "i9999";

impl World {
    /// From now on the VM is asked in this way.
    fn with(&mut self, change: impl FnOnce(&mut Fake)) {
        let mut fake = Fake::new(self.vm);
        change(&mut fake);
        self.fake = Arc::new(fake);
        let keeper = Arc::get_mut(&mut self.r.keeper).expect("no step is under way");
        keeper.after_restore = self.fake.clone();
    }

    /// The server was killed, its VMs with it; the next one on the same directory.
    fn next_server(&mut self) {
        let mut plat =
            crate::platform::PlatformState::for_test(self.r.dir.path(), self.r.store.clone());
        let disks = crate::data_disk::DisksByRole::open(self.r.dir.path());
        plat.data_disk = Arc::new(disks.unwrap());
        let plat = Arc::new(tokio::sync::Mutex::new(plat));
        let about = self.r.keeper.about.clone();
        self.r.keeper = Keeper::for_test(plat, self.r.dir.path(), about);
        self.with(|_| ());
    }

    /// A round that comes as far as the fake stops or hangs, and is under way. `None`: it ended.
    async fn halted(&self) -> Option<tokio::task::JoinSet<()>> {
        let mut steps = self.r.keeper.round(true).await;
        tokio::select! {
            biased;
            () = self.fake.is_there.notified() => Some(steps),
            _ = steps.join_next() => None,
        }
    }

    async fn round(&self) {
        self.r.no_pause();
        self.r.round(true).await;
    }

    fn restore(&self) -> Restore {
        self.r.plane().restore.unwrap()
    }

    fn row(&self, name: &str) -> Mailbox {
        let rows = self.r.store.list_mailboxes("shop").unwrap().unwrap();
        let address = format!("{name}@a.example");
        rows.into_iter().find(|m| m.address == address).unwrap()
    }

    fn waiting(&self) -> Vec<String> {
        let state = self.vm.state.lock().unwrap();
        let ids = state.queued.iter().map(|l| l["id"].as_str().unwrap());
        ids.map(str::to_string).collect()
    }

    /// The accounts that say they are the mailbox `id`'s.
    fn accounts_of(&self, id: &str) -> Vec<Value> {
        let state = self.vm.state.lock().unwrap();
        let all = state.accounts.values();
        let of = |a: &&Value| a["description"].as_str().is_some_and(|d| d.contains(id));
        all.filter(of).cloned().collect()
    }

    /// Accounts with an app password that lets somebody in.
    fn open(&self) -> usize {
        let state = self.vm.state.lock().unwrap();
        let open = state.passwords.iter().filter(|(account, own)| {
            !own.is_empty()
                && state.accounts[*account]["permissions"]["disabledPermissions"]["authenticate"]
                    != true
        });
        open.count()
    }

    #[track_caller]
    fn is_shut(&self, why: &str) {
        let p = self.r.plane();
        assert!(p.in_restore() && p.state == PlaneState::Starting, "{p:?}");
        let f = self.restore().failure.expect("it is on record");
        assert!(f.why.contains(why), "{f:?}");
    }

    /// All that the steps are for, once each.
    #[track_caller]
    fn is_through(&self) {
        let p = self.r.plane();
        assert_eq!(p.state, PlaneState::On, "{p:?}");
        let r = self.restore();
        assert!(r.through_unix.is_some() && r.failure.is_none());
        assert_eq!(r.remade, [self.row("kim").id]);
        assert_eq!(self.accounts_of(&r.remade[0]).len(), 1);
        assert_eq!(self.open(), 0);
        let mut cancelled: Vec<_> = r.cancelled.iter().map(|l| l.id.as_str()).collect();
        cancelled.sort();
        assert_eq!((cancelled, r.cancelled_more), (vec!["both", "out"], 0));
        assert_eq!(self.waiting(), ["in", "both", "del"]);
        let state = self.vm.state.lock().unwrap();
        let parked = &state.queued[1]["recipients"][FRIEND];
        assert!(parked["retryDue"].as_str().unwrap() > "2200", "{parked}");
        for ours in [&state.queued[0], &state.queued[1]] {
            let end = &ours["recipients"][JO]["expires"]["expiresAt"];
            assert!(end.as_str().unwrap() > "2026-12-05", "it had time again");
        }
        assert!(state.sent.is_empty() && state.notices.is_empty());
        drop(state);
        // Its mail stays, though its time was up long ago.
        let del = self.row("del");
        assert_eq!(del.state, MailboxState::Deleted);
        assert_eq!(self.accounts_of(&del.id).len(), 1);
    }
}

#[tokio::test]
async fn the_steps_are_done_and_only_then_it_opens() {
    let w = world(KIMS).await;
    let upgrade = w.r.store.begin_mail_upgrade(&w.r.plane(), false, 1);
    assert!(matches!(upgrade.unwrap(), UpgradeBegin::NotOn(_)));
    w.round().await;
    w.is_through();
    assert_eq!(w.fake.starts.load(Ordering::Relaxed), 1);
    assert_eq!(w.r.keeper.platform.lock().await.mail_steps.of("shop"), None);
}

/// Before each call to the VM, or after it and before its answer; then the next server does it all. The
/// account made for `kim` has the very id the lost one had: only what was on record before tells of it.
#[tokio::test]
async fn killed_at_any_call_nothing_is_lost_or_done_twice() {
    let first = world(KIMS).await;
    first.round().await;
    let kims = first.accounts_of(&first.row("kim").id);
    let kims = kims[0]["id"].as_str().unwrap();
    for unheard in [false, true] {
        let mut calls = 0;
        for n in 1.. {
            let mut w = world(kims).await;
            match unheard {
                true => *w.vm.cut.lock().unwrap() = Some((n, Cut::Unheard)),
                false => w.with(|f| f.hangs_at = Some(n)),
            }
            // Dropped, it is dead where it was.
            let killed = w.halted().await.is_some();
            if w.r.plane().state == PlaneState::On {
                w.is_through();
                break;
            }
            assert!(killed || unheard);
            *w.vm.cut.lock().unwrap() = None;
            w.next_server();
            w.round().await;
            w.is_through();
            calls = n;
        }
        assert!(calls > 20, "{calls}");
    }
}

#[tokio::test]
async fn killed_between_two_steps_it_begins_anew() {
    for at in [
        Reached::Up,
        Reached::RemadeListed,
        Reached::AccountsMade,
        Reached::AccountsNoted,
        Reached::Cancelled,
        Reached::Renewed,
        Reached::AllDone,
    ] {
        let mut w = world(KIMS).await;
        w.with(|f| f.stops_at = Some(at));
        drop(w.halted().await.expect("it stops there"));
        assert!(w.r.plane().in_restore(), "{at:?}");
        w.next_server();
        w.round().await;
        w.is_through();
    }
}

/// Revoked, off, deleted, or its queue dropped: at once, wherever it is, also while its VM hangs.
#[tokio::test]
async fn the_steps_end_with_their_plane() {
    let revoke: fn(&World) = |w| {
        w.r.store.revoke_mail("shop", "", 2).unwrap();
    };
    let off: fn(&World) = |w| {
        edit_mailbox_plane(&w.r.store, "shop", |p| {
            (p.state, p.state_seq) = (PlaneState::Off, p.state_seq + 1);
        })
    };
    let delete: fn(&World) = |w| {
        assert!(w.r.store.delete_mailbox_plane("shop", 2).unwrap());
    };
    for (change, stops_at, hangs_at) in [
        (revoke, Some(Reached::Up), None),
        (revoke, Some(Reached::Cancelled), None),
        (off, Some(Reached::AccountsNoted), None),
        (off, None, Some(5)),
        (delete, Some(Reached::RemadeListed), None),
        (delete, None, Some(12)),
    ] {
        let mut w = world(KIMS).await;
        w.with(|f| (f.stops_at, f.hangs_at) = (stops_at, hangs_at));
        let mut steps = w.halted().await.expect("it is under way");
        change(&w);
        let ended = timeout(Duration::from_secs(5), steps.join_next()).await;
        ended.expect("the keeper waits for it").unwrap().unwrap();
        w.round().await;
        assert_ne!(w.r.vm().await, Some(VmLifecycle::Running));
        if let Some(p) = w.r.store.mailbox_plane("shop").unwrap() {
            assert!(p.in_restore() && p.reserved_mem_mib == 0, "{p:?}");
            assert_eq!(p.restore.unwrap().failure, None, "nothing failed");
        } else {
            assert!(!w.r.disk().exists());
        }
        assert_eq!(w.fake.starts.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_vm_that_hangs_is_put_down_and_tried_again_later() {
    let mut w = world(KIMS).await;
    w.with(|f| f.hangs_at = Some(7));
    w.r.round(true).await;
    w.is_shut("no answer");
    assert_ne!(w.r.vm().await, Some(VmLifecycle::Running));
    // Not hammered.
    w.r.round(true).await;
    assert_eq!(w.fake.starts.load(Ordering::Relaxed), 1);
    w.with(|_| ());
    w.round().await;
    w.is_through();
}

#[tokio::test]
async fn a_vm_that_goes_away_ends_the_try() {
    let mut w = world(KIMS).await;
    w.with(|f| f.hangs_at = Some(7));
    let mut steps = w.halted().await.unwrap();
    w.r.keeper.platform.lock().await.vm_states.clear();
    let ended = timeout(Duration::from_secs(5), steps.join_next()).await;
    ended
        .expect("it waits for a VM that is gone")
        .unwrap()
        .unwrap();
    w.is_shut("went away");
}

/// It says that letters are gone, and they aren't.
#[tokio::test(start_paused = true)]
async fn a_vm_that_lies_opens_nothing() {
    let w = world(KIMS).await;
    w.vm.state.lock().unwrap().lies = true;
    w.r.round(true).await;
    w.is_shut("queue");
    assert_ne!(w.r.vm().await, Some(VmLifecycle::Running));
    assert!(w.waiting().contains(&"out".to_string()));
    let listed = w.restore().cancelled;
    assert!(listed.iter().any(|l| l.id == "out"), "what could be read");
}

#[tokio::test]
async fn a_stranger_who_can_still_sign_in_keeps_it_shut() {
    let w = world(KIMS).await;
    w.vm.state.lock().unwrap().refuses = Some("authenticate");
    w.round().await;
    w.is_shut("no known mailbox");
    assert_eq!(w.waiting().len(), 4, "no letter was touched");
    w.vm.state.lock().unwrap().refuses = None;
    w.round().await;
    w.is_through();
}

#[tokio::test]
async fn an_app_password_that_stays_keeps_it_shut() {
    let w = world(KIMS).await;
    w.vm.state.lock().unwrap().refuses = Some("remove-password");
    w.round().await;
    w.is_shut("may no longer sign in");
}

/// A mailbox the VM won't make harms nobody; it is tried again while the others are served.
#[tokio::test]
async fn what_opens_nothing_to_anybody_holds_up_nothing() {
    let w = world(KIMS).await;
    w.vm.state.lock().unwrap().refuses = Some("kim");
    w.round().await;
    assert_eq!(w.r.plane().state, PlaneState::On);
    assert_eq!(w.restore().remade, [w.row("kim").id]);
}

/// Else its mailbox's waiting mail would be cancelled as if nobody had the address.
#[tokio::test]
async fn a_mailbox_row_that_cant_be_read_cancels_no_letter() {
    let spoil = |s: &Store| {
        let mbx = s.mailbox_plane("shop").unwrap().unwrap().mbx_id;
        put_raw_mailbox(s, &mbx, "zed@a.example", b"{");
    };
    for from_the_start in [true, false] {
        let mut w = world(KIMS).await;
        match from_the_start {
            true => spoil(&w.r.store),
            false => {
                let store = w.r.store.clone();
                let act: Act = Box::new(move || spoil(&store));
                w.with(|f| f.acts_at = Some((Reached::AccountsNoted, act)));
            }
        }
        w.round().await;
        w.is_shut("can't be read");
        assert_eq!(w.waiting().len(), 4);
        assert!(w.restore().cancelled.is_empty());
        let starts = w.fake.starts.load(Ordering::Relaxed);
        assert_eq!(starts, usize::from(!from_the_start));
    }
}

/// The VM's own server isn't still while its queue is gone through.
#[tokio::test]
async fn a_letter_queued_behind_the_first_pass_doesnt_go_out() {
    let mut w = world(KIMS).await;
    let (vm, once) = (w.vm, std::sync::Once::new());
    let act: Act = Box::new(move || {
        once.call_once(|| {
            let mut state = vm.state.lock().unwrap();
            state.queued.push(letter("late", JO, &[FRIEND]));
        });
    });
    w.with(|f| f.acts_at = Some((Reached::Cancelled, act)));
    w.round().await;
    assert_eq!(w.r.plane().state, PlaneState::On);
    assert_eq!(w.waiting(), ["in", "both", "del"]);
    assert!(w.restore().cancelled.iter().any(|l| l.id == "late"));
}

/// People write again: whoever comes late with the steps in hand gets nowhere.
#[tokio::test]
async fn nothing_is_cancelled_once_it_is_through() {
    let w = world(KIMS).await;
    let plane = w.r.plane();
    runs(&w.r.keeper).await;
    let by_vm = w.fake.by_vm();
    let up = Up::of(&w.r.keeper, &plane, &by_vm.0).await.unwrap();
    let on = w.r.store.mail_restore_through(&plane, 9).unwrap();
    assert!(on.is_some());
    assert!(up.queue().await.is_err());
    assert_eq!(w.vm.calls.load(Ordering::Relaxed), 0, "it isn't even asked");
    let new = OutsideLetter {
        id: "new".into(),
        from: JO.into(),
        queued_at: None,
        to: vec![FRIEND.into()],
        stays: false,
    };
    assert!(up.list_cancelled(&[new]).is_err());
    assert_eq!(w.waiting().len(), 4);
}

/// The one way on with a queue that can't be gone through.
#[tokio::test]
async fn the_operator_can_drop_the_queue_once_the_steps_failed() {
    let mut w = world(KIMS).await;
    let ask = async |w: &World, at| {
        let said = w.r.keeper.drop_restored_queue("shop", at, "ann").await;
        said.unwrap()
    };
    assert_eq!(ask(&w, AT).await, QueueDrop::NothingFailed);
    w.vm.state.lock().unwrap().refuses = Some("out");
    w.round().await;
    w.is_shut("queue");
    assert_eq!(ask(&w, AT + 1).await, QueueDrop::NotHeld);
    w.vm.state.lock().unwrap().refuses = None;
    // A try under way goes by the queue as it was to stay: it ends, and the next needn't wait.
    w.with(|f| f.stops_at = Some(Reached::Cancelled));
    w.r.no_pause();
    let mut steps = w.halted().await.unwrap();
    let mbx_id = w.r.plane().mbx_id;
    w.r.keeper.pace(|p| p.tried(&mbx_id, Try::Boot));
    assert!(matches!(ask(&w, AT).await, QueueDrop::Asked(_)));
    let ended = timeout(Duration::from_secs(5), steps.join_next()).await;
    ended.expect("it goes on").unwrap().unwrap();
    w.with(|_| ());
    w.r.round(true).await;
    let r = w.restore();
    assert!(r.through_unix.is_some(), "{r:?}");
    assert_eq!(w.waiting(), Vec::<String>::new());
    let mut listed: Vec<_> = r.cancelled.iter().map(|l| l.id.as_str()).collect();
    listed.sort();
    assert_eq!(listed, ["both", "del", "in", "out"]);
    // It was listed for the friend alone before.
    let both = r.cancelled.iter().find(|l| l.id == "both").unwrap();
    let mut to = both.to.clone();
    to.sort();
    assert_eq!((to, both.to_more), (vec![FRIEND.into(), JO.into()], 0));
    assert_eq!(r.queue_dropped.unwrap().by, "ann");
    assert!(w.vm.state.lock().unwrap().notices.is_empty());
}

/// Asked for at the last moment: it isn't called through with the queue still there.
#[tokio::test]
async fn a_drop_that_the_steps_didnt_see_is_carried_out() {
    let mut w = world(KIMS).await;
    let (store, plane) = (w.r.store.clone(), w.r.plane());
    store.note_restore_failure(&plane, "why", 5).unwrap();
    let act: Act = Box::new(move || {
        drop(store.drop_restored_queue("shop", AT, "ann", 6).unwrap());
    });
    w.with(|f| f.acts_at = Some((Reached::AllDone, act)));
    w.round().await;
    assert!(w.r.plane().in_restore());
    assert_eq!(w.restore().failure.unwrap().times, 1, "nothing failed");
    w.with(|_| ());
    w.r.round(true).await;
    assert_eq!(w.r.plane().state, PlaneState::On);
    assert_eq!(w.waiting(), Vec::<String>::new());
}

#[tokio::test]
async fn parked_letters_are_cleared_while_it_serves() {
    let w = world(KIMS).await;
    w.round().await;
    w.is_through();
    let turn = || w.vm.state.lock().unwrap().turn(&[]);
    // `jo` still waits for it.
    w.round().await;
    assert!(w.restore().may_have_parked());
    turn();
    assert_eq!(w.waiting(), ["both"]);
    w.round().await;
    assert_eq!(w.waiting(), Vec::<String>::new());
    assert!(!w.restore().may_have_parked());
    {
        let state = w.vm.state.lock().unwrap();
        assert!(!state.sent.contains(&FRIEND.to_string()) && state.notices.is_empty());
    }
    let calls = w.vm.calls.load(Ordering::Relaxed);
    w.round().await;
    assert_eq!(w.vm.calls.load(Ordering::Relaxed), calls, "not asked again");
}

/// No wake would start it, and nothing failed.
#[tokio::test]
async fn over_its_bandwidth_cap_it_waits() {
    let w = world(KIMS).await;
    w.r.block(true);
    w.round().await;
    assert_eq!(w.fake.starts.load(Ordering::Relaxed), 0);
    assert_eq!(w.restore().failure, None);
    w.r.block(false);
    w.round().await;
    w.is_through();
}

#[tokio::test]
async fn the_operator_is_told_of_one_that_fails_for_an_hour() {
    for (secs, told) in [(ALARM_AFTER_SECS - 60, false), (ALARM_AFTER_SECS, true)] {
        let w = world(KIMS).await;
        let plane = w.r.plane();
        let first = unix_now() - secs;
        w.r.store
            .note_restore_failure(&plane, "why", first)
            .unwrap();
        w.vm.state.lock().unwrap().refuses = Some("out");
        w.round().await;
        let again = w.r.keeper.tell_hold(&plane.mbx_id, Hold::TooLong(AT));
        assert_eq!(again, !told, "{secs}");
        assert_eq!(w.restore().failure.unwrap().first_unix, first);
    }
}
