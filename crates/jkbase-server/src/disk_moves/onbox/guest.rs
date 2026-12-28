//! A stand-in for Firecracker with a busy guest: the same API, the same way to the disk (through the
//! page cache of the device it was given), and it knows what every block must hold.

use super::*;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const MB: usize = 1 << 20;
pub(super) const BYTES: usize = 64 * MB;
const BLOCK: usize = 4096;

struct State {
    file: Option<File>,
    on: PathBuf,
    running: bool,
    end: bool,
    /// The number of the last write to each block; `frozen`: as of the last move's pause.
    blocks: Vec<u64>,
    frozen: Vec<u64>,
    writes: u64,
    stale: usize,
    paused_at: Option<Instant>,
    last_pause: Duration,
}

pub(super) struct Guest {
    state: Arc<Mutex<State>>,
    refuse: Arc<AtomicBool>,
    api: Api,
    drive: DataDrive,
    writer: Option<std::thread::JoinHandle<()>>,
}

fn content(block: usize, write: u64) -> [u8; BLOCK] {
    let mut b = [0; BLOCK];
    if write != 0 {
        for (i, w) in b.chunks_exact_mut(8).enumerate() {
            w.copy_from_slice(&(write ^ ((block as u64) << 40) ^ ((i as u64) << 24)).to_le_bytes());
        }
    }
    b
}

fn wrong(image: impl Fn(usize) -> [u8; BLOCK], blocks: &[u64]) -> usize {
    let bad = |(i, w): &(usize, &u64)| image(*i) != content(*i, **w);
    blocks.iter().enumerate().filter(bad).count()
}

impl Guest {
    pub(super) fn start(s: &Scratch) -> Self {
        File::create(&s.img).unwrap().set_len(BYTES as u64).unwrap();
        let on = losetup(&s.img);
        let file = File::options().read(true).write(true).open(&on).unwrap();
        let state = Arc::new(Mutex::new(State {
            file: Some(file),
            on,
            running: true,
            end: false,
            blocks: vec![0; BYTES / BLOCK],
            frozen: Vec::new(),
            writes: 0,
            stale: 0,
            paused_at: None,
            last_pause: Duration::ZERO,
        }));
        let refuse = Arc::new(AtomicBool::new(false));
        let api = s.dir.join("api");
        let listener = UnixListener::bind(&api).unwrap();
        let (st, no) = (state.clone(), refuse.clone());
        std::thread::spawn(move || serve(listener, &st, &no));
        let st = state.clone();
        let writer = std::thread::spawn(move || write(&st));
        let g = Self {
            state,
            refuse,
            api: Api {
                socket: api,
                pid: None,
            },
            drive: DataDrive::default(),
            writer: Some(writer),
        };
        g.run_for(200);
        g
    }

    pub(super) fn vm<'a>(
        &'a self,
        records: &'a dyn Records,
        budget: Duration,
        at: &'a dyn Fn(Step),
    ) -> Vm<'a> {
        Vm {
            api: &self.api,
            drive_id: "data",
            drive: &self.drive,
            records,
            held: &crate::disk_moves::held::NotHeld,
            doubt: Doubt::new(self.api.socket.with_extension("doubt"), "stand-in"),
            budget,
            is_jailed: false,
            at,
        }
    }

    pub(super) fn on(&self) -> PathBuf {
        self.state.lock().unwrap().on.clone()
    }

    pub(super) fn refuse(&self, yes: bool) {
        self.refuse.store(yes, Ordering::SeqCst);
    }

    pub(super) fn last_pause(&self) -> Duration {
        self.state.lock().unwrap().last_pause
    }

    /// Fails unless the guest runs and writes meanwhile.
    pub(super) fn run_for(&self, ms: u64) {
        let before = self.state.lock().unwrap().writes;
        std::thread::sleep(Duration::from_millis(ms));
        let until = Instant::now() + Duration::from_secs(5);
        while self.state.lock().unwrap().writes == before {
            assert!(Instant::now() < until, "the guest doesn't write");
        }
    }

    /// `copy` is exactly what the disk held in the pause of the last move.
    pub(super) fn assert_was(&self, copy: &[u8]) {
        let at = |i: usize| copy[i * BLOCK..][..BLOCK].try_into().unwrap();
        let s = self.state.lock().unwrap();
        assert_eq!(wrong(at, &s.frozen), 0, "blocks of the copy are wrong");
        assert_ne!(s.frozen, s.blocks, "the guest wrote nothing since");
    }

    /// Nothing it wrote is lost and nothing it read was stale.
    pub(super) fn stop_and_check(&mut self, img: &Path) {
        self.state.lock().unwrap().end = true;
        self.writer.take().unwrap().join().unwrap();
        let mut s = self.state.lock().unwrap();
        let f = s.file.take().unwrap();
        f.sync_all().unwrap();
        drop(f);
        let f = File::open(img).unwrap();
        let at = |i: usize| {
            let mut b = [0; BLOCK];
            f.read_exact_at(&mut b, (i * BLOCK) as u64).unwrap();
            b
        };
        assert_eq!((wrong(at, &s.blocks), s.stale), (0, 0), "lost, stale");
        eprintln!("[disk-moves] {} writes, none lost or stale", s.writes);
    }
}

/// A failed test ends its writer too, which lets go of the devices.
impl Drop for Guest {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.end = true;
        s.running = false;
        s.file = None;
    }
}

/// Writes blocks at random places as fast as it can, and reads as many back.
fn write(state: &Mutex<State>) {
    let mut r = 0x9e37_79b9_7f4a_7c15u64;
    let mut place = move || {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r as usize % (BYTES / BLOCK)
    };
    loop {
        let mut s = state.lock().unwrap();
        if s.end {
            return;
        }
        if s.running {
            for _ in 0..16 {
                let (w, r) = (place(), place());
                s.writes += 1;
                s.blocks[w] = s.writes;
                let data = content(w, s.writes);
                let mut got = [0; BLOCK];
                let f = s.file.as_ref().unwrap();
                f.write_all_at(&data, (w * BLOCK) as u64).unwrap();
                f.read_exact_at(&mut got, (r * BLOCK) as u64).unwrap();
                s.stale += (got != content(r, s.blocks[r])) as usize;
            }
        }
        drop(s);
        // Lets the API in, which a thread that takes the lock again at once would starve.
        std::thread::sleep(Duration::from_micros(50));
    }
}

fn serve(listener: UnixListener, state: &Mutex<State>, refuse: &AtomicBool) {
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { return };
        let mut buf = Vec::new();
        let mut chunk = [0; 1024];
        while let Ok(n @ 1..) = conn.read(&mut chunk) {
            buf.extend_from_slice(&chunk[..n]);
            // Bodies here are one flat JSON object, so a request ends at its brace.
            while let Some(end) = buf.iter().position(|b| *b == b'}') {
                let request: Vec<u8> = buf.drain(..=end).collect();
                let body = &request[request.iter().position(|b| *b == b'{').unwrap()..];
                let body: serde_json::Value = serde_json::from_slice(body).unwrap();
                let ok = answer(&mut state.lock().unwrap(), &body, refuse);
                let status = if ok {
                    "204 "
                } else {
                    "400 \r\nContent-Length: 0"
                };
                let _ = conn.write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes());
            }
        }
    }
}

fn answer(s: &mut State, body: &serde_json::Value, refuse: &AtomicBool) -> bool {
    if let Some(to) = body["state"].as_str() {
        s.running = to == "Resumed";
        if s.running {
            s.last_pause = s.paused_at.take().map_or(s.last_pause, |t| t.elapsed());
        } else {
            s.paused_at = Some(Instant::now());
        }
        return true;
    }
    let dev = PathBuf::from(body["path_on_host"].as_str().unwrap());
    // As Firecracker: the new device is open before the old is let go.
    let Ok(new) = File::options().read(true).write(true).open(&dev) else {
        return false;
    };
    if refuse.load(Ordering::SeqCst) {
        return false;
    }
    assert!(!s.running, "moved while it ran");
    s.frozen = s.blocks.clone();
    s.file = Some(new);
    s.on = dev;
    true
}
