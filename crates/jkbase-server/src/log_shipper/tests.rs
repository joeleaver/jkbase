use super::*;
use crate::agent_client::tests::{assert_host_shaped, recording_agent};
use jkbase_common::logs::{
    EGRESS_STREAM, EgressEvent, LOGS_ANSWER_MAX, LogLine, LogsResponse, Verdict,
};
use std::sync::Mutex as Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Short, and still long beside what a question takes here.
const TEST_PACE: Duration = Duration::from_millis(300);

fn line(seq: u64, text: &str) -> LogLine {
    LogLine {
        server: "web".into(),
        stream: "stdout".into(),
        line: text.into(),
        timestamp: 0,
        seq,
    }
}

/// How a stand-in agent treats the host. The lines are what it has, with `seq` from 1.
#[derive(Clone, Copy, PartialEq)]
enum Agent {
    /// Answers at once, and knows no waiting.
    Old,
    /// Says that it waits, and does, without an end.
    Waits,
    Silent,
    Dribbles,
    /// As [`Agent::Old`], but fails if a line up to this `seq` is in the answer: too much to write out.
    Chokes(u64),
}

#[derive(Default)]
struct Seen {
    /// When each question came, and its first line.
    asked: Vec<(Instant, String)>,
    /// Waiting questions the host has hung up on.
    ended: usize,
}

struct Host {
    dir: tempfile::TempDir,
    logs: LogStore,
    shipper: Arc<LogShipper>,
    platform: Arc<Mutex<PlatformState>>,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = jkbase_control::store::Store::open(&dir.path().join("s.redb")).unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        Self {
            shipper: LogShipper::paced(logs.clone(), dir.path().join("cursors.json"), TEST_PACE),
            platform: Arc::new(Mutex::new(PlatformState::for_test(dir.path(), store))),
            logs,
            dir,
        }
    }

    /// A running VM `id` whose agent has `lines`.
    async fn vm(&self, id: &str, agent: Agent, lines: &Arc<Shared<Vec<LogLine>>>) -> VmSeen {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = VmSeen::default();
        let (rec, lines) = (seen.clone(), lines.clone());
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(answer(agent, sock, rec.clone(), lines.clone()));
            }
        });
        let mut plat = self.platform.lock().await;
        let slot = |n: u8| (format!("tap{n}"), addr.clone(), String::new());
        plat.store.allocate_vm(id, "", &slot).unwrap();
        plat.vm_states.insert(id.into(), VmLifecycle::Running);
        plat.vm_incarnations.commit(id);
        seen
    }

    fn stored(&self, id: &str) -> Vec<String> {
        let lines = self.logs.read(id, 100_000, None, None).unwrap();
        lines.into_iter().map(|l| l.line).collect()
    }
}

type VmSeen = Arc<Shared<Seen>>;

async fn answer(
    agent: Agent,
    mut sock: tokio::net::TcpStream,
    seen: VmSeen,
    lines: Arc<Shared<Vec<LogLine>>>,
) {
    let mut buf = [0u8; 4096];
    let n = sock.read(&mut buf).await.unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let first = head.lines().next().unwrap_or_default().to_string();
    let since = first.split("since=").nth(1).unwrap_or_default();
    let digits = since.split(|c: char| !c.is_ascii_digit()).next();
    let since: u64 = digits.unwrap().parse().unwrap();
    let waits = first.contains("&wait=");
    seen.lock().unwrap().asked.push((Instant::now(), first));
    if agent == Agent::Silent || (agent == Agent::Waits && waits) {
        while sock.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        seen.lock().unwrap().ended += 1;
        return;
    }
    let mut lines = lines.lock().unwrap().clone();
    lines.retain(|l| l.seq > since);
    if matches!(agent, Agent::Chokes(last) if lines.iter().any(|l| l.seq <= last)) {
        return;
    }
    let body = serde_json::to_vec(&LogsResponse {
        boot_id: "b".into(),
        lines,
        waits: agent == Agent::Waits,
    });
    let body = body.unwrap();
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
    let _ = sock.write_all(head.as_bytes()).await;
    if agent == Agent::Dribbles {
        for byte in body {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if sock.write_all(&[byte]).await.is_err() {
                return;
            }
        }
        return;
    }
    let _ = sock.write_all(&body).await;
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < limit, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn a_vm_that_is_gone_or_doesnt_run_has_no_address_to_ask() {
    let dir = tempfile::tempdir().unwrap();
    let store = jkbase_control::store::Store::open(&dir.path().join("s.redb")).unwrap();
    let slot = |n: u8| (format!("tap{n}"), format!("172.16.0.{n}"), String::new());
    let ip = store.allocate_vm("p", "", &slot).unwrap().0.ip;
    let mut plat = PlatformState::for_test(dir.path(), store.clone());
    let vm = plat.vm_incarnations.commit("p");
    assert_eq!(running_ip(&plat, "p", vm), None);
    plat.vm_states.insert("p".into(), VmLifecycle::Running);
    assert_eq!(running_ip(&plat, "p", vm), Some(ip));
    let next = plat.vm_incarnations.commit("p");
    assert_eq!(running_ip(&plat, "p", vm), None, "another VM of the app");
    store.remove_vm_allocation("p").unwrap();
    assert_eq!(running_ip(&plat, "p", next), None);
}

#[tokio::test]
async fn the_shipper_pulls_logs_from_the_agent_directly_unstamped() {
    let (addr, seen) = recording_agent().await;
    let cursor = Cursor {
        boot_id: "b".into(),
        seq: 42,
    };
    assert_eq!(
        ask(&addr, Some(&cursor), false, WITHIN)
            .await
            .unwrap()
            .boot_id,
        "b"
    );
    let waited = ask(&addr, Some(&cursor), true, PATIENT).await.unwrap();
    assert!(!waited.waits);
    let waiting = "/_jkbase/logs?since=42&boot=b&wait=30";
    assert_host_shaped(&seen.lock().unwrap(), &["/_jkbase/logs?since=42", waiting]);
}

/// Beside a VM that never answers and one that dribbles. The old agent is asked at the old pace and
/// never to wait.
#[tokio::test]
async fn bad_guests_delay_nobody_and_an_old_agent_is_not_asked_faster() {
    let h = Host::new();
    let none = Arc::default();
    let silent = h.vm("a-silent", Agent::Silent, &none).await;
    let dribbles = h.vm("b-dribbles", Agent::Dribbles, &none).await;
    let lines = Arc::new(Shared::new(vec![line(1, "one")]));
    let old = h.vm("c-old", Agent::Old, &lines).await;
    tokio::spawn(log_shipper_loop(h.platform.clone(), h.shipper.clone()));

    until("the bad ones asked", || {
        [&silent, &dribbles]
            .iter()
            .all(|s| !s.lock().unwrap().asked.is_empty())
    })
    .await;
    let began = Instant::now();
    until("the first line", || h.stored("c-old") == ["one"]).await;
    assert!(began.elapsed() < Duration::from_millis(1500));
    until("asked again", || old.lock().unwrap().asked.len() >= 3).await;
    let asked = &old.lock().unwrap().asked;
    assert!(asked.iter().all(|(_, q)| !q.contains("wait")), "{asked:?}");
    for two in asked.windows(2) {
        assert!(two[1].0 - two[0].0 >= TEST_PACE - Duration::from_millis(50));
    }
    assert_eq!(h.stored("c-old"), ["one"]);
}

/// The flush comes while a question waits: it goes ahead, ends that one, and each line is there once.
#[tokio::test]
async fn a_flush_during_a_wait_loses_and_doubles_nothing() {
    let h = Host::new();
    let lines = Arc::new(Shared::new(vec![line(1, "one")]));
    let seen = h.vm("p", Agent::Waits, &lines).await;
    tokio::spawn(log_shipper_loop(h.platform.clone(), h.shipper.clone()));
    until("a question that waits", || {
        let seen = seen.lock().unwrap();
        seen.asked
            .last()
            .is_some_and(|(_, q)| q.contains("since=1&boot=b&wait="))
    })
    .await;
    // More than one answer holds.
    let long = "x".repeat(LOGS_ANSWER_MAX / 5);
    lines
        .lock()
        .unwrap()
        .extend((2..=8).map(|seq| line(seq, &long)));
    let ip = running_ip(&*h.platform.lock().await, "p", 1).unwrap();
    let state = VmLifecycle::Hibernating;
    h.platform.lock().await.vm_states.insert("p".into(), state);

    let began = Instant::now();
    h.shipper.ship("p", &ip).await;
    assert!(began.elapsed() < Duration::from_secs(2));
    until("the wait is over", || seen.lock().unwrap().ended == 1).await;
    assert_eq!(h.stored("p").len(), 8);

    // An answer to the older question that comes after all.
    let answer = |boot: &str, seqs: std::ops::RangeInclusive<u64>| Answer {
        boot_id: boot.into(),
        lines: seqs.map(|seq| line(seq, &format!("{boot}{seq}"))).collect(),
        waits: true,
        cut: false,
    };
    let at = |boot: &str, seq| {
        let boot_id = boot.into();
        Some(Cursor { boot_id, seq })
    };
    assert!(!h.shipper.land("p", at("b", 1), answer("b", 2..=9)).await);
    assert_eq!(h.stored("p")[8..], ["b9"]);
    // The app started anew: asked again from the first line, and an answer of the old boot is void.
    assert!(h.shipper.land("p", at("b", 9), answer("c", 10..=11)).await);
    assert!(h.shipper.land("p", at("b", 9), answer("b", 10..=10)).await);
    assert!(!h.shipper.land("p", at("c", 0), answer("c", 1..=2)).await);
    assert_eq!(h.stored("p")[8..], ["b9", "c1", "c2"]);
    // As the next server reads them.
    let cursors = load_cursors(&h.dir.path().join("cursors.json"));
    assert_eq!((&*cursors["p"].boot_id, cursors["p"].seq), ("c", 2));
}

/// Rows that a function made longer than the host takes, from an agent that keeps them whole. It gets
/// past them, and each still says where the request went and what became of it.
#[tokio::test]
async fn a_line_too_long_to_take_holds_up_none_after_it() {
    let h = Host::new();
    let long = "A".repeat(LOGS_ANSWER_MAX + 256 * 1024);
    let row = |seq, host: &str, method: &str| {
        let row = EgressEvent {
            function: "f".into(),
            dest_host: host.into(),
            dest_port: 443,
            dest_ip: None,
            verdict: Verdict::DenySandbox,
            method: method.into(),
            count: 7,
            bytes_out: 0,
            bytes_in: 0,
            status: Some(200),
        };
        let mut line = line(seq, &serde_json::to_string(&row).unwrap());
        line.stream = EGRESS_STREAM.into();
        line
    };
    // An app's line of the longest kind stays whole beside them.
    let whole = "\u{1}".repeat(64 * 1024);
    let lines = vec![
        row(1, "a.example", &long),
        row(2, &long, "GET"),
        row(3, &long, &long),
        line(4, &whole),
        line(5, "after"),
        line(6, &("A".repeat(2000) + &"\\".repeat(LOGS_ANSWER_MAX))),
    ];
    h.vm("p", Agent::Old, &Arc::new(Shared::new(lines))).await;
    let ip = running_ip(&*h.platform.lock().await, "p", 1).unwrap();
    h.shipper.ship("p", &ip).await;

    let stored = h.stored("p");
    assert_eq!(stored.len(), 6);
    let rows = stored[..3].iter().map(|l| serde_json::from_str(l).unwrap());
    let rows: Vec<EgressEvent> = rows.collect();
    for row in &rows {
        let kept = (row.verdict, row.count, row.status);
        assert_eq!(kept, (Verdict::DenySandbox, 7, Some(200)));
    }
    let short = |text: &str| text.starts_with("AAA") && text.ends_with(')') && text.len() < 1100;
    assert!(rows[0].dest_host == "a.example" && short(&rows[0].method));
    assert!(short(&rows[1].dest_host) && rows[1].method == "GET");
    assert!(short(&rows[2].dest_host) && short(&rows[2].method));
    assert!(stored[3] == whole && stored[4] == "after");
    assert!(short(&stored[5]));
}

/// An old agent that can't answer at all while some lines are in what it is asked for. Those are lost,
/// which a row says; none after them is, and neither is the first after a gap.
#[tokio::test]
async fn an_agent_that_cant_answer_is_asked_from_further_on() {
    let h = Host::new();
    let lines = vec![line(6, "lost"), line(7, "kept"), line(8, "too")];
    let lines = Arc::new(Shared::new(lines));
    h.vm("p", Agent::Chokes(6), &lines).await;
    let addr = running_ip(&*h.platform.lock().await, "p", 1).unwrap();
    let cursor = Cursor {
        boot_id: "b".into(),
        seq: 4,
    };
    let addr = agent_addr(&addr);
    let pace = Duration::from_millis(1);
    let answer = get_past(&addr, Some(&cursor), pace).await.unwrap();
    let texts: Vec<_> = answer.lines.iter().map(|l| (l.seq, &*l.line)).collect();
    assert_eq!(texts[1..], [(7, "kept"), (8, "too")]);
    let lost: EgressEvent = serde_json::from_str(texts[0].1).unwrap();
    assert_eq!((texts[0].0, lost.count), (6, 2));

    // With nothing after them the cursor stays, or it might be past lines to come.
    lines.lock().unwrap().truncate(1);
    assert!(get_past(&addr, Some(&cursor), pace).await.is_err());
}
