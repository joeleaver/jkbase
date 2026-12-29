//! Whose download an answer is, told to the proxy, which counts the bytes it really sends
//! (`jkbase_proxy::storage`).
//!
//! Every way in proves the owner through [`ObjectStoreService::enter_owned`], so that is where the
//! project is noted: a route added later is counted without anybody having to think of it.
//!
//! Named: every answer to a `GET` or `HEAD` made with a valid key, link or console token — objects,
//! ranges, listings, and refusals such as a 404, as at the files address. Not: uploads and other
//! changes, whoever has not proved to be the owner (anyone could run up the figure), and failures of
//! our own (5xx).
//!
//! [`ObjectStoreService::enter_owned`]: super::ObjectStoreService::enter_owned

use axum::extract::Request;
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use jkbase_proxy::storage::DOWNLOAD_PROJECT_HEADER;
use std::cell::RefCell;

tokio::task_local! {
    static OWNER: RefCell<Option<String>>;
}

/// The request being handled is `project_id`'s own. Outside a download this does nothing.
pub(super) fn note(project_id: &str) {
    let _ = OWNER.try_with(|o| *o.borrow_mut() = Some(project_id.to_string()));
}

/// Around the whole service: sets [`DOWNLOAD_PROJECT_HEADER`], or makes sure it isn't there.
pub(super) async fn name_owner(req: Request, next: Next) -> Response {
    let download = matches!(*req.method(), Method::GET | Method::HEAD);
    let answer = async {
        let resp = next.run(req).await;
        (resp, OWNER.with(|o| o.take()))
    };
    let (mut resp, owner) = OWNER.scope(RefCell::default(), answer).await;
    resp.headers_mut().remove(DOWNLOAD_PROJECT_HEADER);
    if download
        && !resp.status().is_server_error()
        && let Some(owner) = owner.and_then(|o| HeaderValue::from_str(&o).ok())
    {
        resp.headers_mut().insert(DOWNLOAD_PROJECT_HEADER, owner);
    }
    resp
}
