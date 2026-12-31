use super::super::mail_outbound_tests::{admin, json, state, tenant};
use super::*;
use jkbase_common::static_edge_switch::{Rule, StaticEdgeSwitch};
use serde_json::{Value, json as j};
use tower::ServiceExt;

async fn call(
    st: &Arc<AppState>,
    headers: HeaderMap,
    method: &str,
    body: Value,
) -> (StatusCode, Value) {
    let app = routes().layer(tenant("op")).with_state(st.clone());
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri("/static-edge")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    req.headers_mut().extend(headers);
    json(app.oneshot(req).await.unwrap()).await
}

#[tokio::test]
async fn an_operator_switches_it_at_once_and_for_good() {
    let mut st = Arc::into_inner(state("edge-switch")).unwrap();
    let switch = StaticEdgeSwitch::default();
    st.static_edge = Some(switch.clone());
    let st = Arc::new(st);

    let on = j!({ "projects": { "a": "edge" } });
    let (status, _) = call(&st, HeaderMap::new(), "PUT", on.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the operator's alone");
    assert_eq!(switch.rule("a"), Rule::Flags);

    let (status, v) = call(&st, admin(), "PUT", on).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(switch.rule("a"), Rule::Set(Answers::Edge));
    assert_eq!(switch.rule("b"), Rule::Flags);

    // One unknown name: none of it holds.
    let typo = j!({ "stopped": true, "projects": { "b": "edge", "nope": "edge" } });
    let (status, _) = call(&st, admin(), "PUT", typo).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(switch.rule("b"), Rule::Flags);

    let (_, v) = call(&st, admin(), "PUT", j!({ "stopped": true })).await;
    let stopped = j!({
        "available": true, "stopped": true, "everyone": null, "projects": { "a": "edge" },
        "uncompressed": false
    });
    assert_eq!(v, stopped);
    assert_eq!(switch.rule("a"), Rule::Stopped);
    // What a restart reads.
    let stored = st.store.static_edge_settings().unwrap();
    assert!(stored.stopped && stored.projects["a"] == Answers::Edge);

    assert!(!switch.compresses(), "stopped");
    let on = j!({ "stopped": false });
    call(&st, admin(), "PUT", on).await;
    assert!(switch.compresses(), "on unless switched off");
    call(&st, admin(), "PUT", j!({ "uncompressed": true })).await;
    assert!(!switch.compresses() && switch.rule("a") == Rule::Set(Answers::Edge));
    assert!(st.store.static_edge_settings().unwrap().uncompressed);

    // Deleted by a server that doesn't know these rows, then registered again: not its setting.
    let mut project = st.store.get_project("a").unwrap().unwrap();
    st.store.delete_project("a").unwrap();
    project.generation = None;
    st.store.create_project(&project).unwrap();
    assert!(st.store.static_edge_settings().unwrap().projects.is_empty());

    let back = j!({ "stopped": false, "everyone": "vm", "projects": { "a": "default" } });
    call(&st, admin(), "PUT", back).await;
    assert_eq!(switch.rule("a"), Rule::Set(Answers::Vm));
}
