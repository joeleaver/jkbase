use super::*;
use crate::platform::VmLifecycle;
use jkbase_common::storage::StorageInUse;
use jkbase_control::store::test_support::{by, mail_sender};
use jkbase_control::store::{MailboxChange, PlaneStep};
use jkbase_mail_admin::fake::{Cut, Vm};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, DuplexStream};

#[path = "deliver_tests.rs"]
mod deliver;
#[path = "reconcile_older_store_tests.rs"]
mod older_store;
#[path = "passwords_tests.rs"]
mod passwords;

const FREE: StorageInUse = StorageInUse {
    mail_disk: 0,
    elsewhere: 0,
};
const SHOP: &str = "192.0.2.2";
const BLOG: &str = "192.0.2.3";

/// What is at an address: called with it, for each connection.
#[derive(Clone)]
struct At<F>(F);

impl<F, R> Connect for At<F>
where
    F: Fn(IpAddr) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Result<DuplexStream>> + Send,
{
    type Stream = DuplexStream;
    fn connect(&self, ip: IpAddr, _: u16) -> impl Future<Output = Result<DuplexStream>> + Send {
        (self.0)(ip)
    }
}

/// The projects `shop` and `blog` of two customers, each with a mail VM that runs.
struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    platform: Arc<Mutex<PlatformState>>,
    reconciler: Arc<Reconciler>,
    /// The VMs that were to be woken, in turn. Each is up then.
    woken: Arc<SyncMutex<Vec<String>>>,
    /// What the reconciler takes for now.
    clock: Arc<AtomicU64>,
    shop: &'static Vm,
    blog: &'static Vm,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    let platform = PlatformState::for_test(dir.path(), store.clone());
    let platform = Arc::new(Mutex::new(platform));
    for (project, tenant) in [("shop", "t1"), ("blog", "t2")] {
        let domain = format!("{project}.example");
        mail_sender(&store, project, tenant, &domain, false, 1);
        store.enable_mailboxes(project, tenant, 1 << 20, 1).unwrap();
        let plane = store.mailbox_plane(project).unwrap().unwrap();
        let plane = store.record_mail_vm(&plane).unwrap().plane;
        store.step_mailbox_plane(&plane, PlaneStep::On).unwrap();
        let id = vm_id(project, VmRole::Mail);
        let slot = |o: u8| (format!("tap{o}"), format!("192.0.2.{o}"), format!("m{o}"));
        store.allocate_vm(&id, "", &slot).unwrap();
    }
    let vm = || -> &'static Vm { Box::leak(Box::default()) };
    rig_on(dir, store, platform, (vm(), vm())).await
}

/// The host as it starts with this store, and these VMs run.
async fn rig_on(
    dir: tempfile::TempDir,
    store: Store,
    platform: Arc<Mutex<PlatformState>>,
    (shop, blog): (&'static Vm, &'static Vm),
) -> Rig {
    for project in ["shop", "blog"] {
        started(&platform, project).await;
    }
    let clock = Arc::new(AtomicU64::new(unix_now()));
    let now = clock.clone();
    let woken: Arc<SyncMutex<Vec<String>>> = Arc::default();
    let wake: WakeCallback = {
        let (woken, platform) = (woken.clone(), platform.clone());
        Arc::new(move |id: String| {
            let (woken, platform) = (woken.clone(), platform.clone());
            Box::pin(async move {
                woken.lock().unwrap().push(id.clone());
                started(&platform, id.strip_suffix(".mail").unwrap()).await;
                Ok("192.0.2.1".to_string())
            })
        })
    };
    let now = move || now.load(Ordering::Relaxed);
    let (p, s) = (platform.clone(), store.clone());
    Rig {
        dir,
        store,
        woken,
        reconciler: Reconciler::with_clock(p, s, MailSessions::new(), wake, now),
        clock,
        platform,
        shop,
        blog,
    }
}

/// Its VM runs, and it isn't the one from before.
async fn started(platform: &Mutex<PlatformState>, project: &str) {
    let id = vm_id(project, VmRole::Mail);
    let mut plat = platform.lock().await;
    plat.vm_states.insert(id.clone(), VmLifecycle::Running);
    plat.vm_incarnations.commit(&id);
}

impl Rig {
    fn add(&self, project: &str, name: &str) -> Mailbox {
        let tenant = if project == "shop" { "t1" } else { "t2" };
        let address = format!("{name}@{project}.example");
        let added = (self.store).add_mailbox(project, by(tenant), &address, None, FREE, 1);
        added.unwrap().unwrap()
    }

    fn row(&self, project: &str, name: &str) -> Mailbox {
        let address = format!("{name}@{project}.example");
        let rows = self.store.list_mailboxes(project).unwrap().unwrap();
        rows.into_iter().find(|m| m.address == address).unwrap()
    }

    /// When its mail is to be destroyed.
    fn due(&self, name: &str) -> u64 {
        let m = self.row("shop", name);
        self.plane("shop").purge_unix(&m).unwrap()
    }

    fn change(&self, name: &str, change: MailboxChange) {
        let address = format!("{name}@shop.example");
        let changed = (self.store).change_mailbox("shop", by("t1"), &address, &change, FREE, 1);
        changed.unwrap().unwrap();
    }

    fn plane(&self, project: &str) -> MailboxPlane {
        self.store.mailbox_plane(project).unwrap().unwrap()
    }

    /// Each VM at its own address.
    fn vms(&self) -> impl Connect<Stream = DuplexStream> + use<> {
        let (shop, blog) = (self.shop, self.blog);
        At(move |ip: IpAddr| async move {
            match ip.to_string().as_str() {
                SHOP => (&shop).dial().await,
                BLOG => (&blog).dial().await,
                other => panic!("nobody is at {other}"),
            }
        })
    }

    /// A round, and all runs it began. How many those were.
    async fn round(&self, connect: &impl Connect) -> usize {
        let mut runs = self.reconciler.round(connect).await;
        let n = runs.len();
        while runs.join_next().await.is_some() {}
        n
    }
}

fn calls(vm: &Vm) -> usize {
    vm.calls.load(std::sync::atomic::Ordering::Relaxed)
}

fn addresses(vm: &Vm) -> Vec<String> {
    let plain = vm.state.lock().unwrap().plain();
    let own = |a: &String| a.contains('@') && !a.ends_with("jkbase.internal");
    plain.into_keys().filter(own).collect()
}

fn suspend(suspended: bool) -> MailboxChange {
    MailboxChange {
        suspended: Some(suspended),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn each_vm_gets_its_own_mailboxes_and_a_change_goes_at_once() {
    let r = rig().await;
    r.add("shop", "jo");
    r.add("blog", "bo");
    let vms = r.vms();
    assert_eq!(r.round(&vms).await, 2);
    assert_eq!(addresses(r.shop), ["jo@shop.example"]);
    assert_eq!(addresses(r.blog), ["bo@blog.example"]);
    let jo = r.row("shop", "jo");
    assert!(!jo.pending() && jo.vm_account_id.is_some());

    // Nothing to do, until something is changed.
    assert_eq!(r.round(&vms).await, 0);
    r.change("jo", suspend(true));
    assert!(r.row("shop", "jo").pending());
    assert_eq!(r.round(&vms).await, 1);
    assert!(!r.row("shop", "jo").pending());
    // Another start of the VM: its disk may have lost the last of it.
    started(&r.platform, "blog").await;
    assert_eq!(r.round(&vms).await, 1);
    // For drift, and for what they use: of a hostile one, cut short.
    for account in r.shop.state.lock().unwrap().accounts.values_mut() {
        account["usedDiskQuota"] = u64::MAX.into();
    }
    tokio::time::advance(AGAIN).await;
    assert_eq!(r.round(&vms).await, 2);
    let after = r.row("shop", "jo");
    assert_eq!(after.used_bytes, 2 * Store::MAX_MAILBOX_QUOTA);
    assert!(after.used_unix.is_some() && !after.pending());
    assert_eq!(r.row("blog", "bo").used_bytes, 0);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_whose_time_is_up_goes_from_the_vm_first() {
    let r = rig().await;
    let jo = r.add("shop", "jo");
    let vms = r.vms();
    r.round(&vms).await;
    let delete = |now| {
        let done = (r.store).delete_mailbox("shop", by("t1"), "jo@shop.example", now);
        done.unwrap().unwrap()
    };
    delete(unix_now() - Store::MAILBOX_KEPT_SECS + 1000);
    r.round(&vms).await;
    assert_eq!(addresses(r.shop), ["jo@shop.example"], "it can come back");
    let back = (r.store).restore_mailbox("shop", by("t1"), "jo@shop.example", unix_now());
    back.unwrap().unwrap();
    r.round(&vms).await;

    delete(unix_now());
    let due = r.due("jo");
    r.clock.store(due, Ordering::Relaxed);
    // It says it did, and didn't: then its address isn't free either.
    r.shop.state.lock().unwrap().lies = true;
    assert_eq!(r.round(&vms).await, 1);
    let mbx_id = r.plane("shop").mbx_id;
    assert!(!r.store.mailbox_purged(&mbx_id, &jo.id).unwrap());
    r.shop.state.lock().unwrap().lies = false;
    assert_eq!(r.round(&vms).await, 0, "paced");
    tokio::time::advance(RETRY_FIRST).await;
    r.round(&vms).await;
    assert!(addresses(r.shop).is_empty());
    assert!(r.store.mailbox_purged(&mbx_id, &jo.id).unwrap());
    assert!(r.store.list_mailboxes("shop").unwrap().unwrap().is_empty());
    assert_eq!(r.round(&vms).await, 0, "that was no new change");
}

#[tokio::test]
async fn only_one_that_is_on_and_runs_is_asked() {
    let r = rig().await;
    r.add("shop", "jo");
    let nobody = At(|ip| async move { panic!("asked {ip}") });
    let id = vm_id("shop", VmRole::Mail);
    let blog = vm_id("blog", VmRole::Mail);
    r.platform.lock().await.vm_states.remove(&blog);
    let asleep = [
        None,
        Some(VmLifecycle::Hibernated),
        Some(VmLifecycle::Waking),
        Some(VmLifecycle::Hibernating),
    ];
    for state in asleep {
        let mut plat = r.platform.lock().await;
        plat.vm_states.remove(&id);
        plat.vm_states.extend(state.map(|s| (id.clone(), s)));
        drop(plat);
        assert_eq!(r.round(&nobody).await, 0, "{state:?}");
        let plat = r.platform.lock().await;
        assert_eq!(plat.vm_states.get(&id).copied(), state, "left as it was");
    }
    started(&r.platform, "shop").await;
    r.platform.lock().await.vm_incarnations.retire(&id);
    assert_eq!(r.round(&nobody).await, 0, "about to go");
    started(&r.platform, "shop").await;
    let step = |step| r.store.step_mailbox_plane(&r.plane("shop"), step).unwrap();
    step(PlaneStep::Starting);
    assert_eq!(r.round(&nobody).await, 0);
    step(PlaneStep::On);
    r.store.revoke_mail("shop", "", 2).unwrap();
    assert_eq!(r.round(&nobody).await, 0);
}

/// What can happen while a connection is opened, so that somebody else may be at the other end.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Replaced,
    Asleep,
    Retired,
    Restarted,
    Revoked,
    Moved,
    /// And this is the way it goes otherwise.
    Nothing,
}

#[tokio::test]
async fn the_secret_goes_to_no_vm_that_got_the_address_in_between() {
    use Meanwhile::*;
    for what in [
        Replaced, Asleep, Retired, Restarted, Revoked, Moved, Nothing,
    ] {
        let r = rig().await;
        r.add("shop", "jo");
        r.platform.lock().await.vm_states.remove("blog.mail");
        let secret = (r.store)
            .mail_management_secret("shop", &r.plane("shop").mbx_id)
            .unwrap();
        let heard: Arc<SyncMutex<Vec<tokio::task::JoinHandle<Vec<u8>>>>> = Arc::default();
        let connect = {
            let (heard, platform, store) = (heard.clone(), r.platform.clone(), r.store.clone());
            At(move |_| {
                let (heard, platform, store) = (heard.clone(), platform.clone(), store.clone());
                async move {
                    let (ours, mut theirs) = tokio::io::duplex(1 << 16);
                    let listens = tokio::spawn(async move {
                        let mut all = vec![0; 1 << 12];
                        let mut n = 0;
                        // To the end of the request's head, or until it hangs up.
                        while !all[..n].windows(4).skip(28).any(|w| w == b"\r\n\r\n") {
                            match theirs.read(&mut all[n..]).await.unwrap() {
                                0 => break,
                                more => n += more,
                            }
                        }
                        all.truncate(n);
                        all
                    });
                    heard.lock().unwrap().push(listens);
                    let id = "shop.mail";
                    let plane = store.mailbox_plane("shop")?.unwrap();
                    match what {
                        Replaced => started(&platform, "shop").await,
                        Asleep => {
                            let mut plat = platform.lock().await;
                            plat.vm_states.insert(id.into(), VmLifecycle::Hibernated);
                        }
                        Retired => platform.lock().await.vm_incarnations.retire(id),
                        Restarted => {
                            let plane = store.step_mailbox_plane(&plane, PlaneStep::Starting)?;
                            store.step_mailbox_plane(&plane.unwrap(), PlaneStep::On)?;
                        }
                        Revoked => {
                            store.revoke_mail("shop", "", 2)?;
                        }
                        Moved => {
                            let mut slot = store.get_vm_allocation(id)?.unwrap();
                            slot.ip = "192.0.2.9".into();
                            store.save_vm_allocation(&slot)?;
                        }
                        Nothing => {}
                    }
                    Ok(ours)
                }
            })
        };
        assert_eq!(r.round(&connect).await, 1);
        let heard = std::mem::take(&mut *heard.lock().unwrap());
        assert_eq!(heard.len(), 1, "{what:?}");
        for listens in heard {
            let bytes = listens.await.unwrap();
            if let Nothing = what {
                use base64::Engine;
                let text = String::from_utf8_lossy(&bytes[28..]).into_owned();
                let login = text.lines().find_map(|l| l.split_once("Basic "));
                let login = base64::engine::general_purpose::STANDARD.decode(login.unwrap().1);
                let login = String::from_utf8(login.unwrap()).unwrap();
                assert!(login.ends_with(secret.expose()));
            } else {
                assert_eq!(bytes, b"", "{what:?}");
            }
        }
        assert!(r.row("shop", "jo").pending());
    }
}

#[tokio::test(start_paused = true)]
async fn one_that_never_answers_delays_nobody_and_is_asked_less_and_less() {
    let r = rig().await;
    r.add("shop", "jo");
    r.add("blog", "bo");
    let blog = r.blog;
    let lines: Arc<SyncMutex<Vec<DuplexStream>>> = Arc::default();
    let connect = {
        let lines = lines.clone();
        At(move |ip: IpAddr| {
            let lines = lines.clone();
            async move {
                if ip.to_string() == BLOG {
                    return (&blog).dial().await;
                }
                let (ours, theirs) = tokio::io::duplex(1 << 16);
                lines.lock().unwrap().push(theirs);
                Ok(ours)
            }
        })
    };
    let begun = Instant::now();
    let mut runs = r.reconciler.round(&connect).await;
    assert_eq!(runs.len(), 2);
    runs.join_next().await.unwrap().unwrap();
    assert!(!r.row("blog", "bo").pending());
    assert_eq!(begun.elapsed(), Duration::ZERO);
    // It is still at it, and neither the platform nor the next round waits.
    assert_eq!(lines.lock().unwrap().len(), 1);
    assert!(r.platform.try_lock().is_ok());
    assert_eq!(r.round(&connect).await, 0);
    runs.join_next().await.unwrap().unwrap();
    assert_eq!(begun.elapsed().as_secs(), 10);

    let mut pauses = Vec::new();
    r.platform.lock().await.vm_states.remove("blog.mail");
    for _ in 0..7 {
        let ended = Instant::now();
        while r.round(&connect).await == 0 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        // The call takes ten.
        pauses.push(ended.elapsed().as_secs() - 10);
    }
    assert_eq!(pauses, [30, 60, 120, 240, 480, 600, 600]);
    // It answers again: at the next try all is well.
    tokio::time::advance(RETRY_MOST).await;
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(!r.row("shop", "jo").pending());
    assert_eq!(r.round(&r.vms()).await, 0);
}

#[tokio::test(start_paused = true)]
async fn nonsense_is_believed_in_nothing_and_a_panic_holds_nothing() {
    let r = rig().await;
    r.add("shop", "jo");
    r.platform.lock().await.vm_states.remove("blog.mail");
    let before = r.row("shop", "jo");
    let answers = [
        "",
        "SSH-2.0-OpenSSH\r\n",
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n[]",
        "HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nnull",
        "HTTP/1.1 401 No\r\ncontent-length: 0\r\n\r\n",
        "HTTP/1.1 200 OK\r\ncontent-length: 99999999999\r\n\r\n{",
    ];
    for answer in answers {
        let says = At(move |_| async move {
            let (ours, mut theirs) = tokio::io::duplex(1 << 16);
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = theirs.read(&mut [0; 28]).await;
                let _ = theirs.write_all(answer.as_bytes()).await;
            });
            Ok(ours)
        });
        tokio::time::advance(RETRY_MOST).await;
        assert_eq!(r.round(&says).await, 1, "{answer:?}");
        assert_eq!(r.row("shop", "jo"), before, "{answer:?}");
    }
    tokio::time::advance(RETRY_MOST).await;
    let panics = At(|_| async { panic!("a run that panics, as it should here") });
    assert_eq!(r.round(&panics).await, 1);
    assert_eq!(r.round(&panics).await, 0, "paced all the same");
    tokio::time::advance(RETRY_MOST).await;
    assert_eq!(r.round(&r.vms()).await, 1);
    assert!(!r.row("shop", "jo").pending());
}

/// Cut short at each call in turn, before it was done or after: what is noted is so, and the next
/// run does the rest.
#[tokio::test(start_paused = true)]
async fn a_run_cut_short_is_taken_up_again() {
    for how in [Cut::Unsent, Cut::Unheard] {
        for at in 1.. {
            let r = rig().await;
            let gone = r.add("shop", "al");
            r.platform.lock().await.vm_states.remove("blog.mail");
            let vms = r.vms();
            r.round(&vms).await;
            // One to purge, one to change, one to make.
            let al = (r.store).delete_mailbox("shop", by("t1"), "al@shop.example", 1);
            al.unwrap().unwrap();
            r.add("shop", "jo");
            r.add("shop", "mo");
            *r.shop.cut.lock().unwrap() = Some((calls(r.shop) + at, how));
            r.round(&vms).await;
            let was_cut = calls(r.shop) >= r.shop.cut.lock().unwrap().unwrap().0;
            let there = addresses(r.shop);
            for m in r.store.list_mailboxes("shop").unwrap().unwrap() {
                assert!(m.pending() || there.contains(&m.address), "{how:?} {at}");
            }
            let mbx_id = r.plane("shop").mbx_id;
            if r.store.mailbox_purged(&mbx_id, &gone.id).unwrap() {
                assert!(!there.contains(&gone.address), "{how:?} {at}");
            }
            tokio::time::advance(AGAIN).await;
            r.round(&vms).await;
            assert_eq!(addresses(r.shop), ["jo@shop.example", "mo@shop.example"]);
            let rows = r.store.list_mailboxes("shop").unwrap().unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|m| !m.pending()), "{how:?} {at}");
            if !was_cut {
                assert!(at > 5, "it was never cut");
                break;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn two_at_one_plane_take_turns() {
    let r = rig().await;
    r.add("shop", "jo");
    r.platform.lock().await.vm_states.remove("blog.mail");
    let vms = r.vms();
    // Somebody else is at it: a run waits, and then goes by what the store says by then.
    let turn = r.reconciler.turns.of(&r.plane("shop").mbx_id);
    let held = turn.lock().await;
    let mut runs = r.reconciler.round(&vms).await;
    let waits = tokio::time::timeout(Duration::from_secs(60), runs.join_next()).await;
    assert!(waits.is_err() && calls(r.shop) == 0);
    r.add("shop", "mo");
    drop(held);
    runs.join_next().await.unwrap().unwrap();
    assert_eq!(addresses(r.shop), ["jo@shop.example", "mo@shop.example"]);

    r.change("jo", suspend(true));
    let who: Arc<SyncMutex<Vec<u8>>> = Arc::default();
    let named = |name: u8| {
        let (who, shop) = (who.clone(), r.shop);
        At(move |_| {
            who.lock().unwrap().push(name);
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                (&shop).dial().await
            }
        })
    };
    let plane = r.plane("shop");
    let up = r.platform.lock().await.vm_incarnations.current("shop.mail");
    let run = async |name| {
        let connect = named(name);
        let run = (r.reconciler).run(&r.store, &plane, up.unwrap(), &connect);
        assert!(run.await.done);
    };
    tokio::join!(run(1), run(2));
    let mut who = who.lock().unwrap().clone();
    who.dedup();
    assert_eq!(who, [1, 2], "one after the other");
}

#[tokio::test]
async fn a_run_that_took_too_long_opens_nothing_more() {
    let r = rig().await;
    let plane = r.plane("shop");
    let door = Door {
        platform: &r.platform,
        store: &r.store,
        plane: &plane,
        while_it_is: PlaneState::On,
        incarnation: (r.platform.lock().await.vm_incarnations)
            .current("shop.mail")
            .unwrap(),
        until: Instant::now(),
        port: HTTP_PORT,
        connect: &At(|ip| async move { panic!("asked {ip}") }),
    };
    let ended = door.dial().await.unwrap_err();
    assert!(ended.to_string().contains("too long"), "{ended:#}");
}

/// The kernel must not go on saying the secret to whoever gets the address next.
#[tokio::test]
async fn a_connection_forgets_soon_what_isnt_heard() {
    let server = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let stream = TcpStream::connect(server.local_addr().unwrap())
        .await
        .unwrap();
    for unheard in [UNHEARD_MOST, LETTER_UNHEARD_MOST] {
        forgetful(&stream, unheard).unwrap();
        let socket = socket2::SockRef::from(&stream);
        assert_eq!(socket.linger().unwrap(), Some(Duration::ZERO));
        assert_eq!(socket.tcp_user_timeout().unwrap(), Some(unheard));
    }
}

/// The disk may be from before an undelete that the store doesn't know of either.
#[tokio::test]
async fn nothing_is_purged_from_a_restored_disk_that_isnt_through() {
    let r = rig().await;
    r.add("shop", "jo");
    let gone = (r.store).delete_mailbox("shop", by("t1"), "jo@shop.example", 1);
    let gone = gone.unwrap().unwrap();
    let late = 9 * Store::MAILBOX_KEPT_SECS;
    let access = || super::wanted(&r.plane("shop"), &gone, late).access;
    assert_eq!(access(), Access::Purge);
    let mbx_id = r.plane("shop").mbx_id;
    (r.store)
        .hold_restored_mail("shop", &mbx_id, 1, 1, late)
        .unwrap();
    assert_eq!(access(), Access::Deleted);
}
