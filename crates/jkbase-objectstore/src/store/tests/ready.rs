//! Indexes across a planned restart: made ready before an exit that closes nothing, then opened by
//! the next process. The restarting process is a real one, this test binary run again, as the
//! switch it flips is the whole process's and an exit can't be played otherwise.

use super::*;
use crate::store::{Readied, ready_open_indexes};
use redb::StorageBackend;
use redb::backends::FileBackend;
use std::process::{Command, exit};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

const SCENE: &str = "JKB_TEST_READY_SCENE";
const DIR: &str = "JKB_TEST_READY_DIR";
/// The scene was played to its end.
const DONE: i32 = 71;
/// It was cut off in the middle of a write.
const CUT: i32 = 72;

/// Play `scene` in a process of its own, which exits without closing anything.
fn play(scene: &str, dir: &Path) -> (i32, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["store::tests::ready::the_other_process", "--exact"])
        .args(["--nocapture", "--test-threads=1"])
        .env(SCENE, scene)
        .env(DIR, dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    let code = out.status.code().unwrap_or_default();
    assert!(code == DONE || code == CUT, "{scene}: {code}: {said}");
    (code, said.into_owned())
}

/// Not a test of its own: what [`play`] runs.
#[test]
fn the_other_process() {
    let Ok(scene) = std::env::var(SCENE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(DIR).unwrap());
    // One that hangs fails.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        eprintln!("it never ended");
        exit(1)
    });
    // Not dropped if a scene fails: that would wait for the write that never ends.
    let rt = std::mem::ManuallyDrop::new(tokio::runtime::Runtime::new().unwrap());
    // `exit` inside each scene: nothing it opened is dropped.
    match scene.split_once(' ').unwrap_or((&scene, "")) {
        ("fill", _) => rt.block_on(fill(&dir)),
        ("late", _) => rt.block_on(late(&dir)),
        ("under-way", _) => rt.block_on(under_way(&dir)),
        ("out-of-time", _) => rt.block_on(out_of_time(&dir)),
        ("opening", _) => rt.block_on(opening(&dir)),
        ("cut", at) => cut(&dir, at.parse().unwrap()),
        ("open", _) => {
            tracing_subscriber::fmt().with_ansi(false).init();
            let _open = ObjectStore::open(&dir).unwrap();
            exit(DONE)
        }
        _ => panic!("no scene {scene}"),
    }
}

async fn put(s: &ObjectStore, key: &str) {
    s.put_object("bkt", key, key.as_bytes(), "text/plain", None)
        .await
        .unwrap();
}

async fn with_object(dir: &Path, key: &str) -> ObjectStore {
    let s = ObjectStore::open(dir).unwrap();
    if !s.bucket_exists("bkt").await.unwrap() {
        s.create_bucket("bkt").await.unwrap();
    }
    put(&s, key).await;
    s
}

fn in_time() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

async fn make_ready(until: Instant) -> Readied {
    tokio::task::spawn_blocking(move || ready_open_indexes(until))
        .await
        .unwrap()
}

fn all(ready: usize) -> Readied {
    Readied { ready, left: 0 }
}

/// Whether the next open of `dir` repairs it; every one of `keys` must be there, whole.
async fn opens(dir: &Path, keys: &[&str]) -> bool {
    let s = ObjectStore::open(dir).unwrap();
    for key in keys {
        let (_, body) = s.get_object("bkt", key).await.unwrap();
        assert_eq!(read_all(body).await, key.as_bytes(), "{key}");
    }
    s.inner.index.repaired.load(SeqCst)
}

const FILLED: [&str; 3] = ["one", "two", "three"];

async fn fill(dir: &Path) {
    let s = with_object(dir, FILLED[0]).await;
    for key in &FILLED[1..] {
        put(&s, key).await;
    }
    exit(DONE)
}

/// An upload streams when the restart begins and ends after its index was made ready; other
/// stores are first opened after that.
async fn late(dir: &Path) {
    let s = with_object(&dir.join("a"), "before").await;
    let (mut client, body) = tokio::io::duplex(64);
    let theirs = ObjectStore::open(dir.join("a")).unwrap(); // the same store
    let upload = tokio::spawn(async move {
        theirs
            .put_object("bkt", "late", body, "text/plain", None)
            .await
    });
    client.write_all(b"la").await.unwrap();
    while s.inner.index.unreleased_count().unwrap() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(make_ready(in_time()).await, all(1));
    assert_eq!(make_ready(in_time()).await, all(1), "asked again");
    client.write_all(b"te").await.unwrap();
    drop(client);
    upload.await.unwrap().unwrap();
    let _written = with_object(&dir.join("b"), "new").await;
    let _only_opened = ObjectStore::open(dir.join("c")).unwrap();
    exit(DONE)
}

#[tokio::test]
async fn an_upload_that_ends_after_its_index_was_made_ready_is_kept_without_a_repair() {
    let dir = root("ready-late");
    play("fill", &dir.join("c"));
    play("late", &dir);
    assert!(!opens(&dir.join("a"), &["before", "late"]).await);
    assert!(!opens(&dir.join("b"), &["new"]).await);
    assert!(!opens(&dir.join("c"), &FILLED).await, "only opened");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What an earlier server does with such a file: open it, write without the setting, and end
/// unclean. Then it is an index like any other.
#[tokio::test]
async fn a_ready_index_is_written_to_without_the_setting() {
    let dir = root("ready-back");
    play("late", &dir);
    let a = dir.join("a");
    let copy = dir.join("copy");
    std::fs::copy(a.join(INDEX_FILE), &copy).unwrap();
    redb::Database::open(&copy).expect("by plain redb");
    play("fill", &a);
    let keys = ["before", "late", "one", "two", "three"];
    assert!(opens(&a, &keys).await, "a crash still means a repair");
    assert!(!opens(&a, &keys).await, "closed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One write to `a` began before the restart did, and commits after; `b` is written to without
/// pause.
async fn under_way(dir: &Path) {
    let a = with_object(&dir.join("a"), "before").await;
    let b = Arc::new(with_object(&dir.join("b"), "before").await);
    let (begun, is_begun) = oneshot::channel();
    let (go_on, may_go_on) = mpsc::channel::<()>();
    let theirs = a.inner.clone();
    let write = tokio::spawn(async move {
        let held = move || {
            begun.send(()).unwrap();
            may_go_on.recv().unwrap();
            Ok(())
        };
        theirs.ixw(move |ix| ix.write_probe(held)).await
    });
    is_begun.await.unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    for n in 0..8 {
        let (b, writes) = (b.clone(), writes.clone());
        tokio::spawn(async move {
            loop {
                put(&b, &format!("again-{n}")).await;
                writes.fetch_add(1, SeqCst);
            }
        });
    }
    while writes.load(SeqCst) < 8 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ready = tokio::spawn(make_ready(in_time()));
    // Ready only once that write is done.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!ready.is_finished());
    go_on.send(()).unwrap();
    write.await.unwrap().unwrap();
    assert_eq!(ready.await.unwrap(), all(2));
    exit(DONE)
}

#[tokio::test]
async fn a_write_under_way_when_the_restart_begins_undoes_nothing() {
    let dir = root("ready-under-way");
    play("under-way", &dir);
    assert!(!opens(&dir.join("a"), &["before"]).await);
    let again: Vec<String> = (0..8).map(|n| format!("again-{n}")).collect();
    let keys: Vec<&str> = again.iter().map(String::as_str).collect();
    assert!(!opens(&dir.join("b"), &keys).await);
    let _ = std::fs::remove_dir_all(&dir);
}

const PANICS: [&str; 5] = ["panics-0", "panics-1", "panics-2", "panics-3", "panics-4"];
const FINE: [&str; 4] = ["fine-0", "fine-1", "fine-2", "poisoned"];

fn never_ends(ix: &Index, begun: oneshot::Sender<()>) -> Result<()> {
    ix.write_probe(|| {
        begun.send(()).unwrap();
        loop {
            std::thread::park();
        }
    })
}

/// One index is written to all along, one hangs, one is being opened, more panic than there are threads, one
/// is deleted.
async fn out_of_time(dir: &Path) {
    let mut open = Vec::new();
    for name in PANICS.iter().chain(&FINE).chain(&["held", "stuck", "gone"]) {
        open.push(with_object(&dir.join(name), "before").await);
    }
    let slot = |name: &str| OPEN.lock().unwrap()[&dir.join(name)].clone();
    for s in &open[..PANICS.len()] {
        *s.inner.index.commit_hook.lock().unwrap() = Some(Box::new(|| panic!("on purpose")));
    }
    let poisoned = slot("poisoned");
    let poison = std::thread::spawn(move || {
        let _held = poisoned.lock();
        panic!("on purpose")
    });
    poison.join().unwrap_err();
    std::fs::remove_dir_all(dir.join("gone")).unwrap();
    // The one as any write; the other has no permit, so that a thread hangs in redb as it would on
    // a disk that doesn't answer.
    let [held, stuck, _] = open.last_chunk().unwrap();
    let ((held_begun, held_is), (stuck_begun, stuck_is)) = (oneshot::channel(), oneshot::channel());
    let (held, stuck) = (held.inner.clone(), stuck.inner.clone());
    let theirs = held.clone();
    let client = tokio::spawn(async move { theirs.ixw(|ix| never_ends(ix, held_begun)).await });
    tokio::spawn(async move { stuck.ix(|ix| never_ends(ix, stuck_begun)).await });
    held_is.await.unwrap();
    stuck_is.await.unwrap();
    // Its client leaves, and it goes on: still a write that no thread may wait behind.
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    assert!(held.write_permit.try_acquire().is_err());
    let _opening = with_object(&dir.join("opening"), "before").await;
    let opening = slot("opening");
    let _being_opened = opening.lock().unwrap();

    let began = Instant::now();
    let until = began + Duration::from_secs(4);
    // Not awaited: the slot's guard may not be held over that.
    let got = ready_open_indexes(until);
    assert!(began.elapsed() < Duration::from_secs(8), "held up");
    let left = PANICS.len() + 3;
    let ready = FINE.len();
    assert_eq!(got, Readied { ready, left });
    exit(DONE)
}

#[tokio::test]
async fn what_time_runs_out_for_is_repaired_as_ever_and_holds_nobody_up() {
    let dir = root("ready-out-of-time");
    play("out-of-time", &dir);
    for name in FINE {
        assert!(!opens(&dir.join(name), &["before"]).await, "{name}");
    }
    for name in PANICS.iter().chain(&["held", "stuck", "opening"]) {
        assert!(opens(&dir.join(name), &["before"]).await, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The only index is in the middle of a repair, say.
async fn opening(dir: &Path) {
    let _s = with_object(dir, "before").await;
    let slot = OPEN.lock().unwrap()[dir].clone();
    let _being_opened = slot.lock().unwrap();
    let began = Instant::now();
    let got = ready_open_indexes(in_time());
    assert_eq!(got, Readied { ready: 0, left: 1 });
    assert!(began.elapsed() < Duration::from_secs(10), "waited for it");
    exit(DONE)
}

#[test]
fn no_restart_waits_for_an_index_that_is_being_opened() {
    let dir = root("ready-opening");
    play("opening", &dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The file, and the process's end at the `left`th change to it from when that is set.
#[derive(Debug)]
struct Cut {
    file: FileBackend,
    left: Arc<AtomicI64>,
}

impl Cut {
    fn is_now(&self) -> bool {
        self.left.fetch_sub(1, SeqCst) == 0
    }
}

impl StorageBackend for Cut {
    fn len(&self) -> std::io::Result<u64> {
        self.file.len()
    }

    fn read(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        self.file.read(offset, len)
    }

    fn set_len(&self, len: u64) -> std::io::Result<()> {
        if self.is_now() {
            exit(CUT);
        }
        self.file.set_len(len)
    }

    fn sync_data(&self, eventual: bool) -> std::io::Result<()> {
        if self.is_now() {
            exit(CUT);
        }
        self.file.sync_data(eventual)
    }

    /// Half of it is written.
    fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        if self.is_now() {
            self.file.write(offset, &data[..data.len() / 2])?;
            exit(CUT);
        }
        self.file.write(offset, data)
    }
}

fn cut(dir: &Path, at: i64) {
    let path = dir.join(INDEX_FILE);
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let left = Arc::new(AtomicI64::new(i64::MAX));
    let backend = Cut {
        file: FileBackend::new(file).unwrap(),
        left: left.clone(),
    };
    let db = redb::Builder::new().create_with_backend(backend).unwrap();
    let index = Index::over(db, &path).unwrap();
    crate::index::exit_is_near();
    left.store(at, SeqCst);
    index.make_ready().unwrap();
    exit(DONE)
}

/// Whichever change to the file is the last one, and half made.
#[tokio::test]
async fn a_process_killed_while_it_makes_an_index_ready_loses_nothing() {
    let dir = root("ready-cut");
    play("fill", &dir);
    let file = dir.join(INDEX_FILE);
    let unclean = std::fs::read(&file).unwrap();
    let mut repaired = Vec::new();
    loop {
        std::fs::write(&file, &unclean).unwrap();
        let (ended, _) = play(&format!("cut {}", repaired.len()), &dir);
        repaired.push(opens(&dir, &FILLED).await);
        if ended == DONE {
            break;
        }
        assert!(repaired.len() < 200, "it never ends");
    }
    // A page or more, the header twice and a sync after each, at least.
    assert!(repaired.len() > 5, "{repaired:?}");
    assert!(repaired[0], "nothing was written yet");
    assert!(!repaired[repaired.len() - 1], "it was done");
    // From one change on it is ready, and not before.
    assert!(repaired.is_sorted_by_key(|r| !r), "{repaired:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_repair_is_one_line_with_its_project_size_and_time() {
    let dir = root("ready-line").join("some-project");
    let lines = |said: &str| -> Vec<String> {
        let repair = |l: &&str| l.contains("storage index");
        said.lines().filter(repair).map(str::to_string).collect()
    };
    play("fill", &dir);
    let size = std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len();
    let said = lines(&play("open", &dir).1);
    let [line] = &said[..] else {
        panic!("{said:?}");
    };
    assert!(line.contains("repaired: it was not closed"), "{line}");
    assert!(line.contains("project=some-project"), "{line}");
    assert!(line.contains(&format!("bytes={size}")), "{line}");
    assert!(line.contains("took_ms="), "{line}");
    drop(ObjectStore::open(&dir).unwrap());
    assert_eq!(lines(&play("open", &dir).1), [""; 0], "it was closed");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}
