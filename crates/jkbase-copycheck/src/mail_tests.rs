use super::*;
use crate::database::tests::why;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// A mail server with two accounts and a queue, which answers in pages of two.
#[derive(Default)]
struct Fake {
    /// By account; the queue's under `None`.
    letters: HashMap<Option<&'static str>, Vec<Hash>>,
    bodies: HashMap<Hash, Vec<u8>>,
    /// Instead of the answer to this method, or to a download.
    instead: HashMap<&'static str, String>,
    read: Vec<String>,
}

fn sum(b: &[u8]) -> Hash {
    *blake3::hash(b).as_bytes()
}

fn mailbox() -> Fake {
    let mut f = Fake::default();
    for (of, n) in [(Some("b"), 5), (Some("c"), 1), (None, 1)] {
        for i in 0..n {
            let body = format!("letter {i} of {of:?}").into_bytes();
            f.letters.entry(of).or_default().push(sum(&body));
            f.bodies.insert(sum(&body), body);
        }
    }
    f
}

fn http(code: u16, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.0 {code} So\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body].concat()
}

impl Fake {
    fn say(&mut self, path: &str, body: &[u8]) -> Vec<u8> {
        if let Some(id) = path.strip_prefix("/jmap/download/a/") {
            let id = id.strip_suffix("/x").unwrap();
            self.read.push(id.into());
            return match (
                self.instead.get("body"),
                self.bodies.get(&hash_of(id).unwrap()),
            ) {
                (Some(said), _) => said.clone().into_bytes(),
                (_, Some(b)) => http(200, b),
                _ => http(404, b"{}"),
            };
        }
        let v: Value = serde_json::from_slice(body).unwrap();
        let (method, args) = (
            v["methodCalls"][0][0].as_str().unwrap(),
            &v["methodCalls"][0][1],
        );
        if let Some(said) = self.instead.get(method) {
            return said.clone().into_bytes();
        }
        let page = |all: Vec<String>| {
            let from = args["position"].as_u64().unwrap_or(0) as usize;
            all.into_iter().skip(from).take(2).collect::<Vec<_>>()
        };
        let none = Vec::new();
        let account = args["accountId"].as_str();
        let of = self.letters.iter().find(|(k, _)| **k == account);
        let of = of.map_or(&none, |(_, l)| l);
        let answer = match method {
            "x:Account/query" => json!({ "ids": page(vec!["b".into(), "c".into()]) }),
            "Email/query" | "x:QueuedMessage/query" => {
                json!({ "ids": page((0..of.len()).map(|i| i.to_string()).collect()) })
            }
            "Email/get" | "x:QueuedMessage/get" => {
                let ids = args["ids"].as_array().unwrap().iter();
                let list = ids.map(|id| {
                    let n: usize = id.as_str().unwrap().parse().unwrap();
                    json!({ "id": id, "blobId": blob_id(&of[n]) })
                });
                json!({ "list": list.collect::<Vec<_>>() })
            }
            _ => panic!("{method}"),
        };
        let v = json!({ "methodResponses": [[method, answer, "0"]] });
        http(200, v.to_string().as_bytes())
    }
}

fn request(s: &mut TcpStream) -> (String, Vec<u8>) {
    let mut r = BufReader::new(s);
    let (mut path, mut len) = (String::new(), 0);
    loop {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        if path.is_empty() {
            path = line.split(' ').nth(1).unwrap().into();
        }
        if let Some(n) = line.strip_prefix("Content-Length: ") {
            len = n.trim().parse().unwrap();
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    (path, body)
}

struct Run {
    server: Server,
    fake: Arc<Mutex<Fake>>,
    dir: tempfile::TempDir,
}

/// `process`: a shell's words for how the server's process fares; its answers come from here.
fn run(fake: Fake, process: &str) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("server.log");
    let out = File::create(&log).unwrap();
    let mut sh = Command::new("sh");
    let child = sh.args(["-c", process]).stdout(out).spawn().unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let fake = Arc::new(Mutex::new(fake));
    let of = fake.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let (path, body) = request(&mut s);
            let said = of.lock().unwrap().say(&path, &body);
            let _ = s.write_all(&said);
        }
    });
    let server = Server {
        child,
        log,
        at,
        blobs: dir.path().join("blobs"),
        served: false,
    };
    Run { server, fake, dir }
}

const UP: &str = "exec sleep 600";

impl Run {
    /// Without the wait for a server that isn't dying.
    fn read(&mut self, every: bool) -> (&'static str, String) {
        why(self.server.read_all(every).map(drop))
    }

    fn file(&self, hash: &Hash, holds: &[u8]) {
        let at = self.server.file(hash);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, holds).unwrap();
    }
}

#[test]
fn a_whole_mailbox_is_good_and_each_body_was_read() {
    for every in [true, false] {
        let mut r = run(mailbox(), UP);
        assert_eq!(r.read(every), ("good", String::new()));
        let fake = r.fake.lock().unwrap();
        let read: HashSet<_> = fake.read.iter().map(|id| hash_of(id).unwrap()).collect();
        assert_eq!(read, fake.bodies.keys().copied().collect());
    }
}

#[test]
fn a_missing_body_is_bad_only_if_its_file_is_gone() {
    // The last account's, and the queue's: nothing is left out.
    for of in [Some("c"), None] {
        let mut f = mailbox();
        let hash = f.letters[&of][0];
        f.bodies.remove(&hash);
        let mut r = run(f, UP);
        assert_eq!(r.read(true).0, "bad", "{of:?}");
        r.file(&hash, b"here");
        assert_eq!(r.read(true).0, "could not tell", "{of:?}");
    }
}

#[test]
fn an_altered_body_is_bad_and_a_cut_off_answer_not_told() {
    let mut f = mailbox();
    let hash = f.letters[&Some("b")][3];
    f.bodies.insert(hash, b"letter 3 of Some(\"B\")".to_vec());
    assert_eq!(run(f, UP).read(true).0, "bad");
    let mut f = mailbox();
    let cut = "HTTP/1.0 200 OK\r\nContent-Length: 90\r\n\r\nletter";
    f.instead.insert("body", cut.into());
    assert_eq!(run(f, UP).read(true).0, "could not tell");
}

#[test]
fn a_body_that_does_not_unpack_is_bad_if_its_file_can_be_read() {
    let failed = String::from_utf8(http(500, b"{}")).unwrap();
    let mut f = mailbox();
    f.instead.insert("body", failed.clone());
    // The server's own fault.
    assert_eq!(run(f, UP).read(true).0, "could not tell");
    let mut f = mailbox();
    let hash = f.letters[&Some("b")][0];
    f.instead.insert("body", failed);
    let mut r = run(f, UP);
    std::fs::write(&r.server.log, "ERROR x (store.decompress-error) secret").unwrap();
    assert_eq!(r.read(true).0, "could not tell");
    r.file(&hash, b"here");
    let (verdict, why) = r.read(true);
    assert!(verdict == "bad" && !why.contains("secret"), "{why}");
}

#[test]
fn a_failed_listing_is_bad_only_if_the_store_is_damaged() {
    let error = json!({ "methodResponses": [["error", {"type": "serverUnavailable"}, "0"]] });
    let error = String::from_utf8(http(200, error.to_string().as_bytes())).unwrap();
    for method in ["Email/query", "Email/get", "x:QueuedMessage/query"] {
        let mut f = mailbox();
        f.instead.insert(method, error.clone());
        let mut r = run(f, UP);
        assert_eq!(r.read(true).0, "could not tell", "{method}");
        std::fs::write(&r.server.log, "reason = \"SST corrupted: secret\"").unwrap();
        let (verdict, why) = r.read(true);
        assert!(verdict == "bad" && !why.contains("secret"), "{why}");
    }
}

#[test]
fn a_letter_listed_and_not_held_is_bad() {
    let mut f = mailbox();
    let none = json!({ "methodResponses": [["Email/get", {"list": []}, "0"]] });
    let none = String::from_utf8(http(200, none.to_string().as_bytes())).unwrap();
    f.instead.insert("Email/get", none);
    assert_eq!(run(f, UP).read(true).0, "bad");
}

/// The server drops such an entry when it comes to it: its letter is done with.
#[test]
fn a_queue_entry_without_a_letter_is_counted_and_not_bad() {
    let mut f = mailbox();
    let none = json!({ "methodResponses": [["x:QueuedMessage/get", {"list": []}, "0"]] });
    let none = String::from_utf8(http(200, none.to_string().as_bytes())).unwrap();
    f.instead.insert("x:QueuedMessage/get", none);
    let looked = run(f, UP).server.read_all(true).ok().unwrap();
    let want = Looked {
        every: true,
        unheld: 1,
    };
    assert_eq!(looked, want);
}

#[test]
fn a_good_copys_words_say_what_was_looked_at() {
    let mut looked = run(mailbox(), UP).server.read_all(false).ok().unwrap();
    let some = "mail opened and listed, some of the letters read";
    let whole = looked.told(&Log::Whole);
    assert_eq!(
        (whole.what.as_str(), whole.newest_may_be_missing),
        (some, false)
    );
    looked.every = true;
    looked.unheld = 2;
    let cut = looked.told(&Log::Cut(70));
    assert!(cut.newest_may_be_missing);
    assert_eq!(
        cut.what,
        "mail opened and listed, each of the letters read; 2 queue entries have no letter; \
         the newest changes may be missing, amount unknown"
    );
}

/// A tenant's files are never programs or devices here, and the copy itself is only below.
#[test]
fn the_mailbox_is_mounted_as_data_over_the_copy() {
    let (flags, over) = overlay(Path::new("/s/disk/v"), Path::new("/s"));
    for f in [libc::MS_NODEV, libc::MS_NOSUID, libc::MS_NOEXEC] {
        assert_eq!(flags & f, f);
    }
    assert_eq!(
        over,
        "lowerdir=/s/disk/v,upperdir=/s/mail-upper,workdir=/s/mail-work"
    );
}

#[test]
fn a_table_the_list_has_as_live_must_be_there() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("sst")).unwrap();
    std::fs::write(at("wal.log"), b"RHYPWAL\x01").unwrap();
    std::fs::write(at("LOCK"), b"").unwrap();
    let list = "rhypedb sst manifest 1\nstamp none\nlive 00000001.sst\nlive 00000002.sst\n\
                obsolete 00000003.sst 1 2 9f3a01c2\n";
    let sum = crc32fast::hash(list.as_bytes());
    std::fs::write(at("sst/MANIFEST"), format!("{list}crc32 {sum:08x}\n")).unwrap();
    std::fs::write(at("sst/00000001.sst"), b"").unwrap();
    let lost = |r| matches!(r, Err(Stop::Bad(why)) if why.contains("table"));
    assert!(lost(judge_log(dir.path())));
    std::fs::create_dir(at("sst/00000002.sst")).unwrap();
    assert!(lost(judge_log(dir.path())), "not a file");
    std::fs::remove_dir(at("sst/00000002.sst")).unwrap();
    std::fs::write(at("sst/00000002.sst"), b"").unwrap();
    assert!(matches!(judge_log(dir.path()), Ok(Log::Whole)));

    // A whole list of a later kind isn't damage, and nothing is known of its tables.
    let later = list.replace("manifest 1", "manifest 2");
    let sum = crc32fast::hash(later.as_bytes());
    std::fs::write(at("sst/MANIFEST"), format!("{later}crc32 {sum:08x}\n")).unwrap();
    let said = judge_log(dir.path());
    assert!(matches!(said, Err(Stop::CouldNotTell(why)) if why.contains("list of tables")));
}

#[test]
fn only_a_file_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sst")).unwrap();
    std::fs::write(dir.path().join("sst/MANIFEST"), b"").unwrap();
    let log = dir.path().join("wal.log");
    // An empty one, as a pipe reads, would be a store just being made.
    let refused = |r| matches!(r, Err(Stop::CouldNotTell(why)) if why.contains("log"));
    let made = Command::new("mkfifo").arg(&log).status().unwrap();
    assert!(made.success());
    assert!(refused(judge_log(dir.path())));
    std::fs::remove_file(&log).unwrap();
    std::fs::write(dir.path().join("elsewhere"), b"RHYPWAL\x01").unwrap();
    std::os::unix::fs::symlink("elsewhere", &log).unwrap();
    assert!(refused(judge_log(dir.path())));
}

#[test]
fn only_the_end_of_the_servers_log_is_read() {
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        f.path(),
        [b"early".as_slice(), &vec![b'x'; 70 << 10], b"late"].concat(),
    )
    .unwrap();
    assert!(says(f.path(), &["late"]) && !says(f.path(), &["early"]));
}

/// How a server that never answers ends.
fn ends(how: &str) -> (&'static str, String) {
    let mut r = run(Fake::default(), how);
    r.server.at = ([127, 0, 0, 1], 1).into();
    let said = why(r.server.judge(true).map(drop));
    drop(r.dir);
    said
}

#[test]
fn only_a_server_that_found_damage_makes_a_copy_bad() {
    let refused = "echo Failed to open database: SST corrupted: secret";
    let (verdict, why) = ends(&format!("{refused}; exit 1"));
    assert!(verdict == "bad" && !why.contains("secret"), "{why}");
    for how in [
        "echo Unsupported database schema version; exit 1".into(),
        "echo No CA certificates were loaded; exit 101".into(),
        format!("{refused}; exit 101"),
        format!("{refused}; exit 0"),
        format!("{refused}; kill -9 $$"),
        format!("{refused}: '(os error 28)'; exit 1"),
        format!("{refused}: unsupported version: 9; exit 1"),
    ] {
        assert_eq!(ends(&how).0, "could not tell", "{how}");
    }
}

#[test]
fn a_server_that_dies_while_it_answers_says_nothing_of_the_copy() {
    let mut f = mailbox();
    let hash = f.letters[&Some("b")][0];
    f.bodies.remove(&hash);
    let mut r = run(f, "echo SST corrupted; sleep 1; exit 1");
    assert_eq!(why(r.server.judge(true).map(drop)).0, "could not tell");
}

#[test]
fn some_of_many_are_kept_the_late_ones_too() {
    let (mut seen, mut kept) = (0, Vec::new());
    for n in 0..SOME as u32 * 4 {
        let mut h = [0; 32];
        h[..4].copy_from_slice(&n.to_le_bytes());
        keep(&mut seen, &mut kept, h).unwrap();
    }
    assert_eq!(kept.len(), SOME);
    let late = |h: &&Hash| u32::from_le_bytes(h[..4].try_into().unwrap()) >= SOME as u32 * 2;
    assert!(kept.iter().filter(late).count() > SOME / 4);
}

#[test]
fn names_are_the_servers() {
    // As a server of the layer had them, for one letter.
    let id = "caxgnagrajogmdouc0cwreszx2vsl9jb0ung1hbq01pms9h2gdjboaqaae";
    let hash = hash_of(id).unwrap();
    assert_eq!(
        base32(&hash),
        "fztibuiclrta9vaxivujewn3fms17ipndjxrymhpt9ewz3bq7ilq"
    );
    assert_eq!(hash_of(&blob_id(&hash)), Some(hash));
    for bad in ["", "ca", "CAXG", "caxgnagr!"] {
        assert_eq!(hash_of(bad), None, "{bad}");
    }
}

#[test]
fn the_log_is_judged_beside_the_stores_files() {
    let dir = tempfile::tempdir().unwrap();
    let judged = || judge_log(dir.path());
    let is_bad = |r| matches!(r, Err(Stop::Bad(_)));
    assert!(matches!(judged(), Err(Stop::CouldNotTell(_))), "no store");
    let put = |name: &str, b: &[u8]| std::fs::write(dir.path().join(name), b).unwrap();
    std::fs::create_dir(dir.path().join("sst")).unwrap();
    put("wal.log", b"RHYPWAL\x01");
    assert!(is_bad(judged()), "no list of tables");
    put("sst/MANIFEST", b"");
    assert!(matches!(judged(), Ok(Log::Whole)));
    std::fs::remove_file(dir.path().join("wal.log")).unwrap();
    assert!(matches!(judged(), Err(Stop::CouldNotTell(_))), "new");
    put("sst/00000001.sst", b"");
    assert!(is_bad(judged()), "no log");
}
