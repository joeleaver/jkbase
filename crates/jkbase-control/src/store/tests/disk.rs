use super::*;
use redb::StorageBackend;
use redb::backends::FileBackend;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// What a busy hard disk takes to sync.
const SYNC: Duration = Duration::from_millis(100);

/// A disk that syncs slowly, and not at all while it `fails`.
#[derive(Debug)]
struct Disk {
    file: FileBackend,
    sync: Duration,
    fails: Arc<AtomicBool>,
}

impl StorageBackend for Disk {
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }
    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.file.read(offset, len)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        std::thread::sleep(self.sync);
        if self.fails.load(SeqCst) {
            return Err(io::Error::other("the disk is broken"));
        }
        self.file.sync_data(eventual)
    }
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.file.write(offset, data)
    }
}

/// The store at `path`, on such a disk.
pub(super) fn store_on(path: &Path, sync: Duration, fails: Arc<AtomicBool>) -> Store {
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let file = FileBackend::new(file).unwrap();
    let disk = Disk { file, sync, fails };
    Store::start(redb::Builder::new().create_with_backend(disk).unwrap()).unwrap()
}

/// The longest that anybody waited for an answer while `writes` ran, begun by a timer as the
/// server's loops are, and how long that took.
fn longest_wait(writes: impl FnOnce(&Store) + Send + 'static) -> (Duration, Duration) {
    let (_, path) = tmp_db();
    let store = store_on(&path, SYNC, Arc::default());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let at = listener.local_addr().unwrap();
    rt.spawn(async move {
        while let Ok((mut visitor, _)) = listener.accept().await {
            tokio::spawn(
                async move { tokio::io::AsyncWriteExt::write_all(&mut visitor, b"hi").await },
            );
        }
    });
    let writer = rt.spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let began = Instant::now();
        writes(&store);
        began.elapsed()
    });
    let mut longest = Duration::ZERO;
    while !writer.is_finished() {
        let asked = Instant::now();
        let mut visitor = std::net::TcpStream::connect(at).unwrap();
        visitor.read_exact(&mut [0; 2]).unwrap();
        longest = longest.max(asked.elapsed());
        std::thread::sleep(Duration::from_millis(5));
    }
    (longest, rt.block_on(writer).unwrap())
}

/// While a task of the runtime waits for the disk, the runtime goes on accepting and answering.
#[test]
fn nobody_waits_for_a_write_to_the_disk() {
    let (longest, took) = longest_wait(|store| {
        for n in 0..5 {
            store.add_usage("p", 3600 * n, 1, 1, 1, 1, 60).unwrap();
        }
    });
    println!("longest wait {longest:?} in {took:?} of writes");
    assert!(took >= 5 * SYNC, "{took:?}");
    assert!(longest < SYNC, "{longest:?}");
}
