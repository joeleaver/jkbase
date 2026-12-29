//! The gate in front of the old tokens, through the router.

use super::*;
use crate::api::{AppState, router};
use crate::logstore::LogStore;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use tower::ServiceExt;

const HOME: &str = "192.0.2.1";
const ELSEWHERE: &str = "198.51.100.7";

struct Api {
    state: Arc<AppState>,
    app: Router,
    /// Found by fingerprint.
    new: String,
    _dir: tempfile::TempDir,
}

/// The account "t" with a new token, the old token "old" and an old one nobody has.
fn api() -> Api {
    api_until(None)
}

/// With an end to the scans.
fn api_until(end: Option<u64>) -> Api {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("db.redb")).unwrap();
    store.gate = Arc::new(Gate {
        end,
        ..Default::default()
    });
    let tenant = Tenant {
        id: "t".into(),
        email: "t@example.com".into(),
        password_hash: None,
        created_at: 0,
    };
    let new = auth::NewApiToken::make("t", "new").unwrap();
    store.sign_up(&tenant, &new, None).unwrap();
    for (id, token_hash) in [
        ("lost", "-".into()),
        ("old", auth::hash_token("old").unwrap()),
    ] {
        store
            .save_api_token(&auth::ApiToken {
                id: id.into(),
                tenant_id: "t".into(),
                name: id.into(),
                token_hash,
                created_at: 0,
            })
            .unwrap();
    }
    let logs = LogStore::new(dir.path().join("logs"));
    let state = Arc::new(AppState::new(store, logs, dir.path().join("hosting")));
    Api {
        app: router(state.clone(), "jkbase.app".into()),
        state,
        new: new.raw,
        _dir: dir,
    }
}

impl Api {
    async fn me(&self, from: &str, token: &str) -> Response {
        let req = Request::get("/me")
            .header("x-real-ip", from)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }

    async fn status(&self, from: &str, token: &str) -> u16 {
        self.me(from, token).await.status().as_u16()
    }

    async fn use_up(&self, from: &str) {
        for i in 0..FAILURES {
            assert_eq!(self.status(from, &format!("{from}-{i}")).await, 401);
        }
    }
}

#[tokio::test]
async fn an_old_token_signs_in_and_is_found_by_fingerprint_from_then_on() {
    let a = api();
    assert!(a.state.store.find_api_token("old").unwrap().is_none());
    assert_eq!(a.status(HOME, "old").await, 200);
    assert!(a.state.store.find_api_token("old").unwrap().is_some());
}

/// A console opens with many requests at once.
#[tokio::test]
async fn an_old_token_signs_in_with_many_requests_at_once() {
    let a = api();
    let all = (0..3 * FAILURES).map(|_| a.status(HOME, "old"));
    let all = futures_util::future::join_all(all).await;
    assert!(all.iter().all(|s| *s == 200), "{all:?}");
}

#[tokio::test]
async fn too_many_failures_stop_one_network_and_only_for_old_tokens() {
    let a = api();
    a.use_up(HOME).await;
    // Not a 401: that would make a client forget a token that works.
    let r = a.me(HOME, "old").await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = r.headers()[header::RETRY_AFTER].to_str().unwrap();
    assert!((1..=WINDOW.as_secs()).contains(&retry.parse().unwrap()));

    assert_eq!(a.status(HOME, &a.new).await, 200);
    assert_eq!(
        a.status(HOME, &format!("{HOME}-0")).await,
        401,
        "known wrong"
    );
    assert_eq!(a.status(ELSEWHERE, "old").await, 200);
    // Which gave it its fingerprint.
    assert_eq!(a.status(HOME, "old").await, 200);
}

#[tokio::test]
async fn a_wrong_token_counts_once_however_often_it_comes() {
    let a = api();
    for _ in 0..3 * FAILURES {
        assert_eq!(a.status(HOME, "ended").await, 401);
    }
    assert_eq!(a.status(HOME, "old").await, 200);
}

#[tokio::test]
async fn an_ipv6_customer_is_one_network() {
    let a = api();
    a.use_up("2001:db8:1:1::1").await;
    assert_eq!(a.status("2001:db8:1:ffff::9", "old").await, 429);
    assert_eq!(a.status("2001:db8:2:1::1", "old").await, 200);
}

#[tokio::test]
async fn with_no_old_tokens_nothing_is_limited() {
    let a = api();
    assert_eq!(a.status(HOME, "old").await, 200);
    // The other ends unused.
    assert!(a.state.store.replace_api_token("lost", "found").unwrap());
    assert_eq!(a.status(HOME, "found").await, 200);
    for i in 0..3 * FAILURES {
        assert_eq!(a.status(HOME, &format!("wrong-{i}")).await, 401);
    }
    assert!(locked(&a.state.store.gate.networks).turns.len() <= 1);
}

/// While others take up every scan, only a token that needs one waits, and is told so.
#[tokio::test(start_paused = true)]
async fn only_old_tokens_wait_for_a_scan() {
    let a = api();
    let scans = &a.state.store.gate.scans;
    let all = (
        scans.anyone.acquire().await.unwrap(),
        scans.kept.acquire().await.unwrap(),
    );
    assert_eq!(a.status(HOME, &a.new).await, 200);
    let r = a.me(HOME, "old").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.headers().contains_key(header::RETRY_AFTER));
    drop(all);
    assert_eq!(a.status(HOME, "old").await, 200);
}

/// One network fails and has the scan open to anyone taken up: another still gets its own.
#[tokio::test(start_paused = true)]
async fn networks_that_fail_do_not_hold_up_the_others() {
    let a = api();
    assert_eq!(a.status(ELSEWHERE, "wrong").await, 401);
    let taken = a.state.store.gate.scans.anyone.acquire().await.unwrap();
    let mut failing = Box::pin(a.status(ELSEWHERE, "wrong-2"));
    assert!(futures_util::poll!(&mut failing).is_pending());
    assert_eq!(a.status(HOME, "old").await, 200);
    // It waits though the kept scan is free.
    assert_eq!(failing.await, 503);
    drop(taken);
    assert_eq!(a.status(ELSEWHERE, "wrong-2").await, 401);
}

#[tokio::test]
async fn a_network_without_failures_takes_whichever_scan_is_free() {
    let a = api();
    let _kept = a.state.store.gate.scans.kept.acquire().await.unwrap();
    assert_eq!(a.status(HOME, "old").await, 200);
}

#[tokio::test]
async fn from_the_end_date_an_old_token_is_unknown() {
    let now = auth::timestamp();
    let a = api_until(Some(now + 3600));
    assert_eq!(a.status(HOME, "old").await, 200);

    let a = api_until(Some(now));
    assert_eq!(a.status(HOME, "old").await, 401);
    assert_eq!(a.status(HOME, &a.new).await, 200);
    // Nothing was scanned, and the rows are still there.
    let gate = &a.state.store.gate;
    assert!(locked(&gate.networks).turns.is_empty());
    assert!(
        a.state
            .store
            .authenticate_old_token("old")
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_scan_counts_though_the_client_hung_up() {
    let a = api();
    let mut asked = Box::pin(a.status(HOME, "wrong"));
    assert!(futures_util::poll!(&mut asked).is_pending());
    drop(asked);
    let home = network(Some(HOME.parse().unwrap()));
    let turn = locked(&a.state.store.gate.networks).turn(home, Instant::now());
    // Free once the scan is through.
    assert_eq!(turn.lock().await.len(), 1);
}

#[test]
fn failures_age_out_one_by_one() {
    let t0 = Instant::now();
    let sec = Duration::from_secs;
    let mut failures: Vec<_> = (0..FAILURES as u64).map(|i| t0 + sec(i)).collect();
    let last = failures.pop().unwrap();
    assert_eq!(wait_after(&mut failures, last), None);
    failures.push(last);
    assert_eq!(wait_after(&mut failures, last), Some(WINDOW - sec(9)));
    assert_eq!(wait_after(&mut failures, t0 + WINDOW), None);
    assert_eq!(failures.len(), FAILURES - 1);
}

#[test]
fn networks_without_recent_failures_are_forgotten() {
    let gate = Gate::default();
    let mut networks = locked(&gate.networks);
    let t0 = networks.swept;
    let at = |n: u8| Some(IpAddr::from([192, 0, 2, n]));
    networks.turn(at(1), t0).try_lock().unwrap().push(t0);
    let waiting = networks.turn(at(2), t0);
    drop(networks.turn(at(3), t0));
    networks.turn(at(4), t0 + SWEEP);
    let mut left: Vec<_> = networks.turns.keys().copied().collect();
    left.sort();
    assert_eq!(left, [at(1), at(2), at(4)]);
    drop(waiting);
    networks.turn(at(4), t0 + WINDOW + SWEEP);
    assert_eq!(networks.turns.len(), 1);
}
