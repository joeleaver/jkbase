//! `GET /projects/{id}/slow-tier` through the real router. Every tenant is hostile: another
//! tenant's project answers exactly like a missing one (404, same body shape), so the route can't
//! confirm an id exists; the operator's token reads any project; a wrong token reads nothing.
//! And the figures are the project's own — budget, read cap, reads, ledger, stored bytes — priced
//! by the one price list.

use std::sync::Arc;
use std::time::Duration;

use jkbase_common::slow_tier::{self, EarlyDeleteRow, EstimateInputs, SlowTierSummary, TB};
use jkbase_control::api::{AppState, HookFuture, ObjectStoreHooks, SlowUsage, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    DEFAULT_QUOTA, EarlyDelete, LedgerOwner, Project, ProjectState, Store, month_start_epoch,
};

const ADMIN: &str = "admin-secret-for-this-test";

/// The object-store service's figures for `app` only; any other id (`broken` among them) is an
/// error, so a handler that asked about the wrong project would show no `stored` block.
struct Hooks;

const STORED: SlowUsage = SlowUsage {
    local_bytes: 9_000,
    moved_bytes: 3 * TB,
    pending_bytes: 1_000,
    objects: 7,
    pending_objects: 2,
    awaiting_release_bytes: 4_000,
    owner_in_force_bytes: 3 * TB + 1_000 + 500,
    owner_cap_bytes: 5 * TB,
};

impl ObjectStoreHooks for Hooks {
    fn evict(&self, _: &str) {}
    fn release_root<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> HookFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn slow_usage<'a>(&'a self, id: &'a str) -> HookFuture<'a, Result<SlowUsage, String>> {
        Box::pin(async move {
            if id == "app" {
                Ok(STORED)
            } else {
                Err(format!("unexpected project {id}"))
            }
        })
    }
}

fn tenant(store: &Store, id: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: id.to_string(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    token
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.to_string(),
            name: id.to_string(),
            tenant_id: Some(tenant.to_string()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
}

struct World {
    addr: std::net::SocketAddr,
    owner: String,
    other: String,
    store: Store,
    _dir: tempfile::TempDir,
}

async fn serve(hooks: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let deploy_dir = dir.path().join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let owner = tenant(&store, "t");
    let other = tenant(&store, "u");
    project(&store, "app", "t");
    // The same owner's other project: shares the owner's ledger, never `app`'s figures.
    project(&store, "sibling", "t");
    // The owner's project whose object-store figures fail to come back.
    project(&store, "broken", "t");
    project(&store, "theirs", "u");

    let mut state = AppState::new(
        store.clone(),
        LogStore::new(dir.path().join("logs")),
        deploy_dir,
    );
    state.admin_token = Some(ADMIN.to_string());
    if hooks {
        state.objectstore = Some(Arc::new(Hooks));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .expect("health request failed");
    World {
        addr,
        owner,
        other,
        store,
        _dir: dir,
    }
}

async fn get(
    w: &World,
    project: &str,
    token: Option<&str>,
    admin: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req =
        reqwest::Client::new().get(format!("http://{}/projects/{project}/slow-tier", w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(a) = admin {
        req = req.header("x-admin-token", a);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

/// Only the owner and the operator read it; anyone else gets what a missing project gets.
#[tokio::test]
async fn only_the_owner_or_the_operator_reads_a_projects_slow_tier() {
    let w = serve(true).await;
    assert_eq!(get(&w, "app", Some(&w.owner), None).await.0, 200);

    let (theirs, body) = get(&w, "theirs", Some(&w.owner), None).await;
    let (missing, missing_body) = get(&w, "no-such-project", Some(&w.owner), None).await;
    assert_eq!((theirs, missing), (404, 404));
    assert_eq!(
        body["error"].as_str().map(|s| s.replace("theirs", "X")),
        missing_body["error"]
            .as_str()
            .map(|s| s.replace("no-such-project", "X")),
        "a foreign project must be indistinguishable from a missing one"
    );
    assert!(body.get("estimate").is_none(), "no figures leak: {body}");

    // The other tenant can't read the owner's project either, even naming a wrong admin token.
    assert_eq!(get(&w, "app", Some(&w.other), None).await.0, 404);
    assert_eq!(get(&w, "app", Some(&w.other), Some("guess")).await.0, 404);
    assert_eq!(get(&w, "app", None, None).await.0, 401);

    // The operator reads any project, with any tenant's session.
    let (st, body) = get(&w, "app", Some(&w.other), Some(ADMIN)).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["project_id"], "app");
}

/// The project's own budget, cap, reads, ledger and stored bytes, and the estimate priced from
/// them by the one price list.
#[tokio::test]
async fn the_summary_carries_the_projects_own_figures_and_cost() {
    let w = serve(true).await;
    let now = auth::timestamp();
    let mut limits = DEFAULT_QUOTA;
    limits.slow_storage_bytes_max = 5 * TB;
    limits.slow_read_bytes_per_month = TB;
    w.store.set_quota("app", &limits).unwrap();
    w.store.add_slow_read_usage("app", now, TB / 4).unwrap();
    // Another project's reads and early deletes are not this one's.
    w.store.add_slow_read_usage("theirs", now, TB).unwrap();
    let written_at = now - 3_600;
    // `sibling`'s row sits in the same owner's ledger as `app`'s: only the per-project filter
    // keeps it out (`theirs`, under another owner, is kept out by the owner key alone).
    for (owner, project, seg, bytes) in [
        (LedgerOwner::Tenant("t"), "app", "seg-a", 500),
        (LedgerOwner::Tenant("t"), "sibling", "seg-s", 2 * TB),
        (LedgerOwner::Tenant("u"), "theirs", "seg-b", 7 * TB),
    ] {
        assert!(
            w.store
                .record_early_delete(
                    &EarlyDelete {
                        owner,
                        project_id: project,
                        segment_id: seg,
                        bytes,
                        written_at,
                    },
                    now,
                )
                .unwrap()
        );
    }

    let (st, body) = get(&w, "app", Some(&w.owner), None).await;
    assert_eq!(st, 200, "{body}");
    let s: SlowTierSummary = serde_json::from_value(body).unwrap();
    assert!(s.enabled);
    assert_eq!(s.budget_bytes, 5 * TB);
    assert_eq!(s.read_cap_bytes_per_month, TB);
    assert_eq!(s.read_bytes_month, TB / 4);
    let stored = s.stored.expect("the service's figures");
    assert_eq!(
        (
            stored.moved_bytes,
            stored.pending_bytes,
            stored.objects,
            stored.pending_objects
        ),
        (3 * TB, 1_000, 7, 2)
    );
    assert_eq!(
        stored.awaiting_release_bytes, 4_000,
        "the waiting window's local bytes are shown"
    );
    assert_eq!(stored.owner_cap_bytes, 5 * TB);
    assert_eq!(
        s.early_delete.bytes_in_force, 500,
        "only app's own row, not the same owner's sibling's"
    );
    assert_eq!(s.pricing, slow_tier::PRICING);
    assert_eq!(s.pricing.tb_bytes, 1_000_000_000_000);

    let month_start = month_start_epoch(now);
    assert_eq!(s.month_start, month_start);
    assert_eq!(s.month_end, month_start_epoch(month_start + 32 * 86_400));
    assert!(s.month_end > now && s.month_end - s.month_start >= 28 * 86_400);
    let rows = [EarlyDeleteRow {
        bytes: 500,
        written_at,
        expires_at: written_at + slow_tier::MIN_BILLED_SECS,
    }];
    // The awaiting bytes stay out of the slow estimate: they are billed as slow inside
    // `moved_bytes` already, and their local copy as standard storage, never a third time here.
    let want = slow_tier::estimate(&EstimateInputs {
        live_bytes: Some(3 * TB + 1_000),
        read_bytes: TB / 4,
        early_deletes: &rows,
        // The month estimate does not depend on `now` (only the ledger remainder does).
        now,
        month_start,
        month_end: s.month_end,
    });
    assert_eq!(s.estimate, want.0);
    assert_eq!(s.early_delete, want.1);
    let e = s.estimate.expect("an estimate with the stored figures");
    // A whole month of 3 TB is $36; a quarter TB read is $2.50; the sibling's 2 TB adds nothing.
    assert!(e.storage_micro_usd >= 36_000_000);
    assert!(e.early_delete_micro_usd < 1_000, "{e:?}");
    assert_eq!(e.reads_micro_usd, 2_500_000);
}

/// Budget 0 is the off state (the operator enables the tier); without an object-store service
/// `stored` and `estimate` are explicitly `null`, never invented zeros.
#[tokio::test]
async fn an_unenabled_project_says_so_and_no_service_means_no_figures() {
    let w = serve(false).await;
    let (st, body) = get(&w, "app", Some(&w.owner), None).await;
    assert_eq!(st, 200, "{body}");
    assert!(
        body["stored"].is_null() && body.get("stored").is_some(),
        "{body}"
    );
    assert!(
        body["estimate"].is_null() && body.get("estimate").is_some(),
        "{body}"
    );
    let s: SlowTierSummary = serde_json::from_value(body).unwrap();
    assert!(!s.enabled);
    assert_eq!((s.budget_bytes, s.read_cap_bytes_per_month), (0, 0));
}

/// The service is there but fails for this project: no stored figures and no estimate (a total
/// with $0 storage would read low), while the reads and the ledger, which don't need it, show.
#[tokio::test]
async fn failed_object_store_figures_leave_out_the_estimate() {
    let w = serve(true).await;
    let now = auth::timestamp();
    w.store.add_slow_read_usage("broken", now, TB).unwrap();
    assert!(
        w.store
            .record_early_delete(
                &EarlyDelete {
                    owner: LedgerOwner::Tenant("t"),
                    project_id: "broken",
                    segment_id: "seg-x",
                    bytes: 900,
                    written_at: now - 60,
                },
                now,
            )
            .unwrap()
    );
    let (st, body) = get(&w, "broken", Some(&w.owner), None).await;
    assert_eq!(st, 200, "{body}");
    assert!(
        body["stored"].is_null() && body.get("stored").is_some(),
        "{body}"
    );
    assert!(
        body["estimate"].is_null() && body.get("estimate").is_some(),
        "{body}"
    );
    let s: SlowTierSummary = serde_json::from_value(body).unwrap();
    assert_eq!(s.read_bytes_month, TB);
    assert_eq!(s.early_delete.bytes_in_force, 900);
}
