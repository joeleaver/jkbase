//! How all off-host backups stand: `GET /backup/status` for the operator, and
//! `GET /backup/watch` for the check that runs outside the server and tells a person.
//!
//! **The outside check holds a token for this alone**, whose SHA-256 is in the backup config: it
//! runs on another company's machines, so it must not hold the operator's. Its answer has no
//! project, owner or name in it, and costs a few small reads, so whoever holds it may ask as often as the
//! proxy lets them.
//!
//! **A look that stopped is an alert**: the answer is what the backup watch last saw, and one that
//! hangs would otherwise say "all fine" for ever. **Nor is "not looked yet" fine:** until the first
//! look has ended the outside check gets a 503 to try again on, and after [`FIRST_LOOK_WITHIN`] an
//! alert.

use super::*;
use jkbase_common::backup_status::{BackupStatus, WatchAnswer};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

/// Looks are 15 minutes apart; one takes far less than this.
const STALLED_AFTER: Duration = Duration::from_secs(2 * 60 * 60);
/// The first look starts a minute after the server does.
const FIRST_LOOK_WITHIN: Duration = Duration::from_secs(15 * 60);
/// When to ask again before the first look, in seconds.
const ASK_AGAIN_SECS: &str = "60";

/// The last look at the backups, shared by whoever looks and whoever asks.
pub struct BackupBoard {
    watch_token_sha256: Option<[u8; 32]>,
    /// When the last look ended and what it saw; before the first, when the server started and
    /// `None`. Not the wall clock, which can jump.
    at: std::sync::Mutex<(Instant, Option<BackupStatus>)>,
}

impl BackupBoard {
    pub fn new(watch_token_sha256: Option<[u8; 32]>) -> Self {
        Self {
            watch_token_sha256,
            at: std::sync::Mutex::new((Instant::now(), None)),
        }
    }

    pub fn put(&self, status: BackupStatus) {
        *self.at.lock().unwrap_or_else(|e| e.into_inner()) = (Instant::now(), Some(status));
    }

    pub fn get(&self) -> BackupStatus {
        self.after(Instant::now())
    }

    fn after(&self, now: Instant) -> BackupStatus {
        let (at, seen) = self.at.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let since = now.saturating_duration_since(at);
        let Some(mut status) = seen else {
            let mut never = BackupStatus::default();
            if since >= FIRST_LOOK_WITHIN {
                never.alerts.push(format!(
                    "the server started {} minutes ago and still hasn't looked at its backups",
                    since.as_secs() / 60
                ));
            }
            return never;
        };
        if since >= STALLED_AFTER {
            status.alerts.insert(
                0,
                format!(
                    "the server hasn't looked at its backups for {} hours: what follows is from before",
                    since.as_secs() / 3600
                ),
            );
        }
        status
    }

    /// What the outside check is told.
    fn answer(&self, now: Instant, others: Vec<String>) -> Response {
        let status = self.after(now);
        if status.looked_unix.is_some() || !status.alerts.is_empty() {
            let alerts = [status.alerts, others].concat();
            return Json(WatchAnswer { alerts }).into_response();
        }
        // An alert too, for a check that reads only the body.
        let alerts = vec!["the server just started and hasn't looked at its backups yet".into()];
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, ASK_AGAIN_SECS)],
            Json(WatchAnswer { alerts }),
        )
            .into_response()
    }

    fn admits(&self, headers: &axum::http::HeaderMap) -> bool {
        let shown = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        match (&self.watch_token_sha256, shown) {
            (Some(want), Some(t)) => super::state::ct_eq(want, &Sha256::digest(t.as_bytes())),
            _ => false,
        }
    }
}

/// The CDN's go the same way: there is one check outside, and one place it asks.
fn cdn_alarms(state: &AppState) -> Vec<String> {
    crate::cdn::alarms_told(&state.store, state.cdn.is_some(), auth::timestamp())
}

/// `GET /backup/status` (admin). 404 for anyone else, and while backups are off.
pub(super) async fn admin_backup_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    match &state.backup_board {
        Some(b) if state.is_admin_request(&headers) => {
            let mut status = b.get();
            status.alerts.extend(cdn_alarms(&state));
            Json(status).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /backup/watch`. 404 without the token, and while there is none; 503 before the first look.
pub(super) async fn backup_watch(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    match &state.backup_board {
        Some(b) if b.admits(&headers) => b.answer(Instant::now(), cdn_alarms(&state)),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logstore::LogStore;
    use tower::ServiceExt;

    fn board() -> BackupBoard {
        let b = BackupBoard::new(Some(Sha256::digest(b"outside").into()));
        b.put(BackupStatus {
            alerts: vec!["look".into()],
            ..BackupStatus::default()
        });
        b
    }

    async fn ask(board: Option<BackupBoard>, token: Option<&str>) -> (StatusCode, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        let mut st = AppState::new(store, logs, dir.path().join("hosting"));
        st.admin_token = Some("adm".into());
        st.backup_board = board.map(Arc::new);
        let mut req = axum::http::Request::get("/backup/watch");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let app = router(Arc::new(st), "jkbase.test".into());
        let req = req.body(axum::body::Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Only its own token opens it: not the operator's, not none, and nothing if none is set.
    #[tokio::test]
    async fn the_outside_check_is_let_in_by_its_own_token_alone() {
        let ok = ask(Some(board()), Some("outside")).await;
        assert_eq!(ok, (StatusCode::OK, r#"{"alerts":["look"]}"#.into()));
        for wrong in [None, Some("adm"), Some(""), Some("outsidf")] {
            assert_eq!(
                ask(Some(board()), wrong).await.0,
                StatusCode::NOT_FOUND,
                "{wrong:?}"
            );
        }
        let unset = BackupBoard::new(None);
        assert_eq!(ask(Some(unset), Some("")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(ask(None, Some("outside")).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn only_the_operator_sees_the_status() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        let mut st = AppState::new(store, logs, dir.path().join("hosting"));
        st.admin_token = Some("adm".into());
        st.backup_board = Some(Arc::new(board()));
        let st = Arc::new(st);
        for (token, want) in [("adm", StatusCode::OK), ("outside", StatusCode::NOT_FOUND)] {
            let mut h = axum::http::HeaderMap::new();
            h.insert("x-admin-token", token.parse().unwrap());
            h.insert("authorization", "Bearer outside".parse().unwrap());
            let r = admin_backup_status(State(st.clone()), h).await;
            assert_eq!(r.status(), want);
        }
    }

    /// Before the first look nothing is known, so nothing is called fine: a 503 to ask again on,
    /// then, if the look hangs, an alert. Once one has ended, all quiet is a 200.
    #[tokio::test]
    async fn before_the_first_look_the_answer_is_try_again_then_an_alert() {
        let token = Some(Sha256::digest(b"outside").into());
        let (status, body) = ask(Some(BackupBoard::new(token)), Some("outside")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            r#"{"alerts":["the server just started and hasn't looked at its backups yet"]}"#
        );
        let b = BackupBoard::new(token);
        let start = Instant::now();
        let r = b.answer(
            start + FIRST_LOOK_WITHIN - Duration::from_secs(60),
            Vec::new(),
        );
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.headers()["retry-after"], "60");
        let late = start + FIRST_LOOK_WITHIN + Duration::from_secs(1);
        assert_eq!(b.answer(late, Vec::new()).status(), StatusCode::OK);
        assert!(b.after(late).alerts[0].contains("still hasn't looked"));

        b.put(BackupStatus {
            looked_unix: Some(1),
            ..BackupStatus::default()
        });
        let quiet = ask(Some(b), Some("outside")).await;
        assert_eq!(quiet, (StatusCode::OK, r#"{"alerts":[]}"#.into()));
    }

    /// Whoever looks having stopped is said before anything it last saw.
    #[test]
    fn a_look_that_stopped_is_an_alert() {
        let b = board();
        let now = Instant::now();
        assert_eq!(b.after(now).alerts, ["look"]);
        let late = b.after(now + STALLED_AFTER + Duration::from_secs(1)).alerts;
        assert_eq!(late.len(), 2);
        assert!(late[0].contains("hasn't looked"), "{late:?}");
    }
}
