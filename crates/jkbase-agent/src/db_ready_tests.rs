use super::*;
use hyper::Response;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use tokio::net::TcpListener;

/// A stand-in for rhypedb's HTTP plane: `GET /health` answers `status` (200 once `healthy` is
/// set, else 503 — rhypedb is listening but not open yet), and counts the probes it served.
struct FakeDb {
    addr: SocketAddr,
    healthy: Arc<AtomicBool>,
    probes: Arc<AtomicU16>,
}

async fn fake_db(healthy: bool) -> FakeDb {
    fake_db_at("127.0.0.1:0".parse().unwrap(), healthy).await
}

/// [`fake_db`] on a chosen address (e.g. one that was dead until now).
async fn fake_db_at(addr: SocketAddr, healthy: bool) -> FakeDb {
    let listener = TcpListener::bind(addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let healthy = Arc::new(AtomicBool::new(healthy));
    let probes = Arc::new(AtomicU16::new(0));
    let (h, p) = (healthy.clone(), probes.clone());
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (h, p) = (h.clone(), p.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let (h, p) = (h.clone(), p.clone());
                    async move {
                        let status = if req.uri().path() != "/health" {
                            StatusCode::NOT_FOUND
                        } else {
                            p.fetch_add(1, Ordering::SeqCst);
                            if h.load(Ordering::SeqCst) {
                                StatusCode::OK
                            } else {
                                StatusCode::SERVICE_UNAVAILABLE
                            }
                        };
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from_static(b"ok")))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    FakeDb {
        addr,
        healthy,
        probes,
    }
}

/// A port nothing listens on (bound then released), for "DB not up at all".
async fn dead_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

const FAST: GateTiming = GateTiming {
    bound: Duration::from_millis(300),
    fast_interval: Duration::from_millis(20),
    slow_interval: Duration::from_millis(50),
    probe_timeout: Duration::from_millis(200),
};

fn gate_lines(lines: &[jkbase_common::logs::LogLine]) -> Vec<&str> {
    lines
        .iter()
        .filter(|l| l.server == LOG_SOURCE)
        .map(|l| l.line.as_str())
        .collect()
}

#[tokio::test]
async fn probe_requires_a_200_from_health() {
    let up = fake_db(true).await;
    assert!(db_health_probe(up.addr, FAST.probe_timeout).await);

    // Listening but not open yet (non-200) is NOT ready — a bare TCP connect would say it is.
    let opening = fake_db(false).await;
    assert!(!db_health_probe(opening.addr, FAST.probe_timeout).await);
    assert_eq!(opening.probes.load(Ordering::SeqCst), 1);

    assert!(!db_health_probe(dead_addr().await, FAST.probe_timeout).await);
}

#[tokio::test]
async fn probe_is_bounded_by_its_timeout() {
    // Accepts TCP but never answers HTTP: a wedged listener must not stall the gate.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let t0 = Instant::now();
    assert!(!db_health_probe(addr, Duration::from_millis(150)).await);
    assert!(t0.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn gate_opens_once_the_db_turns_healthy_within_the_bound() {
    let db = fake_db(false).await;
    let gate = Arc::new(DbGate::new(DbStartGate::Waiting));
    let logs = Arc::new(LogSink::new());
    let healthy = db.healthy.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        healthy.store(true, Ordering::SeqCst);
    });

    let (g, l) = (gate.clone(), logs.clone());
    let wait = tokio::spawn(async move { g.await_ready(db.addr, FAST, &l).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(gate.get(), DbStartGate::Waiting, "held while the DB opens");

    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("gate opens")
        .unwrap();
    assert_eq!(gate.get(), DbStartGate::Ready);
    assert!(
        db.probes.load(Ordering::SeqCst) >= 2,
        "polled until healthy"
    );
    // A boot within the bound is not an incident: nothing in the tenant's log stream.
    assert!(gate_lines(&logs.get_logs(100).await).is_empty());
}

#[tokio::test]
async fn gate_surfaces_an_overrun_then_still_opens_when_the_db_recovers() {
    let addr = dead_addr().await;
    let gate = Arc::new(DbGate::new(DbStartGate::Waiting));
    let logs = Arc::new(LogSink::new());
    let (g, l) = (gate.clone(), logs.clone());
    let wait = tokio::spawn(async move { g.await_ready(addr, FAST, &l).await });

    // Past the bound: reported, apps still held (the wait has not returned).
    tokio::time::sleep(FAST.bound + Duration::from_millis(150)).await;
    assert_eq!(gate.get(), DbStartGate::Unavailable { waited_secs: 0 });
    assert!(!wait.is_finished(), "apps stay held past the bound");
    let lines = logs.get_logs(100).await;
    let surfaced = gate_lines(&lines);
    assert_eq!(
        surfaced.len(),
        1,
        "one failure line, not one per probe: {surfaced:?}"
    );
    assert!(surfaced[0].contains("did not become ready"));

    // The DB comes up late on the same address: the gate opens and says so.
    let late = fake_db_at(addr, true).await;
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("gate opens after recovery")
        .unwrap();
    assert_eq!(gate.get(), DbStartGate::Ready);
    assert!(late.probes.load(Ordering::SeqCst) >= 1);
    let lines = logs.get_logs(100).await;
    let surfaced = gate_lines(&lines);
    assert_eq!(surfaced.len(), 2);
    assert!(surfaced[1].contains("became ready"));
}

#[tokio::test]
async fn failed_start_is_recorded_and_surfaced() {
    let gate = DbGate::new(DbStartGate::Waiting);
    let logs = LogSink::new();
    gate.fail(&logs, "schema missing".into()).await;
    assert_eq!(
        gate.get(),
        DbStartGate::Failed {
            error: "schema missing".into()
        }
    );
    let lines = logs.get_logs(100).await;
    let surfaced = gate_lines(&lines);
    assert_eq!(surfaced.len(), 1);
    assert!(surfaced[0].contains("failed to start") && surfaced[0].contains("schema missing"));
}

#[test]
fn gate_state_serializes_for_the_health_endpoint() {
    let json = |s: DbStartGate| serde_json::to_value(s).unwrap();
    assert_eq!(
        json(DbStartGate::NotConfigured),
        serde_json::json!({"state": "not_configured"})
    );
    assert_eq!(
        json(DbStartGate::Ready),
        serde_json::json!({"state": "ready"})
    );
    assert_eq!(
        json(DbStartGate::Unavailable { waited_secs: 120 }),
        serde_json::json!({"state": "unavailable", "waited_secs": 120})
    );
    assert_eq!(
        json(DbStartGate::Failed { error: "x".into() }),
        serde_json::json!({"state": "failed", "error": "x"})
    );
}
