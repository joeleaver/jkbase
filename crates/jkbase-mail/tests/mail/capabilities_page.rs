//! What the edge that runs says it can do: to the server on its machine, and to nobody else.

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use jkbase_common::needs::{MAILBOXES, PATH_CAPABILITIES, can_do};
use tower::ServiceExt;

#[tokio::test]
async fn the_page_is_for_this_machine_only() {
    let harness = common::Harness::new().await;
    let edge = harness.edge().await;
    // The proxy names whom a request is from, on every one it passes on.
    for (from, want) in [
        (None, StatusCode::OK),
        (Some("192.0.2.9"), StatusCode::NOT_FOUND),
    ] {
        let mut req = Request::get(PATH_CAPABILITIES);
        if let Some(ip) = from {
            req = req.header("x-forwarded-for", ip);
        }
        let res = edge
            .app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), want);
        let body = to_bytes(res.into_body(), 4096).await.unwrap();
        let said = can_do(std::str::from_utf8(&body).unwrap(), &MAILBOXES);
        assert_eq!(said, from.is_none().then_some(true));
    }
}
