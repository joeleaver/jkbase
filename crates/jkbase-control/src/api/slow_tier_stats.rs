//! The operator's view of the slow tier's remote side on this host.

use super::*;

/// `GET /slow-tier/stats` (admin) — the host's slow-tier counters. 404 for anyone else, and
/// while the tier is off.
pub(super) async fn admin_slow_tier_stats(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.objectstore.as_ref().and_then(|o| o.slow_tier_stats()) {
        Some(s) => Json(s).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logstore::LogStore;
    use axum::body::to_bytes;

    struct Hooks(Option<SlowTierStats>);

    impl ObjectStoreHooks for Hooks {
        fn evict(&self, _: &str) {}
        fn release_root<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
        ) -> HookFuture<'a, std::result::Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn slow_usage<'a>(
            &'a self,
            _: &'a str,
        ) -> HookFuture<'a, std::result::Result<SlowUsage, String>> {
            Box::pin(async { Ok(SlowUsage::default()) })
        }
        fn slow_tier_stats(&self) -> Option<SlowTierStats> {
            self.0
        }
    }

    fn state(dir: &std::path::Path, stats: Option<SlowTierStats>) -> Arc<AppState> {
        let store = Store::open(&dir.join("db.redb")).unwrap();
        let mut st = AppState::new(store, LogStore::new(dir.join("logs")), dir.join("hosting"));
        st.admin_token = Some("adm".into());
        st.objectstore = Some(Arc::new(Hooks(stats)));
        Arc::new(st)
    }

    async fn get(state: Arc<AppState>, token: Option<&str>) -> (StatusCode, String) {
        let mut h = axum::http::HeaderMap::new();
        if let Some(t) = token {
            h.insert("x-admin-token", t.parse().unwrap());
        }
        let r = admin_slow_tier_stats(State(state), h).await;
        let st = r.status();
        let body = to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (st, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The operator sees the counters; anyone else gets the 404 of a route that isn't there,
    /// as does the operator while the tier is off.
    #[tokio::test]
    async fn only_the_operator_sees_the_counters() {
        let dir = tempfile::tempdir().unwrap();
        let stats = SlowTierStats {
            targets: 1,
            keys: true,
            provider_missing: 2,
            loops: SlowTierLoops {
                mover: LoopStatus {
                    alive: true,
                    restarts: 3,
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let on = state(dir.path(), Some(stats));
        let (st, body) = get(on.clone(), Some("adm")).await;
        assert_eq!(st, StatusCode::OK);
        let got: SlowTierStats = serde_json::from_str(&body).unwrap();
        assert_eq!(got, stats);
        for token in [None, Some("nope")] {
            assert_eq!(get(on.clone(), token).await.0, StatusCode::NOT_FOUND);
        }
        let off = tempfile::tempdir().unwrap();
        assert_eq!(
            get(state(off.path(), None), Some("adm")).await.0,
            StatusCode::NOT_FOUND
        );
    }
}
