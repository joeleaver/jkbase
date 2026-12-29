use super::*;
use redb::StorageBackend;
use redb::backends::InMemoryBackend;
use std::io::{self, Read};
use std::time::{Duration, Instant};

/// What a busy hard disk takes to sync.
const SYNC: Duration = Duration::from_millis(100);

/// A disk that syncs slowly.
#[derive(Debug)]
struct SlowDisk(InMemoryBackend);

impl StorageBackend for SlowDisk {
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.0.read(offset, len)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        std::thread::sleep(SYNC);
        self.0.sync_data(eventual)
    }
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.write(offset, data)
    }
}

/// The longest that anybody waited for an answer while `writes` ran, begun by a timer as the
/// server's loops are, and how long that took.
fn longest_wait(writes: impl FnOnce(&Store) + Send + 'static) -> (Duration, Duration) {
    let slow = SlowDisk(InMemoryBackend::new());
    let store = Store::start(redb::Builder::new().create_with_backend(slow).unwrap()).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let at = listener.local_addr().unwrap();
    rt.spawn(async move {
        while let Ok((mut visitor, _)) = listener.accept().await {
            tokio::spawn(async move { tokio::io::AsyncWriteExt::write_all(&mut visitor, b"hi").await });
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
