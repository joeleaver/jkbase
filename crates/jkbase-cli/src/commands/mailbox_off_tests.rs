//! What is asked before mail is deleted, against a made-up server that notes what it is sent.

use super::*;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use std::sync::{Arc, Mutex};

type Seen = Arc<Mutex<Vec<String>>>;

/// Its project `shop` has a mailbox, and its mailboxes are in the state `plane`.
async fn server(plane: &'static str) -> (String, Seen) {
    async fn answer(State((plane, seen)): State<(&'static str, Seen)>, req: Request) -> Response {
        let asked = format!("{} {}", req.method(), req.uri());
        let body = axum::body::to_bytes(req.into_body(), 1000).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        if asked.starts_with("DELETE") {
            seen.lock()
                .unwrap()
                .push(format!("{asked} {body}").trim().into());
        }
        match asked.as_str() {
            "GET /projects/shop/mail/plane" => Json(json!({"state": plane})).into_response(),
            "GET /projects/shop/mail/mailboxes" => {
                Json(json!([{"address": "jo@shop.example"}])).into_response()
            }
            "DELETE /projects/shop" => {
                let no = json!({"error": "it has mail", "code": "has_mailboxes", "mailboxes": 1});
                (StatusCode::CONFLICT, Json(no)).into_response()
            }
            "DELETE /projects/busy" => {
                (StatusCode::CONFLICT, Json(json!({"error": "busy"}))).into_response()
            }
            _ => StatusCode::NO_CONTENT.into_response(),
        }
    }
    let seen = Seen::default();
    let app = axum::Router::new()
        .fallback(answer)
        .with_state((plane, seen.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (api, seen)
}

#[tokio::test]
async fn a_project_with_mail_is_deleted_only_once_its_name_is_typed() {
    let (api, seen) = server("on").await;
    let client = Client::new();
    let go = async |id: &str, mail_too: bool, mut typed: &[u8]| {
        seen.lock().unwrap().clear();
        let r = delete_project(&client, &api, id, mail_too, &mut typed).await;
        let sent = seen.lock().unwrap().clone();
        (r.map_err(|e| e.to_string()), sent)
    };
    let (plain, with) = (
        "DELETE /projects/shop",
        "DELETE /projects/shop?delete_mailboxes=true",
    );
    // The input's end is what a script without the flag has.
    for typed in ["", "\n", "y\n", "shop2\n"] {
        let (r, sent) = go("shop", false, typed.as_bytes()).await;
        assert!(r.unwrap_err().contains("nothing was deleted"), "{typed:?}");
        assert_eq!(sent, [plain]);
    }
    let (r, sent) = go("shop", false, b"shop\n").await;
    assert_eq!((r, sent), (Ok(None), vec![plain.into(), with.into()]));
    let (r, sent) = go("shop", true, b"").await;
    assert_eq!((r, sent), (Ok(None), vec![with.into()]));
    // Another conflict isn't about mail, and a project without any is asked nothing.
    let (r, sent) = go("busy", false, b"busy\n").await;
    assert!(r.unwrap_err().ends_with("busy"));
    assert_eq!(sent.len(), 1);
    assert_eq!(go("plain", false, b"").await.0, Ok(None));
}

#[test]
fn a_project_without_approval_isnt_promised_its_mail_back() {
    assert!(now_off("off").contains("enable brings everything back"));
    assert!(now_off("revoked").contains("turned away"));
}

#[tokio::test]
async fn mail_is_deleted_only_while_off_and_once_the_name_is_typed() {
    for (plane, confirm, typed, sent) in [
        ("on", None, "shop\n", false),
        ("on", Some("shop"), "", false),
        ("off", None, "", false),
        ("off", None, "yes\n", false),
        ("off", Some("other"), "shop\n", false),
        ("off", None, "shop\n", true),
        ("revoked", Some("shop"), "", true),
    ] {
        let (api, seen) = server(plane).await;
        let at = At::new(&api, "shop");
        let confirm = confirm.map(String::from);
        let r = run_delete(&Client::new(), at, confirm, &mut typed.as_bytes()).await;
        assert_eq!(r.is_ok(), sent, "{plane} {typed:?}");
        let want: &[&str] = match sent {
            true => &[r#"DELETE /projects/shop/mail/plane {"confirm":"shop"}"#],
            false => &[],
        };
        assert_eq!(*seen.lock().unwrap(), want);
    }
}
