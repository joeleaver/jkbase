use super::*;
use jkbase_control::store::{PlacedBackup, Project, ProjectState, RestoreStart, RestoreStatus};

fn begin(store: &Store) -> DbRestore {
    match store.begin_db_restore("p", "t", "b").unwrap() {
        RestoreStart::Started(row) => row,
        other => panic!("{other:?}"),
    }
}

fn project(store: &Store) {
    let project = Project {
        id: "p".into(),
        name: "p".into(),
        tenant_id: Some("t".into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    };
    store.create_project(&project).unwrap();
}

fn ctx(dir: &std::path::Path, store: &Store) -> DbBackupCtx {
    let logs = jkbase_control::logstore::LogStore::new(dir.join("logs"));
    let platform = crate::platform::PlatformState::for_test(dir, store.clone());
    DbBackupCtx {
        platform: std::sync::Arc::new(tokio::sync::Mutex::new(platform)),
        routing: Default::default(),
        domains: Default::default(),
        shipper: crate::log_shipper::LogShipper::new(logs, dir.join("cursors")),
        store: store.clone(),
        backups: std::sync::Arc::new(crate::db_backup_store::BackupStore::new(dir)),
        backup_sem: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        offsite: None,
        relays: jkbase_proxy::db_relay::DbRelayRegistry::new(),
    }
}

fn sha256(of: &[u8]) -> String {
    format!("{:x}", Sha256::digest(of))
}

/// Else it would be kept for ever, and the owner told nothing.
#[test]
fn the_end_is_on_record_and_a_placed_backup_restored_waits_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&store);
    let generation = store.project_generation("p").unwrap().unwrap();
    store
        .place_db_backup(PlacedBackup {
            project_id: "p",
            generation: &generation,
            backup_id: "b",
            record: "r",
            taken_unix: 1,
            size_bytes: 1,
            summary: "",
        })
        .unwrap();
    let waits = || store.get_db_backup("p", "b").unwrap().unwrap().is_waiting();
    let last = || store.last_db_restore("p").unwrap().unwrap();

    let cause = Error::msg("open /var/secret/path: 10.0.0.7");
    end(&store, "p", &begin(&store), Err(failed("told", cause)));
    assert!(waits());
    assert_eq!(last().status, RestoreStatus::Failed);
    assert_eq!(last().reason.as_deref(), Some("told"), "never the cause");

    end(&store, "p", &begin(&store), Ok(Restored::MaybeSkipped));
    assert!(waits(), "to be restored again");
    assert!(last().maybe_skipped);

    end(&store, "p", &begin(&store), Ok(Restored::Yes));
    assert!(!waits());
    assert!(!last().maybe_skipped);
    assert_eq!(last().status, RestoreStatus::Done);
}

/// Asleep, the VM would drop the restore midway and finish it at the next wake.
#[tokio::test]
async fn the_vm_is_held_awake_for_the_whole_restore_and_no_longer() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&store);
    store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
    store
        .set_db_backup_status("p", "b", BackupStatus::Complete, 1, "")
        .unwrap();
    std::fs::create_dir_all(dir.path().join("db-backups/p")).unwrap();
    std::fs::write(dir.path().join("db-backups/p/b.tar"), b"x").unwrap();
    store.set_db_splice_secret("p", "s").unwrap();
    let ctx = ctx(dir.path(), &store);
    let relays = ctx.relays.clone();
    let soon = Duration::from_secs(10);
    let ended = async || {
        let last = store.last_db_restore("p").unwrap().unwrap();
        assert_eq!(last.status, RestoreStatus::Failed);
        assert_eq!(relays.conn_count("p"), 0, "released");
        last.reason.unwrap()
    };
    let start = || tokio::spawn(run_db_restore(ctx.clone(), "p".into(), begin(&store)));
    let held = async || {
        let held = async {
            while relays.conn_count("p") == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(soon, held).await.expect("not held");
    };

    // It gets no further than waking the VM while the platform is locked.
    let locked = ctx.platform.clone().lock_owned().await;
    let run = start();
    held().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(relays.conn_count("p"), 1);
    drop(locked);
    tokio::time::timeout(soon, run).await.unwrap().unwrap();
    let reason = ended().await;
    assert!(
        reason.contains("machine did not start") || reason.contains("nothing deployed"),
        "{reason}"
    );

    // The project deleted, or the server draining.
    let locked = ctx.platform.clone().lock_owned().await;
    let run = start();
    held().await;
    assert_eq!(relays.cancel_project("p"), 1);
    tokio::time::timeout(soon, run).await.unwrap().unwrap();
    let reason = ended().await;
    assert!(reason.starts_with("it was stopped"), "{reason}");
    assert!(reason.contains("finishes restoring"), "it may: {reason}");
    drop(locked);

    // It is on the owner's quota.
    let quota = store.get_tenant_quota("t").unwrap().warm_vm_max;
    let _others: Vec<_> = (0..quota)
        .map(|n| {
            hold_db_vm_warm(
                &relays,
                &format!("p{n}"),
                owner_charge(&store, "p").unwrap().as_ref(),
            )
        })
        .collect();
    run_db_restore(ctx.clone(), "p".into(), begin(&store)).await;
    let reason = ended().await;
    assert!(
        reason.contains("warm database VM quota is in use"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_hold_ends_with_a_restore_that_panics_or_hangs() {
    let relays = jkbase_proxy::db_relay::DbRelayRegistry::new();
    for panics in [true, false] {
        let (hold, _) = hold_db_vm_warm(&relays, "p", None).unwrap();
        let restore = async move {
            let _hold = hold;
            assert!(!panics);
            std::future::pending().await
        };
        to_an_end(Duration::from_millis(20), restore)
            .await
            .unwrap_err();
        assert_eq!(relays.conn_count("p"), 0);
    }
}

#[tokio::test]
async fn a_restore_that_hangs_or_panics_ends() {
    let soon = Duration::from_millis(20);
    let hung = to_an_end(soon, std::future::pending()).await.unwrap_err();
    assert!(hung.told.starts_with("it took too long, and was given up"));
    assert!(hung.told.contains("finishes restoring"), "it may");
    let panics = async { panic!("at the server's internals") };
    let told = to_an_end(Duration::from_secs(60), panics)
        .await
        .unwrap_err()
        .told;
    assert_eq!(told, "the server failed while restoring");
    assert!(
        to_an_end(Duration::from_secs(60), async { Ok(Restored::Yes) })
            .await
            .is_ok()
    );
}

#[test]
fn a_wake_that_fails_tells_nothing_of_this_machine() {
    let internal = || "10.0.0.7 /var/jkbase".to_string();
    for e in [
        WakeError::OverQuota(internal()),
        WakeError::Gone(internal()),
        WakeError::RateLimited(internal()),
        WakeError::Unavailable(internal()),
    ] {
        let f = not_awake(e);
        assert!(!f.told.contains("10.0.0.7") && !f.told.contains("/var"));
        assert!(format!("{:#}", f.cause).contains("10.0.0.7"));
    }
}

/// What `push` tells of a guest that reads all of `tar`, then answers `answer`.
async fn answered(answer: &[u8]) -> Result<(), String> {
    let (ours, mut guest) = tokio::io::duplex(64);
    let answer = answer.to_vec();
    let agent = tokio::spawn(async move {
        let mut got = Vec::new();
        guest.read_to_end(&mut got).await.unwrap();
        // The bound may hang up on it.
        let _ = guest.write_all(&answer).await;
        got
    });
    let tar = vec![7u8; 1000];
    let done = push(&tar[..], 1000, None, ours).await;
    let done = done.map_err(|f| f.told);
    assert_eq!(agent.await.unwrap(), tar);
    done
}

#[tokio::test]
async fn the_guests_answer_is_bounded_and_safe_to_print() {
    assert_eq!(answered(b"ok\n").await, Ok(()));
    let told = |s: &str| Err(format!("the database's machine said: {s}"));
    assert_eq!(answered(b"err: disk full\n").await, told("disk full"));
    assert_eq!(
        answered(b"err: \x1b[2J\x07a\r\nb\xff\xe2\x80\xae\n").await,
        told("?[2J?a  b??")
    );
    assert_eq!(answered(b"okay").await, told("okay"));
    let endless = answered(&vec![b'x'; 1 << 20]).await.unwrap_err();
    assert!(endless.len() < ANSWER_SHOWN + 50 && endless.ends_with("x..."));
    let silent = "the database's machine did not say how it ended";
    for nothing in [&b""[..], b" \n"] {
        assert_eq!(answered(nothing).await, Err(silent.to_string()));
    }
}

/// The guest waits for the rest, as the real one does: heard out, both would wait.
#[tokio::test]
async fn a_backup_file_that_cannot_be_read_ends_it_at_once() {
    struct BadDisk;
    impl AsyncRead for BadDisk {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("bad sector")))
        }
    }
    let (ours, mut guest) = tokio::io::duplex(1 << 20);
    let tar = tokio::io::repeat(7).take(100_000).chain(BadDisk);
    let pushed = tokio::time::timeout(Duration::from_secs(10), push(tar, 200_000, None, ours));
    let f = pushed.await.expect("it hangs").unwrap_err();
    assert_eq!(f.told, UNREADABLE);
    assert!(format!("{:#}", f.cause).contains("bad sector"));
    let mut got = Vec::new();
    guest.read_to_end(&mut got).await.unwrap();
    assert!(got.len() <= 100_000, "and the guest is hung up on");
}

#[tokio::test]
async fn an_older_agents_ok_is_not_taken_for_a_restore() {
    let repeats = format!("{}: 1\r\n", jkbase_common::DB_RESTORE_REPEATS_HEADER);
    for (header, done) in [
        (repeats.as_str(), Restored::Yes),
        ("", Restored::MaybeSkipped),
    ] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (mut guest, _) = l.accept().await.unwrap();
        let answer = format!(
            "HTTP/1.1 101 X\r\nconnection: upgrade\r\nupgrade: jkbase-db-restore\r\n{header}\r\n"
        );
        guest.write_all(answer.as_bytes()).await.unwrap();
        let db = DbReach {
            vm_ip: "x".into(),
            splice_secret: "secret".into(),
        };
        let (_, said) = ask(socket, &db, 17).await.unwrap();
        assert_eq!(said, done);
        // And it was told how much comes.
        let mut asked = [0; 64];
        let n = guest.read(&mut asked).await.unwrap();
        assert!(asked[..n].starts_with(b"GET /_jkbase/db/restore?bytes=17 HTTP/1.1"));
    }
}

/// Over a real socket, where hanging up on unread data resets the connection.
#[tokio::test]
async fn a_guest_that_stops_midway_is_still_heard() {
    for (answer, told) in [
        (
            &b"err: no space left\n"[..],
            "the database's machine said: no space left",
        ),
        (
            b"",
            "the connection to the database's machine broke while the backup was being sent",
        ),
        // Not all of it arrived, whatever the guest says.
        (
            b"ok\n",
            "the connection to the database's machine broke while the backup was being sent",
        ),
    ] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let guest = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            s.read_exact(&mut [0u8; 1000]).await.unwrap();
            s.write_all(answer).await.unwrap();
        });
        let ours = tokio::net::TcpStream::connect(addr).await.unwrap();
        let tar = tokio::io::repeat(7).take(64 << 20);
        let f = push(tar, 64 << 20, None, ours).await.unwrap_err();
        assert_eq!(f.told, told);
        guest.await.unwrap();
    }
}

/// Known before the VM is woken: that would wait here, as the platform is locked.
#[tokio::test]
async fn a_damaged_file_is_found_before_anything_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&store);
    store.set_db_splice_secret("p", "s").unwrap();
    store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
    let ctx = ctx(dir.path(), &store);
    let file = ctx.backups.committed_path("p", "b").unwrap();
    let folder = file.parent().unwrap();
    std::fs::create_dir_all(folder).unwrap();
    // Another backup's: else a missing file would be a missing folder.
    let other = folder.join("other.tar");
    std::fs::write(&other, b"x").unwrap();
    let _locked = ctx.platform.clone().lock_owned().await;
    let run = async || {
        let run = run_db_restore(ctx.clone(), "p".into(), begin(&store));
        let ended = tokio::time::timeout(Duration::from_millis(500), run).await;
        let row = store.get_db_backup("p", "b").unwrap().unwrap();
        let last = store.last_db_restore("p").unwrap().unwrap();
        if ended.is_err() {
            // It went on to the wake.
            store
                .end_db_restore("p", &last.restore_id, Err("test"))
                .unwrap();
            return (None, row.is_damaged());
        }
        assert_eq!(last.status, RestoreStatus::Failed);
        (last.reason, row.is_damaged())
    };
    let stored = |sha: bool| {
        store.delete_db_backup("p", "b").unwrap();
        store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
        if sha {
            let sha = sha256(b"good");
            store.complete_db_backup("p", "b", 4, &sha, "").unwrap();
        } else {
            store
                .set_db_backup_status("p", "b", BackupStatus::Complete, 4, "")
                .unwrap();
        }
    };
    for (bytes, with_sha, without) in [
        (Some(&b"good"[..]), false, false),
        (Some(b"goof"), true, false),
        (Some(b"goo"), true, true),
        (Some(b"good."), true, true),
        (Some(b""), true, true),
        (None, true, true),
    ] {
        match bytes {
            Some(b) => std::fs::write(&file, b).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }
        for (sha, damaged) in [(true, with_sha), (false, without)] {
            stored(sha);
            let (told, marked) = run().await;
            assert_eq!(marked, damaged, "{bytes:?} {sha}");
            assert_eq!(told.is_some(), damaged, "{bytes:?} {sha}: {told:?}");
            if let Some(told) = told {
                assert!(told.contains("is damaged"), "{told}");
                assert!(told.contains("changed nothing"), "{told}");
                assert!(!told.contains(&*dir.path().to_string_lossy()));
            }
        }
    }

    // With all others gone too, the disk may just not be mounted.
    stored(true);
    std::fs::remove_file(&other).unwrap();
    assert_eq!(run().await, (Some(UNREADABLE.to_string()), false));

    // One that can't be read is not known to be damaged.
    std::fs::create_dir(&file).unwrap();
    let length = file.metadata().unwrap().len();
    let sha = sha256(b"good");
    store
        .complete_db_backup("p", "b", length, &sha, "")
        .unwrap();
    assert_eq!(run().await, (Some(UNREADABLE.to_string()), false));
}

/// Over a real socket, to an agent that wasn't told, or doesn't look, how much comes: what it got
/// must not end as a whole backup does.
#[tokio::test]
async fn a_file_that_changes_as_it_is_sent_does_not_arrive() {
    const CHUNK: usize = 64 * 1024;
    let good: Vec<u8> = (0..3 * CHUNK + 5).map(|i| i as u8).collect();
    let mut bad = good.clone();
    bad[CHUNK] ^= 1;
    let sha = sha256(&good);
    let bytes = good.len() as u64;
    for (tar, sha, whole) in [
        (&good[..], Some(&sha), true),
        (&good, None, true),
        (&bad, Some(&sha), false),
        (&good[..3 * CHUNK], None, false),
        (&[], None, false),
    ] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ours = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        cut_when_dropped(&ours).unwrap();
        let (mut guest, _) = l.accept().await.unwrap();
        let guest = tokio::spawn(async move {
            let mut got = Vec::new();
            let read = guest.read_to_end(&mut got).await;
            let _ = guest.write_all(b"ok\n").await;
            (read.is_ok(), got.len())
        });
        let sent = push(tar, bytes, sha.map(String::as_str), ours).await;
        let (ended, got) = guest.await.unwrap();
        assert_eq!(ended, whole);
        if whole {
            sent.unwrap();
            assert_eq!(got, good.len());
        } else {
            assert!(sent.unwrap_err().cause.is::<Altered>());
            assert!(got < tar.len().max(1), "its end was sent");
        }
    }
}

/// Without a connection to reset, which would hide from the guest what had been sent.
#[tokio::test]
async fn the_end_of_an_altered_file_is_never_sent() {
    const CHUNK: usize = 64 * 1024;
    let good = vec![7u8; 2 * CHUNK + 5];
    for at in [0, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        let (ours, mut guest) = tokio::io::duplex(1 << 20);
        let sent = push(&bad[..], bad.len() as u64, Some(&sha256(&good)), ours).await;
        assert!(sent.unwrap_err().cause.is::<Altered>());
        let mut got = Vec::new();
        guest.read_to_end(&mut got).await.unwrap();
        assert!(got.len() < bad.len(), "its end was sent");
        assert!(bad.starts_with(&got));
    }
}

/// Its own checks take none of the guest's two hours, at 4 MiB/s.
#[test]
fn a_larger_backup_is_given_the_time_to_check_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&store);
    store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
    let minutes = || limit(&store, "p", "b").as_secs() / 60;
    assert_eq!(minutes(), 120);
    let largest = crate::db_ops::MAX_DB_BACKUP_BYTES;
    store
        .complete_db_backup("p", "b", largest, "aa", "")
        .unwrap();
    // Four reads of 68 minutes.
    assert_eq!(minutes(), 120 + 273);
}
