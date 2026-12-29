use super::*;
use crate::database::tests::why;
use std::io::Write;
use std::net::{TcpListener, TcpStream};

fn export(lines: &[&str]) -> &'static str {
    why(whole_export(lines.join("\n").as_bytes())).0
}

#[test]
fn an_export_counts_only_whole() {
    let head = r#"{"kind":"header"}"#;
    let row = r#"{"kind":"object","type":"T","id":1}"#;
    let end = |n: u64| {
        format!(
            r#"{{"kind":"trailer","complete":true,"counts":{{"T":{{"objects":{n}}},"U":{{}}}}}}"#
        )
    };
    assert_eq!(export(&[head, row, row, &end(2)]), "good");
    assert_eq!(export(&[head, &end(0)]), "good");
    assert_eq!(export(&[head, row, &end(2)]), "bad");
    assert_eq!(export(&[head, row, row, &end(1)]), "bad");
    assert_eq!(export(&[head, row]), "bad");
    assert_eq!(export(&[head, &row[..9]]), "bad");
    assert_eq!(export(&[]), "bad");
    let halted = end(1).replace("true", "false");
    assert_eq!(export(&[head, row, &halted]), "bad");
    assert_eq!(export(&[row, &end(1)]), "could not tell");
    let newer = r#"{"kind":"blob"}"#;
    assert_eq!(export(&[head, newer, &end(0)]), "could not tell");
}

const LOG: &[u8] = b"log";
/// Set for the process that stands in for the engine: how it is to behave.
const STAND_IN: &str = "COPYCHECK_STAND_IN";

/// Not a test: with [`STAND_IN`] set, an engine that serves up to some point and then ends in
/// some way, `<phase>:<end>`.
#[test]
fn stand_in() {
    let Ok(how) = std::env::var(STAND_IN) else {
        return;
    };
    let (phase, end) = how.rsplit_once(':').unwrap();
    let end = |s: Option<TcpStream>| -> ! {
        // As a process killed whole: its sockets are closed before anyone can reap it.
        drop(s);
        // SAFETY: signals to this process, and its exit.
        unsafe {
            match end.strip_prefix("exit") {
                Some(code) => libc::_exit(code.parse().unwrap()),
                None => {
                    let signal = end.parse().unwrap();
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                    libc::_exit(77)
                }
            }
        }
    };
    if let Some(said) = phase.strip_prefix("start=") {
        eprintln!("{said}");
        end(None);
    }
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = std::env::var("COPYCHECK_PORT").unwrap();
    std::fs::write(format!("{to}.new"), l.local_addr().unwrap().to_string()).unwrap();
    std::fs::rename(format!("{to}.new"), &to).unwrap();
    for s in l.incoming() {
        let mut s = s.unwrap();
        let asked = request(&mut s);
        let ok = "HTTP/1.0 200 OK\r\n\r\n";
        let row = r#"{"kind":"object","type":"T","id":1}"#;
        let all = r#"{"kind":"trailer","complete":true,"counts":{"T":{"objects":1}}}"#;
        let export = format!("{ok}{{\"kind\":\"header\"}}\n{row}\n");
        if asked.starts_with("GET /health") {
            write!(s, "{ok}").unwrap();
        } else if asked.starts_with("GET /admin/export") {
            match phase {
                "asked" => end(Some(s)),
                "short" => write!(s, "{export}").unwrap(),
                "export" => {
                    write!(s, "{export}").unwrap();
                    end(Some(s));
                }
                _ => writeln!(s, "{export}{all}").unwrap(),
            }
        } else if phase == "backup" {
            end(Some(s));
        } else {
            write!(s, "{ok}{{\"manifest\":{{\"max_version\":7}}}}").unwrap();
        }
    }
}

/// All of one request: closing a socket with some of it unread would reset the connection.
fn request(s: &mut TcpStream) -> String {
    let mut r = BufReader::new(s);
    let (mut head, mut body) = (String::new(), 0);
    while !head.ends_with("\r\n\r\n") {
        let at = head.len();
        assert!(r.read_line(&mut head).unwrap() > 0);
        if let Some(n) = head[at..].strip_prefix("Content-Length: ") {
            body = n.trim().parse().unwrap();
        }
    }
    r.read_exact(&mut vec![0; body]).unwrap();
    head
}

fn judged(how: &str) -> (&'static str, String) {
    let dir = tempfile::tempdir().unwrap();
    let (port, log) = (dir.path().join("port"), dir.path().join("engine.log"));
    std::fs::write(dir.path().join("wal.log"), LOG).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "engine::tests::stand_in", "--nocapture"])
        .env(STAND_IN, how)
        .env("COPYCHECK_PORT", &port)
        .stdout(Stdio::null())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut engine = Engine {
        child,
        log,
        at: HTTP,
        served: false,
        // One that lives on is waited for in full.
        dying: if how.starts_with("short") {
            Duration::from_secs(1)
        } else {
            DYING
        },
    };
    if !how.starts_with("start=") {
        let end = Instant::now() + Duration::from_secs(60);
        engine.at = loop {
            if let Ok(at) = std::fs::read_to_string(&port) {
                break at.parse().unwrap();
            }
            assert!(Instant::now() < end, "the stand-in never came up");
            std::thread::sleep(Duration::from_millis(5));
        };
    } else {
        // Nobody listens there: it ends before it serves.
        engine.at = ([127, 0, 0, 1], 1).into();
    }
    let m = Manifest {
        max_version: 7,
        wal_bytes: LOG.len() as u64,
        wal: sha256(&dir.path().join("wal.log"), LOG.len() as u64).unwrap(),
        tables: 0,
    };
    why(engine.judge(&m, dir.path()))
}

#[test]
fn an_engine_that_dies_says_nothing_of_the_copy() {
    assert_eq!(judged("none:exit0").0, "good");
    // Side by side, as each takes a while to be seen to be dead.
    std::thread::scope(|all| {
        for end in ["9", "6", "11", "15", "exit101", "exit1", "exit0"] {
            all.spawn(move || {
                for phase in ["asked", "export", "backup"] {
                    let (verdict, why) = judged(&format!("{phase}:{end}"));
                    assert_eq!(verdict, "could not tell", "{phase}:{end}: {why}");
                    let said = why.contains("signal") || why.contains("stopped");
                    assert!(said, "{phase}:{end}: {why}");
                }
            });
        }
    });
}

#[test]
fn an_engine_that_lives_and_reads_too_little_says_bad() {
    let (verdict, why) = judged("short:exit0");
    assert!(verdict == "bad" && why.contains("all of it"), "{why}");
}

#[test]
fn only_a_refusal_in_words_is_about_the_copy() {
    let refuse = "restore failed: SST corrupted: ";
    for (how, want) in [
        (format!("start={refuse}bad magic:exit1"), "bad"),
        (
            format!("start={refuse}unsupported version: 9:exit1"),
            "could not tell",
        ),
        (
            "start=catalog format version 9 is not supported by this binary:exit1".into(),
            "could not tell",
        ),
        (
            "start=restore failed: Cannot allocate memory (os error 12):exit1".into(),
            "could not tell",
        ),
        (
            "start=memory allocation of 9 bytes failed:6".into(),
            "could not tell",
        ),
        (format!("start={refuse}bad magic:9"), "could not tell"),
        (
            "start=thread 'main' panicked:exit101".into(),
            "could not tell",
        ),
    ] {
        let (verdict, why) = judged(&how);
        assert_eq!(verdict, want, "{how}: {why}");
    }
}
