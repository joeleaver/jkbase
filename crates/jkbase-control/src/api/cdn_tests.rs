use super::mail_outbound_tests::{json, tenant};
use super::*;
use crate::cdn::{Cdn, FilesAddress};
use crate::store::{CdnHold, ProjectState};
use jkbase_cdn::Certificate;
use jkbase_cdn::stand_in::StandIn;
use jkbase_common::cdn::GB;
use serde_json::{Value, json as js};
use tower::ServiceExt;

struct Site {
    state: Arc<AppState>,
    bunny: Arc<StandIn>,
    _dir: tempfile::TempDir,
}

/// None that is ready.
struct NoFilesAddress;

#[async_trait::async_trait]
impl FilesAddress for NoFilesAddress {
    async fn hostname(&self, _: &str) -> Result<String, String> {
        Err("the files address is not there".into())
    }
    async fn certificate(&self, _: &str) -> Result<Certificate, String> {
        Err("the files address is not there".into())
    }
    async fn point_at_zone(&self, _: &str, _: &str) -> Result<(), String> {
        Err("the files address is not there".into())
    }
    async fn point_away(&self, _: &str) -> Result<bool, String> {
        Err("the files address is not there".into())
    }
}

/// Project `a` of tenant `t1`; the admin's token is `op`.
fn site(cdn: bool) -> Site {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let p = Project {
        id: "a".into(),
        name: "a".into(),
        tenant_id: Some("t1".into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: vec![],
        generation: None,
    };
    store.create_project(&p).unwrap();
    store.cdn_use_mark(&dir.path().join("mark"), 1).unwrap();
    let bunny = Arc::new(StandIn::default());
    bunny.add_zone(11);
    let logs = LogStore::new(dir.path().join("logs"));
    let mut state = AppState::new(store.clone(), logs, dir.path().join("hosting"));
    state.admin_token = Some("op".into());
    let files = Arc::new(NoFilesAddress);
    let made = || Arc::new(Cdn::new(store, bunny.clone(), files, "origin.test".into()));
    state.cdn = cdn.then(made);
    Site {
        state: Arc::new(state),
        bunny,
        _dir: dir,
    }
}

impl Site {
    async fn ask(&self, who: &str, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let (tenant_id, token) = who.split_once(':').unwrap_or((who, ""));
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("X-Admin-Token", token)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = cdn::routes().layer(tenant(tenant_id));
        json(
            app.with_state(self.state.clone())
                .oneshot(req)
                .await
                .unwrap(),
        )
        .await
    }
}

#[tokio::test]
async fn only_the_admin_sets_and_only_the_owner_sees() {
    let s = site(true);
    let budget = js!({"bytes_per_month": 2000 * GB});
    let calls = [
        ("PUT", "/projects/a/cdn/budget", budget.clone()),
        ("PUT", "/projects/a/cdn/switch", js!({"on": true})),
        ("GET", "/cdn/zones", Value::Null),
        ("POST", "/cdn/zones", js!({"zone_ids": [11]})),
        ("POST", "/cdn/zones/11/set-aside", Value::Null),
        ("POST", "/cdn/resume", Value::Null),
    ];
    for (method, uri, body) in calls {
        // The project's owner too.
        for who in ["t1", "t1:no", "t2"] {
            let (status, _) = s.ask(who, method, uri, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who} {method} {uri}");
        }
    }
    let get = "/projects/a/cdn";
    assert_eq!(s.ask("t2", "GET", get, Value::Null).await.0, 404);
    let (status, v) = s.ask("t1", "GET", get, Value::Null).await;
    assert_eq!((status, &v["budget_bytes"]), (StatusCode::OK, &js!(0)));
    assert_eq!(v["state"], "off");
    assert_eq!(s.ask("op:op", "GET", get, Value::Null).await.0, 200);
    assert_eq!(
        s.ask("t:op", "PUT", "/projects/x/cdn/budget", budget)
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn an_admin_fills_the_pool_budgets_and_switches() {
    let s = site(true);
    let on = js!({"on": true});
    let switch = "/projects/a/cdn/switch";
    assert_eq!(s.ask("t:op", "PUT", switch, on.clone()).await.0, 409);
    let budget = |n: Value| js!({"bytes_per_month": n});
    let put = "/projects/a/cdn/budget";
    for bad in [js!(-1), js!("2TB"), js!(1.5), Value::Null] {
        let (status, _) = s.ask("t:op", "PUT", put, budget(bad)).await;
        assert!(status.is_client_error());
    }
    let (_, v) = s.ask("t:op", "PUT", put, budget(js!(3000 * GB))).await;
    assert_eq!(
        (&v["in_force"], &v["budget_bytes"]),
        (&js!(true), &js!(3000 * GB))
    );
    let (status, v) = s.ask("t:op", "PUT", switch, on.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(v["error"].as_str().unwrap().contains("no CDN zone is free"));
    let zones = |ids: Value| js!({"zone_ids": ids});
    assert_eq!(
        s.ask("t:op", "POST", "/cdn/zones", zones(js!([]))).await.0,
        400
    );
    let (_, v) = s.ask("t:op", "POST", "/cdn/zones", zones(js!([11]))).await;
    assert_eq!(v["free"], 1);
    assert_eq!(
        s.ask("t:op", "POST", "/cdn/zones", zones(js!([11])))
            .await
            .0,
        409
    );
    let (_, v) = s.ask("t:op", "PUT", switch, on).await;
    assert_eq!(v["state"], "setting_up");
    assert!(v["waiting_for"].as_str().unwrap().contains("files address"));
}

#[tokio::test]
async fn without_a_provider_it_is_off_and_no_zone_is_forgotten() {
    let s = site(false);
    let (_, v) = s.ask("t1", "GET", "/projects/a/cdn", Value::Null).await;
    assert_eq!(v["offered"], false);
    let on = js!({"on": true});
    assert_eq!(
        s.ask("t:op", "PUT", "/projects/a/cdn/switch", on).await.0,
        503
    );
    let budget = js!({"bytes_per_month": 5});
    let set = |s: Site| async move {
        let (_, v) = s.ask("t:op", "PUT", "/projects/a/cdn/budget", budget).await;
        (s, v)
    };
    // No zone, so a delete has nothing to wait for.
    let done = Ok(crate::cdn::Retired::Done);
    assert_eq!(cdn::finish_retiring(&s.state, "a").await, done);
    let store = s.state.store.clone();
    store.cdn_add_zone(11, 1).unwrap();
    store.cdn_set_budget("a", 5, 0, 1).unwrap();
    store.cdn_take_zone("a", 1).unwrap().unwrap();
    let (s, v) = set(s).await;
    assert_eq!(v["in_force"], false);
    store.tombstone_project("a").unwrap();
    assert!(cdn::finish_retiring(&s.state, "a").await.is_err());
    // Nor after a restore, for a project without one.
    store.cdn_add_zone(12, 1).unwrap();
    store.cdn_use_mark(&s._dir.path().join("none"), 1).unwrap();
    assert!(matches!(store.cdn_hold(), Ok(CdnHold::Restored { .. })));
    assert_eq!(cdn::finish_retiring(&s.state, "b").await, done);
    assert!(cdn::finish_retiring(&s.state, "a").await.is_err());
}

/// The whole delete: the id stays taken until the zone is out of use.
#[tokio::test]
async fn a_delete_holds_the_name_until_its_zone_is_out_of_use() {
    let s = site(true);
    let store = &s.state.store;
    store.cdn_add_zone(11, 1).unwrap();
    store.cdn_set_budget("a", 5, 0, 1).unwrap();
    store.cdn_take_zone("a", 1).unwrap().unwrap();
    s.bunny.down();
    let (_, a) = store.cdn_zone_of("a").unwrap().unwrap();
    // As if it had been set up as far as this.
    store
        .cdn_change(11, &a.owner, |a| {
            (a.phase, a.checked) = (crate::store::CdnPhase::SettingUp, true)
        })
        .unwrap();
    store.tombstone_project("a").unwrap();
    assert_eq!(retry_pending_project_deletes(&s.state).await, 1);
    assert!(store.get_project_tombstone("a").unwrap().is_some());
    s.bunny.mend();
    assert_eq!(retry_pending_project_deletes(&s.state).await, 0);
    assert!(store.get_project_tombstone("a").unwrap().is_none());
    // It never had a name, so nothing had to wait for DNS.
}

/// A zone's damaged record holds the name of the project it belongs to, on a server with or without
/// a provider key, and nobody else's.
#[tokio::test]
async fn a_damaged_zone_holds_only_its_own_projects_name() {
    let s = site(false);
    let store = &s.state.store;
    let mut b = store.get_project("a").unwrap().unwrap();
    (b.id, b.name) = ("b".into(), "b".into());
    store.create_project(&b).unwrap();
    store.cdn_add_zone(11, 1).unwrap();
    store.cdn_set_budget("a", 5, 0, 1).unwrap();
    store.cdn_take_zone("a", 1).unwrap().unwrap();
    store.damage_cdn_zone(11);
    store.tombstone_project("a").unwrap().unwrap();
    store.tombstone_project("b").unwrap().unwrap();
    assert_eq!(retry_pending_project_deletes(&s.state).await, 1);
    assert!(store.get_project_tombstone("a").unwrap().is_some());
    assert!(store.get_project_tombstone("b").unwrap().is_none());
    let told = crate::cdn::alarms_told(store, false, auth::timestamp());
    assert!(told.iter().any(|l| l.contains("damaged")), "{told:?}");

    let aside = |q: &str| format!("/cdn/zones/11/set-aside{q}");
    let (status, _) = s.ask("t:op", "POST", &aside(""), Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let by_hand = aside("?checked_by_hand=true");
    let (status, _) = s.ask("t:op", "POST", &by_hand, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry_pending_project_deletes(&s.state).await, 0);
}
