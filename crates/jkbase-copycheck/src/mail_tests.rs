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
    /// The second account's; a directory comes after them.
    files: Vec<Hash>,
    bodies: HashMap<Hash, Vec<u8>>,
    /// Instead of the answer to this method, or to a download.
    instead: HashMap<&'static str, String>,
    read: Vec<String>,
    /// Filter scripts, of each account.
    scripts: Vec<Hash>,
    /// What of [`DECODED`] was given out, and of [`AT_ONCE`].
    listed: Vec<String>,
    /// How many things it gives at once.
    most: usize,
    /// These it doesn't give even alone.
    large: Vec<(&'static str, &'static str)>,
    refuses: Refuses,
    log: PathBuf,
    /// How many questions it was asked.
    asked: usize,
}

#[derive(Clone, Copy, Debug, Default)]
enum Refuses {
    /// With a line of its log.
    #[default]
    NoMemory,
    TooMany,
    /// It answers with more than is read here, and says beforehand how much, or doesn't.
    TooLong,
    TooLongUnsaid,
    /// Its own fault, of which it says no more.
    Fault,
}

/// What is read of an answer here.
const MOST: usize = 1 << 20;

impl Refuses {
    fn say(self, log: &Path) -> Vec<u8> {
        let error = |kind| answered("error", json!({ "type": kind })).into_bytes();
        match self {
            Refuses::NoMemory => {
                let mut f = File::options().append(true).open(log).unwrap();
                writeln!(f, "WARN Memory budget exceeded (limit.memory-budget)").unwrap();
                error("serverUnavailable")
            }
            Refuses::TooMany => error("requestTooLarge"),
            Refuses::TooLong => http(200, &vec![b' '; MOST + 1]),
            Refuses::TooLongUnsaid => {
                [&b"HTTP/1.0 200 OK\r\n\r\n"[..], &vec![b' '; MOST + 1]].concat()
            }
            Refuses::Fault => error("serverUnavailable"),
        }
    }
}

fn sum(b: &[u8]) -> Hash {
    *blake3::hash(b).as_bytes()
}

fn mailbox() -> Fake {
    let mut f = Fake {
        most: 500,
        ..Fake::default()
    };
    let script = b"keep;".to_vec();
    f.scripts.push(sum(&script));
    f.bodies.insert(sum(&script), script);
    for (of, n) in [(Some("b"), 5), (Some("c"), 1), (None, 1)] {
        for i in 0..n {
            let body = format!("letter {i} of {of:?}").into_bytes();
            f.letters.entry(of).or_default().push(sum(&body));
            f.bodies.insert(sum(&body), body);
        }
    }
    for i in 0..3 {
        let body = format!("file {i}").into_bytes();
        f.files.push(sum(&body));
        f.bodies.insert(sum(&body), body);
    }
    f
}

/// An answer to a call that isn't `method`'s own.
fn answered(method: &str, said: Value) -> String {
    let v = json!({ "methodResponses": [[method, said, "0"]] });
    String::from_utf8(http(200, v.to_string().as_bytes())).unwrap()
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
        self.asked += 1;
        if let Some(ids) = args["ids"].as_array() {
            let large = |id: &Value| self.large.iter().any(|l| l.0 == method && l.1 == id);
            if ids.len() > self.most || ids.iter().any(large) {
                return self.refuses.say(&self.log);
            }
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
            "FileNode/query" if account == Some("c") => {
                json!({ "ids": page((0..=self.files.len()).map(|i| i.to_string()).collect()) })
            }
            "FileNode/query" => json!({ "ids": [] }),
            "FileNode/get" => {
                let ids = args["ids"].as_array().unwrap().iter();
                let list = ids.map(|id| {
                    let n: usize = id.as_str().unwrap().parse().unwrap();
                    match self.files.get(n) {
                        Some(h) => json!({ "id": id, "@type": "File", "blobId": blob_id(h) }),
                        None => json!({ "id": id, "@type": "Directory", "blobId": null }),
                    }
                });
                json!({ "list": list.collect::<Vec<_>>() })
            }
            "SieveScript/query" => json!({ "ids": page(vec!["0".into()]) }),
            "SieveScript/get" => {
                json!({ "list": [{ "id": "0", "blobId": blob_id(&self.scripts[0]) }] })
            }
            "Identity/get" | "VacationResponse/get" => {
                assert!(args["ids"].is_null(), "{args}");
                self.listed.push(format!("{}{method}", account.unwrap()));
                json!({ "list": [] })
            }
            _ => {
                let (kind, what) = method.split_once('/').unwrap();
                let asked = DECODED.iter().find(|(k, ..)| *k == kind);
                let asked = asked.unwrap_or_else(|| panic!("{method}")).1;
                match what {
                    "query" => json!({ "ids": page(vec!["0".into(), "1".into(), "2".into()]) }),
                    _ if args["properties"] != json!([asked]) => panic!("{args}"),
                    _ => {
                        let ids = args["ids"].as_array().unwrap();
                        let of = account.unwrap();
                        self.listed
                            .extend(ids.iter().map(|id| format!("{of}{kind}{id}")));
                        json!({ "list": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>() })
                    }
                }
            }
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
    let log_of = log.clone();
    let fake = Arc::new(Mutex::new(Fake {
        log: log_of,
        ..fake
    }));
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
        most_said: MOST as u64,
        refusals: Cell::new(0),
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
        // Every one of each kind, in both accounts, once.
        let listed: HashSet<_> = fake.listed.iter().collect();
        assert_eq!((listed.len(), fake.listed.len()), (34, 34));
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
    for method in [
        "Email/query",
        "Email/get",
        "x:QueuedMessage/query",
        "CalendarEvent/query",
        "CalendarEvent/get",
        "ContactCard/get",
        "FileNode/query",
    ] {
        let mut f = mailbox();
        f.instead.insert(method, error.clone());
        let mut r = run(f, UP);
        assert_eq!(r.read(true).0, "could not tell", "{method}");
        std::fs::write(&r.server.log, "reason = \"SST corrupted: secret\"").unwrap();
        let (verdict, why) = r.read(true);
        assert!(verdict == "bad" && !why.contains("secret"), "{why}");
        for said in NOT_DECODED {
            std::fs::write(&r.server.log, format!("ERROR ({said}) secret")).unwrap();
            let (verdict, why) = r.read(true);
            assert!(verdict == "bad" && !why.contains("secret"), "{why}");
            let newer = format!("ERROR ({said}) unknown compression dictionary 9");
            std::fs::write(&r.server.log, newer).unwrap();
            assert_eq!(r.read(true).0, "could not tell", "{method}");
        }
    }
}

#[test]
fn a_calendar_entry_contact_or_file_listed_and_not_held_is_bad() {
    for method in ["CalendarEvent/get", "ContactCard/get", "FileNode/get"] {
        let mut f = mailbox();
        let none = answered(method, json!({ "list": [] }));
        f.instead.insert(method, none);
        assert_eq!(run(f, UP).read(true).0, "bad", "{method}");
    }
}

#[test]
fn a_files_body_is_read_as_a_letters() {
    let mut f = mailbox();
    f.bodies.insert(f.files[2], b"file 3".to_vec());
    assert_eq!(run(f, UP).read(true).0, "bad");
    // One that says it is a file has a body.
    let mut f = mailbox();
    let bare = json!({ "list": [{ "id": "0", "@type": "File", "blobId": null }] });
    f.instead
        .insert("FileNode/get", answered("FileNode/get", bare));
    assert_eq!(run(f, UP).read(true).0, "could not tell");
}

/// The server's log may have it later than the answer.
#[test]
fn damage_the_log_has_a_little_late_is_bad() {
    let mut f = mailbox();
    (f.most, f.refuses) = (0, Refuses::Fault);
    let mut r = run(f, "sleep 0.3; echo SST corrupted; exec sleep 600");
    assert_eq!(r.read(true).0, "bad");
}

/// No checksum was wrong, or there is none: it may be of another version.
#[test]
fn what_the_server_cannot_open_is_not_told_with_words_for_it() {
    let mut f = mailbox();
    (f.most, f.refuses) = (0, Refuses::Fault);
    let mut r = run(
        f,
        "echo 'ERROR (store.deserialize-error) secret'; exec sleep 600",
    );
    let (verdict, why) = r.read(true);
    assert_eq!(verdict, "could not tell");
    assert!(why.contains("version") && !why.contains("secret"), "{why}");
}

#[test]
fn a_filter_scripts_body_is_read_as_a_letters() {
    let mut f = mailbox();
    f.bodies.insert(f.scripts[0], b"discard;".to_vec());
    assert_eq!(run(f, UP).read(true).0, "bad");
}

#[test]
fn what_an_account_has_at_once_is_asked_for() {
    for method in ["Identity/get", "VacationResponse/get"] {
        let mut f = mailbox();
        let failed = answered("error", json!({ "type": "serverUnavailable" }));
        f.instead.insert(method, failed);
        let mut r = run(f, "echo '(store.data-corruption)'; exec sleep 600");
        assert_eq!(r.read(true).0, "bad", "{method}");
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
        too_large: 0,
    };
    assert_eq!(looked, want);
}

#[test]
fn a_good_copys_words_say_what_was_looked_at() {
    let mut looked = run(mailbox(), UP).server.read_all(false).ok().unwrap();
    let some = "the whole store read; mail, calendars, contacts and files listed, \
                some of the letters, files and filter scripts read";
    let whole = looked.told(&Log::Whole, WholeRead::made_up());
    assert_eq!(
        (
            whole.what.as_str(),
            whole.newest_may_be_missing,
            whole.whole_store
        ),
        (some, false, true)
    );
    looked.every = true;
    looked.unheld = 2;
    let cut = looked.told(&Log::Cut(70), WholeRead::made_up());
    assert!(cut.newest_may_be_missing && cut.whole_store);
    assert_eq!(
        cut.what,
        "the whole store read; mail, calendars, contacts and files listed, \
         each of the letters, files and filter scripts read; 2 queue entries have no letter; \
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

#[path = "mail_list_tests.rs"]
mod list;
