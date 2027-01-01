use super::super::mail_outbound_tests::{json, state, tenant};
use super::*;
use serde_json::Value;
use std::sync::Mutex;
use tower::ServiceExt;

#[derive(Default)]
struct Host(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl EarlierVmsOnHost for Arc<Host> {
    async fn list(&self) -> anyhow::Result<EarlierVms> {
        self.0.lock().unwrap().push("list".into());
        Ok(EarlierVms::default())
    }

    async fn move_now(&self, vm: &str) -> Result<(), EarlierMoveError> {
        self.0.lock().unwrap().push(vm.into());
        match vm {
            "a" => Ok(()),
            "a.db" => Err(EarlierMoveError::Refused("busy".into())),
            _ => Err(EarlierMoveError::Failed("gone".into())),
        }
    }
}

async fn call(
    st: &Arc<AppState>,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (StatusCode, Value) {
    let app = routes().layer(tenant("t1")).with_state(st.clone());
    let mut req = axum::http::Request::builder().method(method).uri(path);
    if let Some(token) = token {
        req = req.header("x-admin-token", token);
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    json(app.oneshot(req).await.unwrap()).await
}

const DEFER_A: &str = "/earlier-vms/deferrals/a";

/// Nor is anybody else told that the routes exist, or what a body has to look like: also the owner of
/// the project, who is logged in here.
#[tokio::test]
async fn all_of_it_is_the_operators_alone() {
    let (st, host) = (state("earlier-who"), Arc::new(Host::default()));
    assert!(st.earlier_vms.set(Arc::new(host.clone())).is_ok());
    let now = auth::timestamp();
    st.store.set_earlier_deferral("a", now + 99, now).unwrap();
    for (method, path, body) in [
        ("GET", "/earlier-vms", ""),
        ("POST", "/earlier-vms/a/move", ""),
        ("PUT", DEFER_A, r#"{"days":30}"#),
        ("PUT", DEFER_A, "{"),
        ("DELETE", DEFER_A, ""),
    ] {
        for token in [None, Some(""), Some("t1"), Some("adm ")] {
            let (status, said) = call(&st, token, method, path, body).await;
            let nothing = (StatusCode::NOT_FOUND, Value::Null);
            assert_eq!((status, said), nothing, "{method} {path} {token:?}");
        }
    }
    assert!(host.0.lock().unwrap().is_empty());
    let kept = st.store.earlier_deferral("a").unwrap().unwrap();
    assert_eq!(kept.until_unix, now + 99);
}

#[tokio::test]
async fn the_operator_lists_moves_and_defers() {
    let (st, host) = (state("earlier-op"), Arc::new(Host::default()));
    let op = |method, path, body| call(&st, Some("adm"), method, path, body);
    let (status, _) = op("GET", "/earlier-vms", "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "not there yet");
    assert!(st.earlier_vms.set(Arc::new(host.clone())).is_ok());
    assert_eq!(op("GET", "/earlier-vms", "").await.0, StatusCode::OK);
    for (path, status, says) in [
        ("/earlier-vms/a/move", StatusCode::OK, ""),
        ("/earlier-vms/a.db/move", StatusCode::CONFLICT, "busy"),
        (
            "/earlier-vms/b/move",
            StatusCode::INTERNAL_SERVER_ERROR,
            "gone",
        ),
    ] {
        let (got, v) = op("POST", path, "").await;
        assert_eq!(got, status, "{path}");
        assert!(v["error"].as_str().unwrap_or("").contains(says), "{v}");
    }
    assert_eq!(*host.0.lock().unwrap(), ["list", "a", "a.db", "b"]);

    for bad in [
        "",
        "{}",
        r#"{"days":0}"#,
        r#"{"days":31}"#,
        r#"{"days":-1}"#,
    ] {
        let (status, v) = op("PUT", DEFER_A, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} {v}");
    }
    let other = "/earlier-vms/deferrals/nope";
    for (method, body) in [("PUT", r#"{"days":1}"#), ("DELETE", "")] {
        let (status, v) = op(method, other, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(v["error"].as_str().unwrap().contains("nope"), "{v}");
    }
    for (days, body) in [(1, r#"{"days":1}"#), (30, r#"{"days":30}"#)] {
        let (status, v) = op("PUT", DEFER_A, body).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let until = v["until_unix"].as_u64().unwrap();
        assert!(until.abs_diff(auth::timestamp() + days * DAY) < 60);
        let kept = st.store.earlier_deferral("a").unwrap().unwrap();
        assert_eq!(kept.until_unix, until);
    }
    assert_eq!(op("DELETE", DEFER_A, "").await.0, StatusCode::OK);
    assert_eq!(st.store.earlier_deferral("a").unwrap(), None);
}
