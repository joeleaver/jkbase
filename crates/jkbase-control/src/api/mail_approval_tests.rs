//! Mail approval API (MB2): admin-only grant and revoke, owner-scoped request and status, and a
//! tenant without approval can't add a mail domain.

use super::mail_outbound_tests::{admin, json, state, tenant};
use super::*;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};

fn note(n: &str) -> Json<ApprovalNoteBody> {
    Json(ApprovalNoteBody { note: n.into() })
}

#[tokio::test]
async fn only_an_admin_approves_and_revokes() {
    let st = state("appr-admin");
    let mut wrong = HeaderMap::new();
    wrong.insert("x-admin-token", "nope".parse().unwrap());
    for h in [HeaderMap::new(), wrong] {
        let (s, _) = json(
            admin_approve_mail(State(st.clone()), Path("a".into()), h.clone(), note("")).await,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) =
            json(admin_revoke_mail(State(st.clone()), Path("a".into()), h.clone(), note("")).await)
                .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = json(admin_list_mail_approvals(State(st.clone()), h).await).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }
    assert!(!st.store.mail_approved("a").unwrap());

    // Revoking what was never approved is a conflict, an unknown project a 404.
    let (s, _) =
        json(admin_revoke_mail(State(st.clone()), Path("a".into()), admin(), note("")).await).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) =
        json(admin_approve_mail(State(st.clone()), Path("zz".into()), admin(), note("")).await)
            .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, v) =
        json(admin_approve_mail(State(st.clone()), Path("a".into()), admin(), note("ok")).await)
            .await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("approved")));
    assert_eq!(
        (v["admin_note"].as_str(), v["tenant_id"].as_str()),
        (Some("ok"), Some("t1"))
    );
    let (s, v) =
        json(admin_revoke_mail(State(st.clone()), Path("a".into()), admin(), note("abuse")).await)
            .await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("revoked")));
    let (_, v) = json(admin_list_mail_approvals(State(st.clone()), admin()).await).await;
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert!(!st.store.mail_approved("a").unwrap());

    let long = "x".repeat(crate::store::MAX_APPROVAL_NOTE + 1);
    let (s, _) =
        json(admin_approve_mail(State(st.clone()), Path("a".into()), admin(), note(&long)).await)
            .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tenants_ask_and_see_only_their_own() {
    let st = state("appr-tenant");
    let (s, _) =
        json(get_mail_approval(State(st.clone()), tenant("t1"), Path("a".into())).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "nothing asked yet");
    // t2 can neither ask for nor see t1's project.
    let (s, _) = json(
        request_mail_approval(State(st.clone()), tenant("t2"), Path("a".into()), note("")).await,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v) = json(
        request_mail_approval(
            State(st.clone()),
            tenant("t1"),
            Path("a".into()),
            note("support"),
        )
        .await,
    )
    .await;
    assert_eq!(
        (s, v["state"].as_str()),
        (StatusCode::OK, Some("requested"))
    );
    let (s, _) =
        json(get_mail_approval(State(st.clone()), tenant("t2"), Path("a".into())).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = json(
        request_mail_approval(
            State(st.clone()),
            tenant("t1"),
            Path("a".into()),
            note("a\nb"),
        )
        .await,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    admin_approve_mail(State(st.clone()), Path("a".into()), admin(), note("secret")).await;
    let (_, v) =
        json(get_mail_approval(State(st.clone()), tenant("t1"), Path("a".into())).await).await;
    assert_eq!(v["state"], "approved");
    assert!(
        v.get("admin_note").is_none(),
        "the admin note is the admin's"
    );
}

#[tokio::test]
async fn an_unapproved_project_cannot_add_a_mail_domain() {
    let st = state("appr-add");
    let add = || async {
        json(
            add_mail_domain(
                State(st.clone()),
                tenant("t1"),
                HeaderMap::new(),
                Path("a".into()),
                Json(AddMailDomainRequest {
                    domain: "a.example.com".into(),
                }),
            )
            .await,
        )
        .await
    };
    let (s, v) = add().await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(v["error"].as_str().unwrap().contains("approval request"));
    request_mail_approval(State(st.clone()), tenant("t1"), Path("a".into()), note("")).await;
    assert_eq!(
        add().await.0,
        StatusCode::FORBIDDEN,
        "asking isn't approval"
    );
    admin_approve_mail(State(st.clone()), Path("a".into()), admin(), note("")).await;
    admin_revoke_mail(State(st.clone()), Path("a".into()), admin(), note("")).await;
    assert_eq!(
        add().await.0,
        StatusCode::FORBIDDEN,
        "nor is a revoked approval"
    );
}
