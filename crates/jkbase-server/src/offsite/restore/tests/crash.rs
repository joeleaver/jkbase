//! A crash after any step leaves the old store or the new one, whole, and a rerun finishes.

use super::*;
use Step::*;

const STEPS: [Step; 8] = [
    Fetched, Staged, Marked, Kept, MovedAside, Exchanged, Counted, Settled,
];

/// Past the exchange: the live store is the restored one.
fn swapped(at: Step) -> bool {
    matches!(at, Exchanged | Counted | Settled | Unmarked)
}

/// A project with a copy to go back to and writes since: the copy's contents, then the live ones.
async fn written_to() -> (Down, BackupCopy, Contents, Contents) {
    let mut u = up().await;
    u.put_sent(&["a", "b", "c"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    u.put_sent(&["d"]).await;
    let old = contents(&u.root()).await;
    (u.stop(), copy, want, old)
}

#[tokio::test]
async fn a_rerun_finishes_a_restore_cut_off_after_any_step() {
    for at in STEPS {
        let (d, copy, want, old) = written_to().await;
        crash(&d, &copy, at).await;
        let live = if swapped(at) { &want } else { &old };
        assert_eq!(&contents(&d.live()).await, live, "{at:?}");
        let marked = !matches!(at, Fetched | Staged);
        assert_eq!(d.marker().exists(), marked, "{at:?}");
        let replaced = match d.run(&d.host(), request(&copy)).await.unwrap() {
            Outcome::Finished { replaced } if swapped(at) => replaced,
            Outcome::Restored(r) if !swapped(at) => r.replaced,
            o => panic!("{at:?}: {o:?}"),
        };
        assert_eq!(contents(&d.live()).await, want, "{at:?}");
        assert_eq!(contents(&replaced.unwrap()).await, old, "{at:?}");
        assert!(!d.marker().exists());
        // One replaced store, however often it ran.
        let kept = std::fs::read_dir(d.data.join("objectstore-restore/replaced"));
        assert_eq!(kept.unwrap().count(), 1, "{at:?}");
        d.assert_named_total().await;
    }
}

#[tokio::test]
async fn a_rerun_restores_a_lost_store_after_any_step() {
    for at in STEPS {
        let (d, copy, want, _) = written_to().await;
        std::fs::remove_dir_all(d.live()).unwrap();
        crash(&d, &copy, at).await;
        assert_eq!(d.live().exists(), swapped(at));
        d.run(&d.host(), request(&copy)).await.unwrap();
        assert_eq!(contents(&d.live()).await, want, "{at:?}");
        assert!(!d.marker().exists());
    }
}

/// The marker's removal is the end: running it again after that is a new restore, and what the
/// first one put in place is kept like any other store.
#[tokio::test]
async fn a_crash_past_the_marker_has_finished() {
    let (d, copy, want, old) = written_to().await;
    crash(&d, &copy, Unmarked).await;
    assert!(!d.marker().exists());
    assert_eq!(contents(&d.live()).await, want);
    d.assert_named_total().await;
    let r = d.restored(&d.host(), &copy).await;
    assert_eq!(contents(&d.live()).await, want);
    let again = r.replaced.unwrap();
    assert_eq!(contents(&again).await, want);
    let kept = std::fs::read_dir(again.parent().unwrap()).unwrap();
    let mut first = kept.map(|e| e.unwrap().path()).filter(|p| *p != again);
    assert_eq!(contents(&first.next().unwrap()).await, old);
}

/// Someone started the server after a crash past the exchange: what it took in stays.
#[tokio::test]
async fn a_rerun_never_replaces_a_store_already_restored() {
    let (d, copy, _, _) = written_to().await;
    crash(&d, &copy, Exchanged).await;
    let s = ObjectStore::open(d.live()).unwrap();
    s.put_object("bkt", "since", &b"x"[..], "text/plain", None)
        .await
        .unwrap();
    drop(s);
    let o = d.run(&d.host(), request(&copy)).await.unwrap();
    assert!(matches!(o, Outcome::Finished { .. }), "{o:?}");
    assert_eq!(
        keys(&contents(&d.live()).await),
        ["bkt/a", "bkt/b", "bkt/c", "bkt/since"]
    );
}

/// The marker is up, durable, for as long as the live root may be either one.
#[tokio::test]
async fn the_marker_is_up_before_anything_live_moves() {
    let (d, copy, _, old) = written_to().await;
    // Nothing can be made in the object-store directory: the marker can't go up.
    std::fs::create_dir(d.marker().with_extension("tmp")).unwrap();
    d.run(&d.host(), request(&copy)).await.unwrap_err();
    assert_eq!(contents(&d.live()).await, old);
}

#[tokio::test]
async fn another_restores_marker_refuses_this_one() {
    let mut u = up().await;
    u.put_sent(&["a"]).await;
    let one = u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["b"]).await;
    let two = u.copy(CopySchedule::Nightly).await;
    let d = u.stop();
    crash(&d, &one, Marked).await;
    let e = d.run(&d.host(), request(&two)).await.unwrap_err();
    assert!(e.to_string().contains(&one.record.name), "{e:#}");
    // The slow tier's own restore, or a person, put this one there.
    std::fs::write(d.marker(), "").unwrap();
    let e = d.run(&d.host(), request(&one)).await.unwrap_err();
    assert!(e.to_string().contains("another restore"), "{e:#}");
    assert!(d.marker().exists());
}

/// Parts staged for one copy and not wanted by the next would be files no index names.
#[tokio::test]
async fn another_copy_starts_from_an_empty_staging() {
    let mut u = up().await;
    u.put_sent(&["a"]).await;
    let one = u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["b"]).await;
    let two = u.copy(CopySchedule::Nightly).await;
    let d = u.stop();
    let b = d.part_name("b");
    crash(&d, &two, Fetched).await;
    d.restored(&d.host(), &one).await;
    let ix = BackupCopyReader::open(&ObjectStore::index_path(&d.live())).unwrap();
    assert_eq!(ix.parts(None, usize::MAX).unwrap().len(), 1);
    drop(ix);
    let mut files = 0;
    for fan in std::fs::read_dir(d.live().join(".segments")).unwrap() {
        files += std::fs::read_dir(fan.unwrap().path()).unwrap().count();
    }
    assert_eq!(files, 1, "{b} is still there");
}

/// Parts an earlier run staged are reused only if they still hash right.
#[tokio::test]
async fn staged_parts_are_hashed_again_and_good_ones_not_fetched_again() {
    let (d, copy, want, _) = written_to().await;
    crash(&d, &copy, Fetched).await;
    let root = d
        .data
        .join("objectstore-restore/staging")
        .join(PROJECT)
        .join("root");
    let ix = BackupCopyReader::open(&ObjectStore::index_path(&root)).unwrap();
    let parts = ix.parts(None, usize::MAX).unwrap();
    drop(ix);
    let staged = ObjectStore::segment_path(&root, &parts[0].segment).unwrap();
    let len = std::fs::metadata(&staged).unwrap().len();
    std::fs::write(&staged, vec![b'x'; len as usize]).unwrap();
    // The other parts are no longer there to fetch.
    for p in &parts[1..] {
        lose(&d.s3, &format!("{OBJECTS}{}", p.sent.file_id));
    }
    d.restored(&d.host(), &copy).await;
    assert_eq!(contents(&d.live()).await, want);
}

/// What appears in watched directories, by inotify: each name, and whether it was made there
/// rather than moved in.
struct Watch(std::fs::File);

impl Watch {
    fn on<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> Self {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: no pointers; the descriptor is checked and then owned by the `File`.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: just made, and nothing else holds it.
        let f = unsafe { std::fs::File::from_raw_fd(fd) };
        for d in dirs {
            let path = std::ffi::CString::new(d.as_os_str().as_bytes()).unwrap();
            let mask = libc::IN_CREATE | libc::IN_MOVED_TO;
            // SAFETY: a live descriptor and a terminated path.
            let wd = unsafe { libc::inotify_add_watch(f.as_raw_fd(), path.as_ptr(), mask) };
            assert!(wd >= 0, "{}", d.display());
        }
        Self(f)
    }

    fn seen(mut self) -> Vec<(String, bool)> {
        use std::io::Read;
        let (mut out, mut buf) = (Vec::new(), [0; 64 << 10]);
        loop {
            let n = match self.0.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return out,
                r => r.unwrap(),
            };
            // Each event: wd, mask, cookie, the name's length, then the name, zero-padded.
            let mut at = 0;
            while at < n {
                let word = |i: usize| u32::from_ne_bytes(buf[at + i..][..4].try_into().unwrap());
                let (mask, len) = (word(4), word(12) as usize);
                assert_eq!(mask & libc::IN_Q_OVERFLOW, 0);
                let name = buf[at + 16..][..len].split(|&b| b == 0).next().unwrap();
                let name = String::from_utf8_lossy(name).into_owned();
                out.push((name, mask & libc::IN_CREATE != 0));
                at += 16 + len;
            }
        }
    }
}

/// A part is opened in scratch: one cut off midway leaves no piece in the store being restored.
/// So nothing is ever made in the staged root, whole files are only moved in.
#[tokio::test]
async fn parts_only_ever_arrive_whole_in_the_staged_root() {
    let (d, copy, _, _) = written_to().await;
    crash(&d, &copy, Fetched).await;
    let root = d
        .data
        .join("objectstore-restore/staging")
        .join(PROJECT)
        .join("root");
    let mut ids = Vec::new();
    ObjectStore::local_segments(&root, |id, _| ids.push(id.to_string())).unwrap();
    assert_eq!(ids.len(), 3);
    let mut dirs = vec![root.clone()];
    for id in &ids {
        let part = ObjectStore::segment_path(&root, id).unwrap();
        std::fs::remove_file(&part).unwrap();
        dirs.push(part.parent().unwrap().to_path_buf());
    }
    let watch = Watch::on(dirs.iter().map(PathBuf::as_path));
    // Fetched again, into the same staging.
    crash(&d, &copy, Fetched).await;
    let seen = watch.seen();
    assert!(seen.iter().all(|(_, made)| !made), "{seen:?}");
    for id in &ids {
        assert!(seen.iter().any(|(name, _)| name == id), "{id}: {seen:?}");
    }
}
