use super::*;
use crate::agent_client::tests::{assert_host_shaped, recording_agent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What an agent that does `with` its connection is taken to have answered to number 7.
async fn asked<F: Future<Output = ()> + Send + 'static>(
    with: impl Fn(TcpStream) -> F + Send + 'static,
) -> Answer {
    let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        loop {
            let mut conn = agent.accept().await.unwrap().0;
            let mut head = [0; 4096];
            let _ = conn.read(&mut head).await;
            with(conn).await;
        }
    });
    let began = std::time::Instant::now();
    let (said, _) = ask(&addr, 7).await;
    assert!(began.elapsed() < ANSWER_WAIT + Duration::from_secs(3));
    task.abort();
    said
}

async fn says(status: &'static str, body: String) -> Answer {
    asked(move |mut conn| {
        let n = body.len();
        let said = format!("HTTP/1.1 {status}\r\ncontent-length: {n}\r\n\r\n{body}");
        async move {
            let _ = conn.write_all(said.as_bytes()).await;
        }
    })
    .await
}

async fn disk(body: &str) -> Answer {
    says("200 OK", format!("{{\"boot_id\":\"b\",\"disk\":{body}}}")).await
}

#[tokio::test]
async fn only_our_number_done_is_done() {
    let last = |n| format!(r#"{{"last":{{"number":{n},"took_ms":3}},"open":null}}"#);
    assert_eq!(disk(&last(7)).await, Answer::Done);
    assert_eq!(disk(&last(8)).await, Answer::Open);
    let open = r#"{"last":null,"open":{"number":7,"waited_ms":5}}"#;
    assert_eq!(disk(open).await, Answer::Open);
    assert_eq!(disk(r#"{"last":null,"open":null}"#).await, Answer::Open);
}

#[tokio::test]
async fn an_agent_without_the_question_isnt_a_silent_one() {
    let old = says("200 OK", r#"{"boot_id":"b"}"#.into()).await;
    assert_eq!(old, Answer::NoDisk);
    assert_eq!(disk("null").await, Answer::NoDisk);
}

#[tokio::test]
async fn an_error_is_no_hang_and_is_made_harmless() {
    let error = |e: &str| {
        let e = serde_json::to_string(e).unwrap();
        format!(r#"{{"last":{{"number":7,"took_ms":3,"error":{e}}},"open":null}}"#)
    };
    let said = disk(&error("write: full\n\x1b[2J\u{202e}")).await;
    let want = "write: full\\n\\u{1b}[2J\\u{202e}";
    assert_eq!(said, Answer::Failed(want.into()));
    assert_eq!(disk(&error("")).await, Answer::Failed("".into()));
    // However long, and cut inside a character.
    let Answer::Failed(long) = disk(&error(&"\u{1F600}é".repeat(5000))).await else {
        panic!("not an error")
    };
    assert!(long.len() <= 2 * DISK_ERROR_MAX, "{}", long.len());
}

#[tokio::test]
async fn an_error_from_before_any_write_proves_nothing() {
    let untried = |error| {
        format!(r#"{{"last":{{"number":7,"took_ms":0{error},"untried":true}},"open":null}}"#)
    };
    let taken = disk(&untried(r#","error":"taken""#)).await;
    assert_eq!(taken, Answer::Untried("taken".into()));
    assert_eq!(disk(&untried("")).await, Answer::Odd);
}

#[tokio::test]
async fn nonsense_is_odd_and_never_silence() {
    for body in ["", "nonsense", "[]", "7"] {
        assert_eq!(says("200 OK", body.into()).await, Answer::Odd, "{body}");
    }
    for body in ["7", "[7]", r#"{"last":7}"#, r#"{"last":{"number":-7}}"#] {
        assert_eq!(disk(body).await, Answer::Odd, "{body}");
    }
    let done = r#"{"disk":{"last":{"number":7,"took_ms":3},"open":null}}"#;
    assert_eq!(says("404 Not Found", done.into()).await, Answer::Odd);
    // A good answer after too much else.
    let long = format!("{}{done}", " ".repeat(64 * 1024));
    assert_eq!(says("200 OK", long).await, Answer::Odd);
}

#[tokio::test]
async fn a_guest_that_stalls_or_floods_is_cut_off() {
    let stalls = asked(|conn| async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(conn);
    });
    let trickles = asked(|mut conn| async move {
        let _ = conn
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 9999\r\n\r\n")
            .await;
        while conn.write_all(b" ").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let floods = asked(|mut conn| async move {
        let head = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
        let _ = conn.write_all(head).await;
        let chunk = format!("1000\r\n{}\r\n", " ".repeat(0x1000));
        while conn.write_all(chunk.as_bytes()).await.is_ok() {}
    });
    let closes = asked(|conn| async move { drop(conn) });
    let (stalls, trickles, floods, closes) = tokio::join!(stalls, trickles, floods, closes);
    assert_eq!(stalls, Answer::Silent);
    assert_eq!(trickles, Answer::Odd);
    assert_eq!(floods, Answer::Odd);
    assert_eq!(closes, Answer::Silent);
    // Nobody there.
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = gone.local_addr().unwrap().to_string();
    drop(gone);
    let (said, cost) = ask(&addr, 7).await;
    assert_eq!(said, Answer::Silent);
    // A SYN and a reset.
    assert_eq!(cost, (54, 54));
}

/// Nothing of a question that ran out of time stays: the guest sees its connection closed.
#[tokio::test]
async fn no_connection_outlasts_the_question() {
    let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    let ((said, cost), mut conn) =
        tokio::join!(ask(&addr, 7), async { agent.accept().await.unwrap().0 });
    assert_eq!(said, Answer::Silent);
    let mut all = vec![];
    let end = tokio::time::timeout(Duration::from_secs(10), conn.read_to_end(&mut all));
    assert!(end.await.is_ok(), "still open");
    // Its SYN, the ACK, the question and the end. Without timestamps the headers are smaller.
    let (least, most) = (4 * 54, 4 * 66 + 8);
    let tx = cost.1 - all.len() as u64;
    assert!(!all.is_empty() && (least..=most).contains(&tx), "{cost:?}");
}

/// What it cost is what went both ways, with the headers and a frame more or less.
#[tokio::test]
async fn an_answers_bytes_and_headers_are_counted() {
    let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    let body = r#"{"disk":null}"#.to_string() + &" ".repeat(3000);
    let n = body.len();
    let said = format!("HTTP/1.1 200 OK\r\ncontent-length: {n}\r\n\r\n{body}");
    let serve = async {
        let mut conn = agent.accept().await.unwrap().0;
        let mut head = [0; 4096];
        let asked = conn.read(&mut head).await.unwrap();
        conn.write_all(said.as_bytes()).await.unwrap();
        (asked as u64, conn)
    };
    let ((answer, (rx, tx)), (asked, _conn)) = tokio::join!(ask(&addr, 7), serve);
    assert_eq!(answer, Answer::NoDisk);
    // Three to five frames each way.
    let headers = 3 * 54..=5 * 66 + 8;
    assert!(headers.contains(&(rx - said.len() as u64)), "{rx}");
    assert!(headers.contains(&(tx - asked)), "{tx}");
}

#[tokio::test]
async fn the_question_is_the_hosts_and_carries_the_number() {
    let (addr, seen) = recording_agent().await;
    ask(&addr, u64::MAX).await;
    let want = format!("/_jkbase/health?disk={}", u64::MAX);
    assert_host_shaped(&seen.lock().unwrap(), &[&want]);
}
