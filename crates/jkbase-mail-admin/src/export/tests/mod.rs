//! Exports from a server that behaves, one whose mailbox changes meanwhile, and one that is hostile.
//! Time is paused in all of them, so waiting costs none and nothing depends on speed.

mod dav;
mod dav_server;
mod hostile;
mod server;

use super::*;
use serde_json::json;
use server::*;
use std::sync::atomic::Ordering;

const HOUR: Duration = Duration::from_secs(3600);
const LIMITS: Limits = Limits {
    letters: 5000,
    bytes: 100 << 20,
    time: HOUR,
};

/// What came, and where it fails, if it does.
#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    full_at: Option<usize>,
}

impl Sink for Kept {
    async fn put(&mut self, piece: Bytes) -> anyhow::Result<()> {
        let full = |at| self.bytes.len() + piece.len() > at;
        anyhow::ensure!(!self.full_at.is_some_and(full), "full");
        self.bytes.extend(&piece);
        Ok(())
    }
}

/// The files as a tar program finds them, in order.
fn files(tar: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in tar::Archive::new(tar).entries().unwrap() {
        let Ok(mut entry) = entry else { break };
        let path = entry.path().unwrap().to_str().unwrap().to_string();
        let mut bytes = Vec::new();
        if std::io::Read::read_to_end(&mut entry, &mut bytes).is_err() {
            break;
        }
        out.push((path, bytes));
    }
    out
}

fn parsed(files: &[(String, Vec<u8>)], path: &str) -> Value {
    let found = files.iter().find(|(p, _)| p == path);
    serde_json::from_slice(&found.expect(path).1).unwrap()
}

/// The letters' texts in the archive, sorted.
fn texts(files: &[(String, Vec<u8>)]) -> Vec<Vec<u8>> {
    let letters = files.iter().filter(|(path, _)| path.starts_with("mail/"));
    let mut out: Vec<_> = letters.map(|(_, text)| text.clone()).collect();
    out.sort();
    out
}

async fn try_with(vm: &'static Vm, limits: Limits) -> (Result<Counts, ExportError>, Vec<u8>) {
    // On a task of its own, as the server will.
    let run = tokio::spawn(async move {
        let mut kept = Kept::default();
        let done = export(&vm.reader(), limits, &mut kept).await;
        (done, kept.bytes)
    });
    let (done, bytes) = run.await.unwrap();
    let whole = files(&bytes)
        .iter()
        .any(|(path, _)| path == "complete.json");
    assert_eq!(whole, done.is_ok(), "{done:?}");
    closed(vm).await;
    (done, bytes)
}

/// Every connection ends.
async fn closed(vm: &Vm) {
    let all = async {
        while vm.open.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let all = tokio::time::timeout(Duration::from_secs(60), all);
    all.await.expect("a connection stays open");
}

/// An export that ends well, with every letter the mailbox has at the end.
async fn whole(vm: &'static Vm) -> (Counts, Vec<(String, Vec<u8>)>) {
    let (done, bytes) = try_with(vm, LIMITS).await;
    let (counts, files) = (done.unwrap(), files(&bytes));
    let there = texts(&files);
    assert_eq!(there.len() as u64, counts.letters);
    for letter in &vm.mailbox.lock().unwrap().letters {
        assert!(there.contains(&letter.text), "{} is missing", letter.id);
    }
    (counts, files)
}

#[tokio::test(start_paused = true)]
async fn all_of_a_mailbox_is_in_the_archive() {
    let mut mailbox = Mailbox::of(120);
    mailbox.folders = vec![
        ("in", "Inbox".into(), None),
        ("p", "../Prøjects/".into(), None),
        ("sub", "x\n\"quoted\"".into(), Some("p")),
        ("empty", "Inbox".into(), Some("nobody")),
    ];
    let sizes = [0, 1, 511, 512, 513, 200_000];
    for (letter, size) in mailbox.letters.iter_mut().zip(sizes) {
        letter.text = (0..size).map(|n| (n % 251) as u8).collect();
    }
    mailbox.letters[7].folders = vec!["sub", "in"];
    mailbox.letters[8].folders = vec!["sub"];
    mailbox.letters[9].folders = vec![];
    let vm = Vm::plain(mailbox.clone());
    let (counts, files) = whole(vm).await;
    let bytes: usize = mailbox.letters.iter().map(|l| l.text.len()).sum();
    let expected = Counts {
        letters: 120,
        letter_bytes: bytes as u64,
        folders: 4,
        ..Counts::default()
    };
    assert_eq!(counts, expected);

    // Each letter once, byte for byte, at the place its entry names.
    let entries: Vec<Value> = (1..=3)
        .flat_map(|n| {
            let list = parsed(&files, &format!("flags/{n:06}.json"));
            list.as_array().unwrap().clone()
        })
        .collect();
    assert_eq!(entries.len(), 120);
    for (entry, letter) in entries.iter().zip(&mailbox.letters) {
        let path = entry["file"].as_str().unwrap();
        let file = files.iter().find(|(p, _)| p == path).unwrap();
        assert!(file.1 == letter.text, "{path}");
        assert_eq!(entry["keywords"], json!(["$seen"]));
        assert_eq!(entry["receivedAt"], "2026-12-26T10:00:00Z");
        assert_eq!(entry["size"], letter.text.len());
    }
    assert_eq!(entries[0]["file"], "mail/0001-Inbox/000000001.eml");
    assert_eq!(entries[7]["file"], "mail/0001-Inbox/000000008.eml");
    assert_eq!(entries[7]["folders"], json!([1, 3]));
    assert_eq!(entries[8]["file"], "mail/0003-x__quoted_/000000009.eml");
    assert_eq!(entries[9]["file"], "mail/0000/000000010.eml");

    let folders = parsed(&files, "folders.json");
    let folder = |n: usize, dir: &str, name: &str, parent: Option<usize>, role: Option<&str>| json!({"folder": n, "directory": dir, "name": name, "parent": parent, "role": role});
    let expected = json!([
        folder(1, "0001-Inbox", "Inbox", None, Some("inbox")),
        folder(2, "0002-_Pr_jects_", "../Prøjects/", None, None),
        folder(3, "0003-x__quoted_", "x\n\"quoted\"", Some(2), None),
        folder(4, "0004-Inbox", "Inbox", None, None),
    ]);
    assert_eq!(folders, expected);
    let (last, _) = files.last().unwrap();
    assert_eq!(last, "complete.json");
    let complete = json!({"format": 1, "letters": 120, "letterBytes": bytes, "folders": 4,
        "calendars": 0, "events": 0, "addressBooks": 0, "contacts": 0});
    assert_eq!(parsed(&files, last), complete);

    // Again, and it is the same.
    assert_eq!(whole(vm).await.1, files);
}

#[tokio::test(start_paused = true)]
async fn an_empty_mailbox_has_a_whole_archive() {
    for mailbox in [Mailbox::default(), Mailbox::of(0)] {
        let folders = mailbox.folders.len() as u64;
        let (counts, files) = whole(Vm::plain(mailbox)).await;
        assert_eq!((counts.letters, counts.folders), (0, folders));
        let paths: Vec<_> = files.iter().map(|(p, _)| p.as_str()).collect();
        let all = ["calendars.json", "contacts.json", "folders.json"];
        assert_eq!(paths, [&all[..], &["complete.json"]].concat());
    }
}

/// On a page's edge, and one more: nothing twice, nothing left out.
#[tokio::test(start_paused = true)]
async fn pages_join_without_a_gap() {
    for letters in [PAGE - 1, PAGE, PAGE + 1, 2 * PAGE] {
        let vm = Vm::plain(Mailbox::of(letters));
        assert_eq!(whole(vm).await.0.letters, letters as u64);
        assert_eq!(vm.times("download"), letters);
    }
}

/// `change` happens to a mailbox of three pages before the `at`th request of this name, once.
fn changes(
    method: &'static str,
    at: usize,
    change: impl Fn(&mut Mailbox) + Send + 'static,
) -> &'static Vm {
    let mut calls = 0;
    Vm::new(Mailbox::of(2 * PAGE + 7), move |asked, _, mailbox| {
        if asked == method {
            calls += 1;
            if calls == at {
                change(mailbox);
            }
        }
        None
    })
}

#[tokio::test(start_paused = true)]
async fn what_changes_meanwhile_makes_nothing_be_left_out() {
    let all = 2 * PAGE as u64 + 7;
    // The letter the next page is counted from goes: listed anew, and nothing read twice.
    let last = format!("e{}", PAGE - 1);
    let vm = changes("Email/query", 2, move |m| m.lose(&last));
    assert_eq!(whole(vm).await.0.letters, all);
    assert_eq!(vm.times("download") as u64, all);
    // Letters before it go, which would move the next ones up.
    let vm = changes("Email/query", 2, |m| drop(m.letters.drain(..100)));
    assert_eq!(whole(vm).await.0.letters, all);
    // One goes after it was listed, and after it was looked at.
    let vm = changes("Email/get", 1, |m| m.lose("e3"));
    assert_eq!(whole(vm).await.0.letters, all - 1);
    let vm = changes("download", 1, |m| m.lose("e3"));
    assert_eq!(whole(vm).await.0.letters, all - 1);
    // One gets another id between the two: it is still there, so it must be in the archive.
    let vm = changes("Email/get", 1, |m| m.letters[3].id = "renamed".into());
    assert_eq!(whole(vm).await.0.letters, all);
    // One is moved to a folder that is new.
    let vm = changes("Email/get", 2, |m| {
        m.folders.push(("new", "New".into(), None));
        m.letters[60].folders = vec!["new"];
    });
    let (counts, files) = whole(vm).await;
    assert_eq!((counts.letters, counts.folders), (all, 2));
    let moved = files.iter().find(|(p, _)| p.starts_with("mail/0002-New/"));
    assert_eq!(moved.unwrap().1, b"Subject: letter 60\r\n\r\n");
}

/// A letter that is listed each time and never comes: no archive, whichever way it is kept back.
#[tokio::test(start_paused = true)]
async fn a_letter_that_cant_be_read_is_not_left_out_silently() {
    for how in ["not in the answer", "no blob", "in no known folder"] {
        let vm = Vm::new(Mailbox::of(10), move |method, arguments, mailbox| {
            match (how, method) {
                ("not in the answer", "Email/get") => {
                    let mut rest = mailbox.clone();
                    rest.lose("e4");
                    let known = rest.letters.iter().map(|l| {
                        json!({"id": l.id, "blobId": l.blob, "size": l.text.len(),
                            "mailboxIds": {"in": true}, "receivedAt": ""})
                    });
                    let asked = arguments["ids"].as_array().unwrap();
                    let known = known.filter(|l| asked.contains(&l["id"]));
                    Some(Reply::Said(json!({"list": known.collect::<Vec<_>>()})))
                }
                ("no blob", "download") if arguments == "blob4" => Some(status(404)),
                ("in no known folder", _) => {
                    mailbox.letters[4].folders = vec!["unknown"];
                    None
                }
                _ => None,
            }
        });
        let (done, bytes) = try_with(vm, LIMITS).await;
        assert!(matches!(done, Err(ExportError::Unsettled(1))), "{done:?}");
        assert_eq!(texts(&files(&bytes)).len(), 9, "{how}");
        assert_eq!(vm.times("Mailbox/query"), 2 * LISTINGS as usize, "{how}");
    }
}

/// It says so while others read large letters, and then there is memory again: or never.
#[tokio::test(start_paused = true)]
async fn a_server_without_memory_for_now_is_asked_again() {
    for method in ["download", "GET", "PROPFIND", "REPORT"] {
        let with_events = || Mailbox {
            calendars: vec![dav_server::Group::of("one", 1)],
            ..Mailbox::of(2)
        };
        let mut busy = 3;
        let vm = Vm::new(with_events(), move |asked, _, _| {
            let now = asked == method && busy > 0;
            busy -= u8::from(now);
            now.then(|| status(503))
        });
        let (counts, files) = whole(vm).await;
        assert_eq!((counts.letters, counts.events), (2, 1), "{method}");
        assert_eq!(texts(&files).len(), 2, "{method}");

        let vm = Vm::new(with_events(), move |asked, _, _| {
            (asked == method).then(|| status(503))
        });
        let begun = tokio::time::Instant::now();
        let (done, _) = try_with(vm, LIMITS).await;
        let why = format!("{:?}", done.unwrap_err());
        assert!(why.contains("HTTP 503"), "{method}: {why}");
        assert!(begun.elapsed() < 2 * BUSY_MOST, "{method}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_archive_over_its_limits_or_that_cant_be_put_away_ends() {
    let vm = Vm::plain(Mailbox::of(20));
    let (_, all) = try_with(vm, LIMITS).await;
    for bytes in [all.len() as u64, all.len() as u64 - 1, 700, 0] {
        let (done, got) = try_with(vm, Limits { bytes, ..LIMITS }).await;
        assert_eq!(done.is_ok(), bytes == all.len() as u64, "{bytes}: {done:?}");
        assert!(got.len() as u64 <= bytes);
    }
    for letters in [20, 19] {
        let (done, _) = try_with(vm, Limits { letters, ..LIMITS }).await;
        assert_eq!(done.is_ok(), letters == 20, "{done:?}");
    }
    for full_at in [0, 1000, all.len() - 1] {
        let mut kept = Kept {
            full_at: Some(full_at),
            ..Kept::default()
        };
        let done = export(&vm.reader(), LIMITS, &mut kept).await;
        assert!(matches!(done, Err(ExportError::Sink(_))), "{done:?}");
        let looks_whole = files(&kept.bytes).iter().any(|(p, _)| p == "complete.json");
        assert!(!looks_whole, "{full_at}");
        closed(vm).await;
    }
}

/// Dropped in the middle of a letter, of a call, and while the sink takes its time.
#[tokio::test(start_paused = true)]
async fn dropped_it_leaves_nothing_running() {
    struct Slow;
    impl Sink for Slow {
        async fn put(&mut self, _: Bytes) -> anyhow::Result<()> {
            std::future::pending().await
        }
    }
    for hangs in ["Mailbox/query", "download", "PROPFIND", "the sink"] {
        let vm = Vm::new(Mailbox::of(3), move |method, _, _| match method {
            "download" if method == hangs => Some(Reply::Hang([head(21), b"Sub".into()].concat())),
            _ if method == hangs => Some(Reply::Hang(Vec::new())),
            _ => None,
        });
        let reader = vm.reader();
        let short = Duration::from_secs(5);
        let gone = match hangs {
            "the sink" => tokio::time::timeout(short, export(&reader, LIMITS, &mut Slow)).await,
            _ => {
                let mut kept = Kept::default();
                tokio::time::timeout(short, export(&reader, LIMITS, &mut kept)).await
            }
        };
        assert!(gone.is_err(), "{hangs}");
        let asked = vm.asked.lock().unwrap().len();
        closed(vm).await;
        tokio::time::sleep(HOUR).await;
        assert_eq!(vm.asked.lock().unwrap().len(), asked, "{hangs}");
    }
}

/// Not even a connection whose other end reads nothing, so that the request is never all sent:
/// whether it says nothing either, or answers too early.
#[tokio::test(start_paused = true)]
async fn an_other_end_that_never_reads_keeps_no_connection() {
    struct Deaf(
        tokio::sync::mpsc::UnboundedSender<tokio::io::DuplexStream>,
        Vec<u8>,
    );
    impl Dial for Deaf {
        type Stream = tokio::io::DuplexStream;
        async fn dial(&self) -> anyhow::Result<Self::Stream> {
            let (ours, mut theirs) = tokio::io::duplex(64);
            tokio::io::AsyncWriteExt::write_all(&mut theirs, &self.1).await?;
            self.0.send(theirs)?;
            Ok(ours)
        }
    }
    for says in [Vec::new(), head(0), head(1 << 20)] {
        let (tell, mut other_ends) = tokio::sync::mpsc::unbounded_channel();
        let password = NewPassword::for_test("export-password-1");
        let deaf = Deaf(tell, says);
        let reader = Reader::new(deaf, "alice@example.com", ACCOUNT, &password);
        let mut kept = Kept::default();
        let short = Duration::from_secs(5);
        let done = tokio::time::timeout(short, export(&reader, LIMITS, &mut kept)).await;
        assert!(!matches!(done, Ok(Ok(_))));
        let mut other_end = other_ends.recv().await.unwrap();
        tokio::time::sleep(short).await;
        let said = tokio::io::AsyncWriteExt::write(&mut other_end, b"x").await;
        assert!(said.is_err(), "it is still open");
    }
}
