//! What a copy does to a jailed VM that nobody kills the server of.

use super::world::Platform;
use super::*;
use crate::disk_moves::onbox::real_vm::heard_within;
use crate::disk_sleep::Sleeper;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::AtomicBool;

/// Whoever comes next can have the disk.
async fn lease_is_free(platform: &Platform, id: &str) {
    let lease = platform.lock().await.lease.clone();
    let token = lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
    lease.release(&token.unwrap()).await.unwrap();
}

/// Whether the VMM's uid can open `path`, in a jail that it is let into.
fn opens(j: &Jailed, path: &Path) -> bool {
    let uid = j.uid();
    let read = format!(
        "setpriv --reuid {uid} --regid {uid} --clear-groups dd if={} of=/dev/null bs=4k count=1 status=none && echo read",
        path.file_name().unwrap().to_str().unwrap()
    );
    let dir = path.parent().unwrap().display();
    sh(&format!("cd {dir} && {read}")).trim() == "read"
}

/// Decides whether a running mail VM can be copied at all: each copy is its disk at the pause, each way
/// back leaves node, record and hold on the one loop, and a node it kept from before opens nothing.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_moves_there_and_back() {
    let Some(j) = Jailed::boot("m") else { return };
    let (mut out, mut home) = (vec![], vec![]);
    for round in 0..10 {
        // As a VMM that may name what it has: a second name, open to all.
        let kept = j.root().join(format!("run/kept{round}"));
        std::fs::hard_link(j.root().join("drives/data"), &kept).unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(opens(&j, &kept), "this shows nothing");
        let old = j.on_loop().unwrap();
        let heard = confirmed(&j.log);
        let (trip, d, m) = j.copied();
        out.push(ms(&m));
        j.assert_named(d.node(), "there");
        assert!(!has_open(std::process::id(), &old).unwrap(), "loop A held");
        let node = std::fs::symlink_metadata(&kept).unwrap();
        assert_eq!((node.uid(), node.mode() & 0o777), (0, 0));
        assert!(!opens(&j, &kept), "a kept node opens");
        let copy = read_frozen(&d, LEN);
        wait_for(&j.log, confirmed(&j.log) + 5);
        assert!(read_frozen(&d, LEN) == copy, "it moved");
        d.still_exact().unwrap();
        let file = j.dir.join("copy.img");
        std::fs::write(&file, copy).unwrap();
        check(&file, heard);
        // Whether the kernel lets a loop be kept while the live device is over it is told, not relied on.
        let kept_early = trip.copies.keep_bound(&j.id, d.loop_dev());
        eprintln!("[jailed] keep_bound under the live device: {kept_early:?}");
        d.drop_frozen().unwrap();
        for _ in 0..10 {
            let m = trip.back(&d, &|_| {});
            assert_ne!(m.on, On::Lost, "{m:?}");
            if m.on == On::New {
                home.push(ms(&m));
                break;
            }
        }
        assert_eq!(home.len(), round + 1, "never back");
        drop(d);
        trip.sweep_clear();
        j.assert_right("back");
        j.reopen_in_the_jail();
    }
    worst("jailed, there", out.clone());
    worst("jailed, back", home.clone());
    let budget = pause::BUDGET.as_secs_f64() * 1e3;
    assert!(out.iter().chain(&home).all(|ms| *ms < budget));
    j.end_and_check();
}

/// A device that stands still, by its name: `dmsetup` finds none by its node in `/dev`. It goes on also
/// when the test fails: nothing that waits for it can be killed.
struct Suspended(String);

impl Suspended {
    fn at(node: &Path) -> Self {
        let dm = node.file_name().unwrap().to_str().unwrap();
        let name = std::fs::read_to_string(format!("/sys/class/block/{dm}/dm/name")).unwrap();
        let device = Self(name.trim().into());
        let said = sh(&format!("dmsetup suspend '{}' && echo done", device.0));
        assert!(said.contains("done"), "{said}");
        device
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        sh(&format!("dmsetup resume '{}'", self.0));
    }
}

/// Decides whether a guest that falls silent leaves what tells why, however stuck it is: here its disk's
/// device is suspended.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn what_a_silent_guest_leaves() {
    let Some(j) = Jailed::boot("q") else { return };
    let (trip, d, _) = j.copied();
    let suspended = Suspended::at(d.node());
    let begun = Instant::now();
    let n = confirmed(&j.log) + 50;
    let s = heard_within(&j.log, n, Duration::from_secs(5)).unwrap_err();
    let took = begun.elapsed();
    let file = |name: &str| {
        let text = std::fs::read(s.dir.join(name));
        String::from_utf8_lossy(&text.unwrap()).into_owned()
    };
    let state = file("state");
    eprintln!("[jailed] after {took:.1?}: {}", s.said);
    assert!(took < Duration::from_secs(120), "{took:?}");
    assert!(s.said.contains("the writes did not go on"), "{}", s.said);
    for has in [
        "state D",
        "SUSPENDED",
        "memory.pressure",
        "/proc/pressure/io",
    ] {
        assert!(state.contains(has), "no {has}: {state}");
    }
    assert!(file("console").contains("GUEST ok "));

    drop(suspended);
    let said = s.wake();
    eprintln!("[jailed] resumed: {said}");
    assert!(said.contains("the writes went on"), "{said}");
    assert!(file("metrics").contains("flush_count"));
    std::fs::remove_dir_all(&s.dir).unwrap();

    d.drop_frozen().unwrap();
    loop {
        let before = confirmed(&j.log);
        let on = trip.back(&d, &|_| {}).on;
        let after = confirmed(&j.log);
        eprintln!("[jailed] back, on {on:?}: {before} confirmed right before, {after} right after");
        if on == On::New {
            break;
        }
    }
    drop(d);
    trip.sweep_clear();
    wait_for(&j.log, confirmed(&j.log) + 3);
    j.end_and_check();
}

/// Decides whether a mail VM may wake while its sleeping disk is copied: it boots on over the copy, which
/// stays as it was, and the sweeper brings it to a loop.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_boots_during_the_copy_of_its_disk() {
    let Some(mut j) = Jailed::asleep("a") else {
        return;
    };
    let before = std::fs::read(&j.img).unwrap();
    let platform = j.platform().clone();
    let copies = j.copies();
    let at_work = copies.prepare(&j.id).unwrap();
    let d = copies.build(&j.id).unwrap().upgrade().unwrap();
    d.freeze_asleep().unwrap();
    let token = j.rt.block_on(async {
        let lease = platform.lock().await.lease.clone();
        lease.acquire(&j.id, "test-host", DISK_LEASE_TTL).await
    });
    assert!(copies.keep(&j.id, token.unwrap()).is_none());
    let view = d.open_frozen().unwrap();
    drop(d);
    assert!(read(&view, LEN) == before);
    j.start(None);
    wait_for(&j.log, 45);
    let d = copies.devices(&j.id).unwrap();
    assert!(has_open(j.pid, d.node()).unwrap(), "not over the copy");
    j.assert_named(d.node(), "booted");
    assert!(read(&view, LEN) == before, "it moved");
    d.still_exact().unwrap();
    drop((view, d));
    copies.done(&j.id, at_work);
    j.sweep_clear();
    j.assert_right("swept");
    j.reopen_in_the_jail();
    j.end_and_check();
}

/// Decides whether a mail VM may sleep while it is copied, though it keeps its disk busy: the copy reads on,
/// the lease is free when it is over, and the VM wakes on the right disk with all that it wrote.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_sleeps_during_its_copy_and_wakes() {
    let Some(mut j) = Jailed::boot_hard("s") else {
        return;
    };
    let platform = j.platform().clone();
    let heard = confirmed(&j.log);
    let (trip, d, _) = j.copied();
    let view = d.open_frozen().unwrap();
    drop(d);
    let copy = read(&view, LEN);
    j.rt.block_on(async {
        // The guest has no network: an agent whose mail server is well, or it would be stopped instead.
        let agent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let well = serde_json::json!({"servers": [
            {"name": crate::mail_vm::HEALTH_NAME, "running": true, "healthy": true},
        ]});
        let app = axum::Router::new().fallback(move || {
            let well = well.clone();
            async move { axum::Json(well) }
        });
        tokio::spawn(async move { axum::serve(agent, app).await });
        let alloc = VmAllocation {
            project_id: j.id.clone(),
            ip,
            tap_device: "none".into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: "test-host".into(),
            placement_epoch: 0,
            held_since: None,
        };
        let plat = platform.lock().await;
        let (store, locks) = (plat.store.clone(), plat.vm_locks.clone());
        drop(plat);
        store.save_vm_allocation(&alloc).unwrap();
        let logs = j.dir.join("logs");
        let shipper = LogShipper::new(LogStore::new(logs.clone()), logs.join("cursors"));
        let lock = locks.try_lock(&j.id).unwrap();
        hibernate_project(
            &lock,
            &platform,
            &Default::default(),
            &shipper,
            Why::MustStop,
        )
        .await;
    });
    assert!(!Path::new(&format!("/proc/{}/fd/0", j.pid)).exists());
    assert!(read(&view, LEN) == copy, "it moved");
    trip.devices().still_exact().unwrap();
    drop(view);
    trip.sweep_clear();
    drop(trip);
    let file = j.dir.join("copy.img");
    std::fs::write(&file, copy).unwrap();
    check(&file, heard);
    j.rt.block_on(lease_is_free(&platform, &j.id));
    let slept = confirmed(&j.log);
    let snapshots = vm_paths::snapshots(&j.dir, &j.id);
    let made = std::fs::read_dir(&snapshots).unwrap();
    let made: Vec<_> = made.map(|e| e.unwrap().path()).collect();
    let [snapshot] = &made[..] else {
        panic!("not one snapshot: {made:?}");
    };
    j.start(Some(snapshot));
    // It goes on counting where it was.
    wait_for(&j.log, slept + 3);
    j.assert_right("awake");
    j.reopen_in_the_jail();
    j.end_and_check();
}

/// Decides whether a sleep during a copy may be called off, and whether a new Firecracker may be taken: the
/// loop it left the live device for was held before the node named it. Writes that wait in the guest's queue
/// are done neither in the pause, though nothing but the pause keeps them, nor past the view, and then on that
/// loop, where the VM runs on. A rate limiter of the test's own has them wait.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vms_sleep_is_called_off_during_its_copy() {
    // Ten times what the limiter's timer takes to have the queue done once it is gone.
    const LONG: Duration = Duration::from_secs(1);
    let Some(j) = Jailed::boot_hard("c") else {
        return;
    };
    let (trip, d, _) = j.copied();
    let view = d.open_frozen().unwrap();
    let copy = read(&view, LEN);
    // Through the page cache that Firecracker writes into.
    let on = |dev: &Path| read(&File::open(dev).unwrap(), LEN);
    let (live, b) = (d.node().to_path_buf(), d.loop_dev().to_path_buf());
    let api = trip.running().api;
    j.hold_writes(&api);
    let platform = j.platform().clone();
    let (vm, sleeper, calls) = j.rt.block_on(async {
        let mut plat = platform.lock().await;
        let vm = plat.vms.remove(&j.id).unwrap();
        let sleeper = Sleeper::of(&plat, &j.id, Some(&vm)).unwrap();
        (vm, sleeper, plat.sleeps.begin(&j.id).unwrap())
    });
    j.rt.block_on(vm.pause()).unwrap();
    let still = on(&live);
    Jailed::hold_no_more(&api);
    std::thread::sleep(LONG);
    assert!(on(&live) == still, "written in the pause");
    // Most is written ahead of a real sleep's pause: the switch gets a second here.
    File::open(&live).unwrap().sync_all().unwrap();
    j.rt.block_on(sleeper.switch(&vm, &calls)).unwrap();
    j.assert_named(&b, "gone to sleep");
    std::thread::sleep(LONG);
    assert!(on(&b) == still, "written after the switch");
    assert!(read(&view, LEN) == copy, "the view moved");
    d.still_exact().unwrap();
    drop((view, d));
    let heard = confirmed(&j.log);
    j.rt.block_on(async {
        sleeper.before_it_runs().await.unwrap();
        vm.resume().await.unwrap();
        let mut plat = platform.lock().await;
        plat.sleeps.end(&j.id);
        plat.vms.insert(j.id.clone(), vm);
    });
    assert_eq!(j.on_loop(), Some(b.clone()));
    // First of all the sync that waited: its writes are done now, on the new device.
    wait_for(&j.log, heard + 3);
    assert!(on(&b) != still, "nothing is written on the new device");
    trip.sweep_clear();
    j.assert_right("called off");
    j.reopen_in_the_jail();
    j.end_and_check();
}

/// Firecracker's socket behind one that loses the answer to the drive's move, and every one after it.
fn losing_answers(j: &Jailed) -> pause::Api {
    let real = j.platform().blocking_lock().vms[&j.id]
        .socket_path()
        .to_path_buf();
    let socket = j.dir.join("lossy");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let lost = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(client), Ok(vmm)) = (client, UnixStream::connect(&real)) else {
                return;
            };
            let lost = lost.clone();
            std::thread::spawn(move || relay(client, vmm, &lost));
        }
    });
    pause::Api { socket, pid: None }
}

/// Each request is one write, and each answer is short.
fn relay(mut client: UnixStream, mut vmm: UnixStream, lost: &AtomicBool) {
    let mut buf = [0; 64 << 10];
    while !lost.load(Ordering::SeqCst) {
        let Ok(n @ 1..) = client.read(&mut buf) else {
            return;
        };
        if lost.load(Ordering::SeqCst) {
            return;
        }
        let moves = buf[..n].starts_with(b"PATCH /drives");
        vmm.write_all(&buf[..n]).unwrap();
        let Ok(n @ 1..) = vmm.read(&mut buf) else {
            return;
        };
        if moves {
            assert!(buf.starts_with(b"HTTP/1.1 204"), "the drive didn't move");
            lost.store(true, Ordering::SeqCst);
        } else if client.write_all(&buf[..n]).is_err() {
            return;
        }
    }
}

/// Decides whether an unclear answer costs a mail VM more than its copy: it is on the device it was told
/// of, and the sweeper alone brings it from there to a loop, whichever way it was on.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_whose_move_had_no_answer_is_swept_right() {
    let Some(j) = Jailed::boot("u") else { return };
    // There.
    let old = j.on_loop().unwrap();
    let trip = Trip::prepare(&j.rt, j.platform(), &j.id);
    let d = trip.build();
    let m = trip.go(&d, Some(&losing_answers(&j)), &|_| {}, false);
    assert_eq!(m.on, On::Lost, "{m:?}");
    crate::disk_sweep::not_left_paused(&j.id, &trip.running());
    assert!(has_open(j.pid, d.node()).unwrap() && j.on_loop().is_none());
    assert!(has_open(std::process::id(), &old).unwrap(), "held, or not");
    drop(d);
    wait_for(&j.log, confirmed(&j.log) + 3);
    trip.sweep_clear();
    j.assert_right("lost there");
    j.reopen_in_the_jail();
    drop(trip);
    // And back.
    let (trip, d, _) = j.copied();
    d.drop_frozen().unwrap();
    let m = trip.go(&d, Some(&losing_answers(&j)), &|_| {}, true);
    assert_eq!(m.on, On::Lost, "{m:?}");
    crate::disk_sweep::not_left_paused(&j.id, &trip.running());
    assert_eq!(j.on_loop().as_deref(), Some(d.loop_dev()));
    drop(d);
    wait_for(&j.log, confirmed(&j.log) + 3);
    trip.sweep_clear();
    j.assert_right("lost on the way back");
    j.reopen_in_the_jail();
    j.end_and_check();
}

/// Decides whether a mail VM can be deleted while it is copied: nothing this server holds for its jail
/// keeps a loop, a device or the lease.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_is_deleted_during_its_copy() {
    let Some(j) = Jailed::boot("d") else { return };
    let (trip, d, _) = j.copied();
    drop(d);
    let lock = trip.lock();
    let platform = j.platform().clone();
    j.rt.block_on(async {
        j.launcher.reap(&j.id).await.unwrap();
        platform.lock().await.vms.remove(&j.id);
        let errors = free_vm(&lock, &platform, vec![]).await;
        assert_eq!(errors, Vec::<String>::new());
    });
    drop(lock);
    assert!(!j.img.exists());
    trip.sweep_clear();
    let until = Instant::now() + SOON;
    // The image is unlinked, so its loops are found by the name it had.
    let left = || sh(&format!("losetup -n -O BACK-FILE | grep {}", j.id));
    while !left().trim().is_empty() {
        assert!(Instant::now() < until, "a loop is left: {}", left());
        std::thread::sleep(Duration::from_millis(5));
    }
    j.rt.block_on(lease_is_free(&platform, &j.id));
}

/// Decides whether the refusal to copy a mail disk may go: the copier itself, as the job uses it, on one
/// whose VM runs, ended and dropped, and on the same disk asleep.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn the_copier_copies_a_mail_disk() {
    let Some(mut j) = Jailed::boot("w") else {
        return;
    };
    let (platform, id) = (j.platform().clone(), j.id.clone());
    let file = j.dir.join("copy.img");
    let c = j.rt.block_on(DiskCopier::of(&platform)).unwrap();
    for way in ["ended", "dropped"] {
        let heard = confirmed(&j.log);
        let f = j.rt.block_on(frozen(&c, &id));
        assert!(f.asleep.is_none() && j.on_loop().is_none());
        let copy = read(&f.view, LEN);
        wait_for(&j.log, confirmed(&j.log) + 5);
        assert!(read(&f.view, LEN) == copy, "{way}: it moved");
        j.rt.block_on(async {
            let Frozen {
                image, view, hold, ..
            } = f;
            drop((image, view));
            hold.still_exact().await.unwrap();
            match way {
                "ended" => hold.end().await.unwrap(),
                _ => drop(hold),
            }
            cleared(&c, &id).await;
        });
        std::fs::write(&file, copy).unwrap();
        check(&file, heard);
        j.assert_right(way);
        wait_for(&j.log, confirmed(&j.log) + 3);
    }
    j.reopen_in_the_jail();
    // Its VM ends as in a crash, and lets its disk go.
    j.rt.block_on(async {
        j.launcher.reap(&id).await.unwrap();
        let mut plat = platform.lock().await;
        plat.vms.remove(&id);
        let token = plat.disk_tokens.remove(&id).unwrap();
        let (disks, lease) = (plat.data_disk.clone(), plat.lease.clone());
        drop(plat);
        crate::data_disk::release_data_disk(&disks, &lease, &id, token).await;
    });
    let heard = confirmed(&j.log);
    j.rt.block_on(async {
        let f = c.freeze(&id).await.unwrap();
        let stamp = f.asleep.unwrap();
        std::fs::write(&file, read(&f.view, LEN)).unwrap();
        drop((f.image, f.view));
        f.hold.still_exact().await.unwrap();
        f.hold.end().await.unwrap();
        cleared(&c, &id).await;
        assert!(c.unchanged(&id, stamp).await.unwrap());
        lease_is_free(&platform, &id).await;
    });
    check(&file, heard);
    j.start(None);
    wait_for(&j.log, 45);
    j.assert_right("booted again");
    j.end_and_check();
}
