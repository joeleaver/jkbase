use super::*;
use std::os::unix::net::UnixListener;
use std::sync::Arc;

/// Answers as Firecracker does, one request after the other, and notes what it was asked.
struct Fake {
    dir: tempfile::TempDir,
    log: Arc<Mutex<Vec<(Instant, String)>>>,
}

/// What the fake does with a request: how long it takes, and its status. 0 closes the connection.
type Rule = fn(&str) -> (u64, u16);

impl Fake {
    fn new(rule: Rule) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = UnixListener::bind(dir.path().join("s")).unwrap();
        let seen = log.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = Vec::new();
                loop {
                    // A request has a status line's shape as far as `parse` cares: "PATCH 200 …" no;
                    // so cut it by hand.
                    let mut chunk = [0; 1024];
                    let whole = buf.windows(4).position(|w| w == b"\r\n\r\n").and_then(|e| {
                        let head = String::from_utf8_lossy(&buf[..e]).into_owned();
                        let len = head.split("Length: ").nth(1)?.lines().next()?;
                        let used = e + 4 + len.parse::<usize>().ok()?;
                        (buf.len() >= used).then_some((e, used))
                    });
                    let Some((e, used)) = whole else {
                        match conn.read(&mut chunk) {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => break,
                        }
                        continue;
                    };
                    let body = String::from_utf8_lossy(&buf[e + 4..used]).into_owned();
                    buf.drain(..used);
                    seen.lock().unwrap().push((Instant::now(), body.clone()));
                    let (ms, status) = rule(&body);
                    std::thread::sleep(Duration::from_millis(ms));
                    if status == 0 {
                        break;
                    }
                    let answer = if status == 204 {
                        "HTTP/1.1 204 \r\nServer: x\r\n\r\n".to_string()
                    } else {
                        format!("HTTP/1.1 {status} \r\nContent-Length: 2\r\n\r\n{{}}")
                    };
                    let _ = conn.write_all(answer.as_bytes());
                }
            }
        });
        Self { dir, log }
    }

    fn api(&self) -> Api {
        Api {
            socket: self.dir.path().join("s"),
            pid: None,
        }
    }

    fn pause(&self, ms: u64, work: impl FnOnce(&mut Pause<'_>) -> Result<()>) -> Outcome {
        paused(&self.api(), Duration::from_millis(ms), work).unwrap()
    }

    fn asked(&self) -> Vec<String> {
        let kind = |b: &String| {
            ["Paused", "Resumed", "drive_id"]
                .into_iter()
                .find(|k| b.contains(k))
                .unwrap()
                .to_string()
        };
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| kind(b))
            .collect()
    }
}

fn go(p: &mut Pause<'_>) -> Result<()> {
    p.move_drive("data", Path::new("/dev/x"))
}

#[test]
fn work_done_in_time_is_committed() {
    let f = Fake::new(|_| (0, 204));
    let o = f.pause(5000, go);
    assert!(o.committed && o.error.is_none(), "{o:?}");
    assert_eq!((o.drive, o.resumed), (Drive::New, Resumed::Yes));
    assert_eq!(f.asked(), ["Paused", "drive_id", "Resumed"]);
}

#[test]
fn a_refused_move_leaves_the_drive_and_resumes() {
    let f = Fake::new(|b| (0, if b.contains("drive_id") { 400 } else { 204 }));
    let o = f.pause(5000, go);
    assert!(!o.committed && o.error.is_some());
    assert_eq!((o.drive, o.resumed), (Drive::Old, Resumed::Yes));
}

/// The working thread hangs: the VM runs again at the budget, and what the thread does later neither
/// counts nor reaches the VM.
#[test]
fn a_thread_that_hangs_is_cut_off() {
    let f = Fake::new(|_| (0, 204));
    let log = f.log.clone();
    let o = f.pause(50, |p| {
        std::thread::sleep(Duration::from_millis(600));
        let resumed = log.lock().unwrap().last().unwrap().clone();
        assert!(resumed.1.contains("Resumed"));
        assert!(resumed.0.elapsed() > Duration::from_millis(300), "too late");
        assert!(go(p).is_err());
        Ok(())
    });
    assert!(!o.committed && o.error.is_some(), "{o:?}");
    assert_eq!((o.drive, o.resumed), (Drive::Old, Resumed::Yes));
    assert!(o.length < Duration::from_millis(300), "{:?}", o.length);
    assert_eq!(f.asked(), ["Paused", "Resumed"]);
}

/// The watchdog fires during the `PATCH`: it is carried out before the resume, and is known to be.
#[test]
fn a_move_in_flight_at_the_budget_is_carried_out_but_void() {
    let f = Fake::new(|b| (if b.contains("drive_id") { 300 } else { 0 }, 204));
    let o = f.pause(50, go);
    assert!(!o.committed);
    assert_eq!((o.drive, o.resumed), (Drive::New, Resumed::Yes));
    assert_eq!(f.asked(), ["Paused", "drive_id", "Resumed"]);
}

#[test]
fn a_panic_resumes() {
    let f = Fake::new(|_| (0, 204));
    let o = f.pause(5000, |_| panic!("on purpose"));
    assert!(!o.committed);
    assert_eq!(o.resumed, Resumed::Yes);
}

/// The connection breaks at the move: resumed over a new one, and nobody claims to know the drive.
#[test]
fn a_broken_connection_still_resumes() {
    let f = Fake::new(|b| (0, if b.contains("drive_id") { 0 } else { 204 }));
    let o = f.pause(5000, go);
    assert!(!o.committed);
    assert_eq!((o.drive, o.resumed), (Drive::Unknown, Resumed::Yes));
    assert_eq!(f.asked().last().unwrap(), "Resumed");
}

#[test]
fn a_dead_vm_is_told() {
    let f = Fake::new(|b| (0, if b.contains("Resumed") { 400 } else { 204 }));
    assert_eq!(f.pause(5000, go).resumed, Resumed::No);
    let none = Api {
        socket: f.dir.path().join("none"),
        pid: None,
    };
    assert!(paused(&none, BUDGET, |_| Ok(())).is_err());
}

/// P0-JAIL-2: a socket another process answers gets no request.
#[test]
fn a_known_vm_is_asked_at_its_own_process_only() {
    let f = Fake::new(|_| (0, 204));
    let me = std::process::id();
    let at = |pid| Api {
        pid: Some(pid),
        ..f.api()
    };
    let e = paused(&at(me + 1), BUDGET, |_| Ok(())).unwrap_err();
    assert!(format!("{e:#}").contains("is answered by"), "{e:#}");
    assert!(f.asked().is_empty());
    assert!(paused(&at(me), BUDGET, |_| Ok(())).unwrap().committed);
}

#[test]
fn an_answer_without_an_end_is_cut_off() {
    let long = format!("HTTP/1.1 200 \r\nContent-Length: {}\r\n\r\n", usize::MAX);
    assert!(parse(long.as_bytes()).is_err());
    let (conn, mut vm) = UnixStream::pair().unwrap();
    let writer = std::thread::spawn(move || while vm.write_all(&[b'x'; 65536]).is_ok() {});
    let mut answers = Answers {
        conn,
        buf: Vec::new(),
        owed: 1,
    };
    let e = answers.next(ANSWER_WAIT).unwrap_err();
    assert!(e.to_string().contains("doesn't end"), "{e}");
    assert!(answers.buf.len() < 2 * MAX_ANSWER);
    drop(answers);
    writer.join().unwrap();
}

#[test]
fn answers_are_cut_apart() {
    let two = b"HTTP/1.1 204 \r\nServer: x\r\n\r\nHTTP/1.1 400 \r\ncontent-length: 3\r\n\r\nabc";
    let (status, body, used) = parse(two).unwrap().unwrap();
    assert_eq!((status, body.as_str()), (204, ""));
    assert_eq!(parse(&two[used..two.len() - 1]).unwrap(), None);
    let (status, body, _) = parse(&two[used..]).unwrap().unwrap();
    assert_eq!((status, body.as_str()), (400, "abc"));
}

/// One deadline for all answers together, from the pause on: not one for each.
#[test]
fn a_move_that_hangs_is_given_up_ten_seconds_after_the_pause() {
    let f = Fake::new(|b| match b {
        b if b.contains("Paused") => (3000, 204),
        b if b.contains("drive_id") => (30_000, 204),
        _ => (0, 204),
    });
    let begun = Instant::now();
    let o = f.pause(20_000, go);
    let took = begun.elapsed();
    assert!(!o.committed && o.error.is_some(), "{o:?}");
    assert_eq!(o.resumed, Resumed::No);
    assert!(took >= ANSWER_WAIT, "{took:?}");
    assert!(took < ANSWER_WAIT + Duration::from_secs(2), "{took:?}");
}
