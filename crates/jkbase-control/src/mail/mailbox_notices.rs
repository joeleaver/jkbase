//! Mail that waits for managed mailboxes: its time, and the notices to its owners. The rules are
//! the store's (`store::mailbox_age`, `store::mailbox_notices`); here is what calls them. The loop
//! runs only where the server can have mailboxes; the edge may ask in any case and gets nothing.

use super::edge::{EdgeState, blocking, report};
use super::provision::MailProvider;
use crate::store::Store;
use anyhow::Result;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jkbase_common::mail_notice::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How often all of it is looked at. What passes between the last time and a restart isn't counted.
const EVERY: Duration = Duration::from_secs(600);
/// Most notices one lease hands the edge.
const MAX_LEASE: u32 = 20;

/// Count the time, set aside and delete what is due, and have the notices ready. For ever.
pub async fn mailbox_age_loop(store: Store, provider: Arc<dyn MailProvider>) {
    let mut last = Instant::now();
    loop {
        tokio::time::sleep(EVERY).await;
        // The machine's running time, not the date.
        let passed = last.elapsed().as_secs();
        last = Instant::now();
        if let Err(e) = prepare_tenant(&store, provider.as_ref()).await {
            tracing::error!(error = %e, "no notices about held mail: the provider has no tenant for them");
        }
        let s = store.clone();
        match tokio::task::spawn_blocking(move || pass(&s, passed, crate::auth::timestamp())).await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "looking at mail that waits failed"),
            Err(e) => tracing::error!(error = %e, "looking at mail that waits panicked"),
        }
    }
}

/// One round, `passed` seconds after the last. One project's trouble is only its own.
pub fn pass(store: &Store, passed: u64, now: u64) -> Result<()> {
    store.mailbox_time_passed(passed)?;
    for plane in store.list_mailbox_planes()? {
        let (id, project) = (&plane.mbx_id, &plane.project_id);
        match store.age_mailbox_copies(id, now) {
            Ok(a) if a.set_aside > 0 || a.deleted > 0 => {
                tracing::warn!(%project, set_aside = a.set_aside, deleted = a.deleted,
                    "mail that couldn't be delivered to mailboxes");
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(%project, error = %e, "held mail can't be looked at");
                continue;
            }
        }
        if let Err(e) = store.note_mailbox_news(id, now) {
            tracing::error!(%project, error = %e, "no notice about held mail can be made");
        }
    }
    Ok(())
}

/// jkbase's own tenant at the provider, once its confirmation identity is there.
pub(super) async fn prepare_tenant(store: &Store, provider: &dyn MailProvider) -> Result<()> {
    let s = store.clone();
    let identity = tokio::task::spawn_blocking(move || s.get_platform_mail_identity()).await??;
    let Some(i) = identity.filter(|i| i.provider_ready && !i.notices_ready) else {
        return Ok(());
    };
    provider.ensure_tenant(NOTICE_TENANT).await?;
    provider.associate(NOTICE_TENANT, &i.domain).await?;
    let (s, key) = (store.clone(), i.key.public_spki_b64.clone());
    tokio::task::spawn_blocking(move || s.mark_mailbox_notices_ready(&key)).await?
}

pub(super) fn notice_routes() -> Router<Arc<EdgeState>> {
    Router::new()
        .route(PATH_NOTICE_LEASE, post(lease))
        .route(PATH_NOTICE_SUBMITTED, post(submitted))
        .route(PATH_NOTICE_FAILED, post(failed))
}

async fn lease(State(st): State<Arc<EdgeState>>, Json(req): Json<NoticeLeaseRequest>) -> Response {
    let s = st.clone();
    let max = req.max.min(MAX_LEASE) as usize;
    let items = blocking("notice lease", move || {
        s.store
            .lease_mailbox_notices(max, &s.mail_suffix, (s.now)())
    });
    match items.await {
        Ok(items) => Json(NoticeLease { items }).into_response(),
        Err(r) => r,
    }
}

async fn submitted(State(st): State<Arc<EdgeState>>, Json(r): Json<NoticeSubmitted>) -> Response {
    let sent = blocking("notice submitted", move || {
        st.store
            .mailbox_notice_sent(&r.notice_id, &r.provider_message_id)
    });
    sent.await.map_or_else(|r| r, report)
}

async fn failed(State(st): State<Arc<EdgeState>>, Json(r): Json<NoticeFailed>) -> Response {
    let failed = blocking("notice failed", move || {
        st.store.mailbox_notice_failed(&r.notice_id, r.permanent)
    });
    failed.await.map_or_else(|r| r, report)
}
