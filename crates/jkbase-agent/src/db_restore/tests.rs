use super::*;

/// Skips the snapshot its marker names, as rhypedb's `restore.rs` does; its data is `wal.log`.
struct Fake {
    snapshot: PathBuf,
    data: PathBuf,
    /// It starts, but doesn't look at the snapshot.
    blind: bool,
    /// How long it was last given.
    within: std::sync::Mutex<Duration>,
}

impl Engine for Fake {
    async fn restart_on_snapshot(&self, within: Duration) -> Result<()> {
        *self.within.lock().unwrap() = within;
        let id = std::fs::read(self.snapshot.join("MANIFEST.json"))?;
        let marker = self.data.join(TAKEN);
        if !self.blind && std::fs::read(&marker).ok().as_ref() != Some(&id) {
            std::fs::copy(self.snapshot.join("wal.log"), self.data.join("wal.log"))?;
            std::fs::write(marker, id)?;
        }
        Ok(())
    }

    async fn forget_snapshot(&self) {
        std::fs::remove_dir_all(&self.snapshot).unwrap();
    }
}

fn restore(dir: &Path) -> Restore<Fake> {
    let (staging, data) = (dir.join("restore"), dir.join("data"));
    std::fs::create_dir_all(&data).unwrap();
    let engine = Fake {
        snapshot: staging.join("snapshot"),
        data: data.clone(),
        blind: false,
        within: Default::default(),
    };
    Restore {
        staging,
        data,
        silence: SILENCE,
        bytes: None,
        sync: Arc::new(|_| Ok(())),
        engine,
    }
}

/// A backup whose data is `name`.
fn backup(name: &str) -> Vec<u8> {
    let mut ar = tar::Builder::new(Vec::new());
    let manifest = format!(r#"{{"created_at_ms":"{name}","ssts":[]}}"#);
    for (file, body) in [
        ("MANIFEST.json", manifest.as_str()),
        ("sst/1.sst", name),
        ("wal.log", name),
        ("schema.rhype", ""),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o600);
        h.set_cksum();
        ar.append_data(&mut h, file, body.as_bytes()).unwrap();
    }
    ar.into_inner().unwrap()
}

/// What `r` answers a host that sends `tar`.
async fn push(r: &Restore<impl Engine>, running: &Mutex<()>, tar: &[u8]) -> String {
    let (mut host, mut guest) = tokio::io::duplex(1 << 20);
    let host = async {
        host.write_all(tar).await.unwrap();
        host.shutdown().await.unwrap();
        let mut answer = String::new();
        host.read_to_string(&mut answer).await.unwrap();
        answer
    };
    let ((), answer) = tokio::join!(r.serve(running, &mut guest), host);
    answer
}

#[tokio::test]
async fn the_backup_restored_last_is_restored_again() {
    let dir = tempfile::tempdir().unwrap();
    let r = restore(dir.path());
    let one = Mutex::new(());
    let wal = r.data.join("wal.log");
    for name in ["a", "a", "b", "a", "a"] {
        std::fs::write(&wal, "bad writes").unwrap();
        assert_eq!(push(&r, &one, &backup(name)).await, "ok\n");
        assert_eq!(std::fs::read_to_string(&wal).unwrap(), name);
        assert!(!r.staging.join("snapshot").exists());
    }
    // A respawn after that keeps what is written since: the marker is back.
    assert!(r.data.join(TAKEN).exists());
}

#[tokio::test]
async fn an_engine_that_did_not_take_it_is_no_ok() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = restore(dir.path());
    std::fs::write(r.data.join(TAKEN), "an older one").unwrap();
    r.engine.blind = true;
    assert_eq!(
        push(&r, &Mutex::new(()), &backup("a")).await,
        "err: the database started without taking the backup\n"
    );
    assert!(
        !r.staging.join("snapshot").exists(),
        "nor is it taken later"
    );
}

/// Else the next respawn would restore over live data, long after the owner was told it failed.
#[tokio::test]
async fn a_marker_that_stays_means_nothing_is_staged() {
    let dir = tempfile::tempdir().unwrap();
    let r = restore(dir.path());
    std::fs::create_dir(r.data.join(TAKEN)).unwrap();
    let answer = push(&r, &Mutex::new(()), &backup("a")).await;
    assert_eq!(answer, "err: clear the mark of the last restore\n");
    assert!(!r.staging.join("snapshot").exists());
}

/// Cut off before it is whole: the engine's marker stays too.
#[tokio::test]
async fn a_backup_cut_off_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let r = restore(dir.path());
    std::fs::write(r.data.join(TAKEN), "last").unwrap();
    // After the manifest: its header and one block.
    let answer = push(&r, &Mutex::new(()), &backup("a")[..1024]).await;
    assert!(answer.contains("not a complete backup"), "{answer}");
    assert!(!r.staging.join("snapshot").exists());
    assert!(r.data.join(TAKEN).exists());
}

/// The trailer is the tar's last 1024 bytes: without it every file is there. A host that says no
/// length is an older one.
#[tokio::test]
async fn a_backup_without_its_last_bytes_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = restore(dir.path());
    let (one, tar) = (Mutex::new(()), backup("a"));
    r.bytes = Some(tar.len() as u64);
    for lost in [1, 512, 1024] {
        std::fs::write(r.data.join(TAKEN), "last").unwrap();
        let answer = push(&r, &one, &tar[..tar.len() - lost]).await;
        assert_eq!(answer, "err: the backup did not arrive whole\n");
        assert!(r.data.join(TAKEN).exists());
        assert!(!r.staging.join(".incoming.tar").exists());
    }
    assert_eq!(push(&r, &one, &tar).await, "ok\n");
    r.bytes = None;
    assert_eq!(push(&r, &one, &tar).await, "ok\n");
}

/// Taken for no length, one that can't be read would let a cut archive pass.
#[test]
fn a_length_that_cannot_be_read_is_refused() {
    let asked = |query: &str| {
        let uri = format!("/_jkbase/db/restore{query}").parse().unwrap();
        announced_bytes(&uri).ok()
    };
    assert_eq!(asked("?bytes=17"), Some(Some(17)));
    assert_eq!(asked("?x=1&bytes=0"), Some(Some(0)));
    assert_eq!(asked(""), Some(None));
    assert_eq!(asked("?x=1"), Some(None));
    let over = format!("?bytes={}0", u64::MAX);
    for bad in [
        "?bytes=",
        "?bytes=-1",
        "?bytes=1k",
        "?bytes=1&bytes=2",
        &over,
    ] {
        assert_eq!(asked(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn a_large_backup_gets_the_engine_more_time() {
    assert_eq!(engine_deadline(1 << 20), Duration::from_secs(300));
    assert_eq!(engine_deadline(16 << 30), Duration::from_secs(300 + 4096));
    let dir = tempfile::tempdir().unwrap();
    let r = restore(dir.path());
    let mut tar = backup("a");
    tar.resize(9 << 20, 0);
    assert_eq!(push(&r, &Mutex::new(()), &tar).await, "ok\n");
    assert_eq!(*r.engine.within.lock().unwrap(), Duration::from_secs(302));
}

/// All of the snapshot before the marker goes, that before the snapshot has its name, and the
/// name before the engine starts. A disk that fails at any of them leaves nothing staged.
#[tokio::test]
async fn a_snapshot_is_synced_before_anything_makes_way_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = restore(dir.path());
    let (one, marker) = (Mutex::new(()), r.data.join(TAKEN));
    let synced = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fails_at = Arc::new(std::sync::Mutex::new(usize::MAX));
    let (root, log, fails) = (dir.path().to_path_buf(), synced.clone(), fails_at.clone());
    r.sync = Arc::new(move |path| {
        let mut log = log.lock().unwrap();
        let marked = root.join("data").join(TAKEN).exists();
        let staged = root.join("restore/snapshot").exists();
        let path = path.strip_prefix(&root).unwrap().display().to_string();
        log.push((path, marked, staged));
        if log.len() > *fails.lock().unwrap() {
            return Err(ErrorKind::StorageFull.into());
        }
        Ok(())
    });
    std::fs::write(&marker, "last").unwrap();
    assert_eq!(push(&r, &one, &backup("a")).await, "ok\n");
    let mut log = std::mem::take(&mut *synced.lock().unwrap());
    let staged = log.pop().unwrap();
    assert_eq!(staged, ("restore".to_string(), false, true));
    let unmarked = log.pop().unwrap();
    assert_eq!(unmarked, ("data".to_string(), false, false));
    assert!(log.iter().all(|(_, marked, staged)| *marked && !staged));
    let mut paths: Vec<_> = log.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(paths.pop(), Some("restore/.incoming"));
    paths.sort();
    let files = [
        "MANIFEST.json",
        "schema.rhype",
        "sst",
        "sst/1.sst",
        "wal.log",
    ];
    assert_eq!(paths, files.map(|f| format!("restore/.incoming/{f}")));

    for at in 0..log.len() + 2 {
        synced.lock().unwrap().clear();
        *fails_at.lock().unwrap() = at;
        std::fs::write(&marker, "last").unwrap();
        assert_eq!(
            push(&r, &one, &backup("a")).await,
            "err: write the backup to the disk: the data disk is full\n"
        );
        assert_eq!(marker.exists(), at < log.len());
        assert!(!r.staging.join("snapshot").exists());
    }
}

/// The real sync, on a disk whose file is copied as the engine starts: what a VM killed then
/// leaves. As root: `sudo <test-bin> --ignored a_vm_killed`.
#[tokio::test]
#[ignore = "root: mounts loop devices"]
async fn a_vm_killed_as_the_engine_starts_has_the_whole_snapshot() {
    fn sh(cmd: &str, args: &[&Path]) {
        let mut words = cmd.split(' ');
        let mut cmd = std::process::Command::new(words.next().unwrap());
        assert!(cmd.args(words).args(args).status().unwrap().success());
    }
    struct Mounted(PathBuf);
    impl Mounted {
        fn new(disk: &Path, at: PathBuf) -> Self {
            std::fs::create_dir(&at).unwrap();
            sh("mount -o loop", &[disk, &at]);
            Self(at)
        }
    }
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = std::process::Command::new("umount").arg(&self.0).status();
        }
    }
    struct Killed(PathBuf, PathBuf);
    impl Engine for Killed {
        async fn restart_on_snapshot(&self, _: Duration) -> Result<()> {
            std::fs::copy(&self.0, &self.1)?;
            anyhow::bail!("killed")
        }
        async fn forget_snapshot(&self) {}
    }
    let dir = tempfile::tempdir().unwrap();
    let (disk, left) = (dir.path().join("disk"), dir.path().join("left"));
    let blank = std::fs::File::create(&disk).unwrap();
    blank.set_len(64 << 20).unwrap();
    sh("mkfs.ext4 -q -F", &[&disk]);
    let mounted = Mounted::new(&disk, dir.path().join("before"));
    let fake = restore(&mounted.0);
    let r = Restore {
        staging: fake.staging,
        data: fake.data,
        silence: SILENCE,
        bytes: None,
        sync: on_disk(),
        engine: Killed(disk.clone(), left.clone()),
    };
    let name = "a".repeat(100_000);
    assert_eq!(
        push(&r, &Mutex::new(()), &backup(&name)).await,
        "err: killed\n"
    );
    let after = Mounted::new(&left, dir.path().join("after"));
    let snapshot = after.0.join("restore/snapshot");
    assert!(snapshot_is_complete(&snapshot));
    for file in ["wal.log", "sst/1.sst"] {
        assert_eq!(std::fs::read_to_string(snapshot.join(file)).unwrap(), name);
    }
}

#[tokio::test]
async fn one_runs_at_a_time_and_a_silent_host_does_not_hold_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = restore(dir.path());
    r.silence = Duration::from_millis(200);
    let one = Mutex::new(());
    let (mut host, mut guest) = tokio::io::duplex(1024);
    let silent = async {
        r.serve(&one, &mut guest).await;
        let mut answer = String::new();
        host.read_to_string(&mut answer).await.unwrap();
        answer
    };
    let second = async {
        let half = r.staging.join(".incoming.tar");
        while !half.exists() {
            tokio::task::yield_now().await;
        }
        let answer = push(&r, &one, &backup("a")).await;
        assert!(half.exists(), "the first one's is left alone");
        answer
    };
    let (first, second) = tokio::join!(silent, second);
    assert!(second.starts_with("err: an earlier restore is still running"));
    assert_eq!(first, "err: the backup stopped arriving\n");
    assert_eq!(push(&r, &one, &backup("a")).await, "ok\n");
}

#[test]
fn a_full_disk_is_said_wherever_it_shows() {
    let io = |kind| std::io::Error::new(kind, "inner");
    let full = std::io::ErrorKind::StorageFull;
    let e = anyhow::Error::from(io(full)).context("write restore tar");
    assert_eq!(why_failed(&e), "write restore tar: the data disk is full");
    // Unpacking: the `tar` crate wraps what it met, and keeps its kind.
    struct Fails(std::io::ErrorKind);
    impl std::io::Read for Fails {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "inner"))
        }
    }
    let mut header = tar::Header::new_gnu();
    header.set_path("f").unwrap();
    header.set_size(1000);
    header.set_mode(0o600);
    header.set_cksum();
    let to = tempfile::tempdir().unwrap();
    let unpack = |kind| {
        let mut ar = tar::Archive::new(std::io::Read::chain(&header.as_bytes()[..], Fails(kind)));
        let e = ar.unpack(to.path()).unwrap_err();
        why_failed(&anyhow::Error::from(e).context("untar restore snapshot"))
    };
    assert_eq!(
        unpack(full),
        "untar restore snapshot: the data disk is full"
    );
    assert_eq!(
        unpack(std::io::ErrorKind::PermissionDenied),
        "untar restore snapshot"
    );
}

/// The engine was stopped as it copied: its marker and part of its data are gone. Until it has the
/// next backup a whole snapshot stays staged, at every step and whatever fails.
#[tokio::test]
async fn after_a_restore_that_failed_midway_a_whole_snapshot_is_always_staged() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = restore(dir.path());
    let (one, snapshot) = (Mutex::new(()), r.staging.join("snapshot"));
    let staged = |snapshot: &Path| {
        assert!(snapshot_is_complete(snapshot), "nothing whole is staged");
        std::fs::read_to_string(snapshot.join("wal.log")).unwrap()
    };
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fails_at = Arc::new(std::sync::Mutex::new(usize::MAX));
    let (log, fails, at) = (seen.clone(), fails_at.clone(), snapshot.clone());
    r.sync = Arc::new(move |_| {
        let mut log = log.lock().unwrap();
        log.push(staged(&at));
        if log.len() > *fails.lock().unwrap() {
            return Err(ErrorKind::StorageFull.into());
        }
        Ok(())
    });
    let halfway = || {
        let _ = std::fs::remove_dir_all(&snapshot);
        let mut tar = tar::Archive::new(std::io::Cursor::new(backup("old")));
        tar.unpack(&snapshot).unwrap();
        gone(std::fs::remove_file(r.data.join(TAKEN))).unwrap();
        std::fs::write(r.data.join("wal.log"), "part").unwrap();
        seen.lock().unwrap().clear();
    };
    halfway();
    assert_eq!(push(&r, &one, &backup("new")).await, "ok\n");
    let steps = std::mem::take(&mut *seen.lock().unwrap());
    let (last, before) = steps.split_last().unwrap();
    assert_eq!(last, "new");
    assert!(before.iter().all(|s| s == "old"));
    assert_eq!(
        std::fs::read_to_string(r.data.join("wal.log")).unwrap(),
        "new"
    );
    assert!(!r.staging.join(".incoming").exists(), "its room is needed");

    for at in 0..steps.len() {
        halfway();
        *fails_at.lock().unwrap() = at;
        let answer = push(&r, &one, &backup("new")).await;
        assert!(answer.contains("the data disk is full"), "{answer}");
        assert_eq!(staged(&snapshot), "old");
    }
}
