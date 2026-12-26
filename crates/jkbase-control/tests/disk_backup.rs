//! Disk backups through the real router: who may turn them on, at which price, and that a server
//! which doesn't offer them neither says a word of them nor lets anyone turn them on.

use std::sync::Arc;

use jkbase_common::backup::BackupSummary;
use jkbase_common::disk_backup::{DiskAttempt, DiskBackup, DiskCopyFailure, PRICING};
use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, test_support};
use serde_json::json;

const ADMIN: &str = "admin-secret-for-this-test";

struct World {
    addr: std::net::SocketAddr,
    store: Store,
    owner: String,
    other: String,
    dir: tempfile::TempDir,
}

fn tenant(store: &Store, id: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: id.into(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.into(),
            name: "default".into(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    token
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
        })
        .unwrap();
}

/// `app` has a data disk, `bare` none, `db` only a dedicated database's.
async fn world(offered: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join("hosting")).unwrap();
    std::fs::create_dir_all(data.join("data-disks")).unwrap();
    for name in ["app.img", "db.db.img"] {
        std::fs::write(data.join("data-disks").join(name), vec![1u8; 4 << 20]).unwrap();
    }
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let (owner, other) = (tenant(&store, "t"), tenant(&store, "u"));
    for id in ["app", "bare", "db"] {
        project(&store, id, "t");
    }
    let addr = serve(&store, dir.path(), offered).await;
    World {
        addr,
        store,
        owner,
        other,
        dir,
    }
}

async fn serve(store: &Store, dir: &std::path::Path, offered: bool) -> std::net::SocketAddr {
    let logs = LogStore::new(dir.join("logs"));
    let mut state = AppState::new(store.clone(), logs, dir.join("data/hosting"));
    state.admin_token = Some(ADMIN.into());
    state.disk_backups_offered = offered.into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".into());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

impl World {
    async fn post(
        &self,
        token: &str,
        admin: bool,
        id: &str,
        body: serde_json::Value,
    ) -> (u16, String) {
        let url = format!("http://{}/projects/{id}/backup/disk", self.addr);
        let mut req = reqwest::Client::new().post(url).bearer_auth(token);
        if admin {
            req = req.header("x-admin-token", ADMIN);
        }
        let r = req.json(&body).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn get(&self) -> serde_json::Value {
        let url = format!("http://{}/projects/app/backup", self.addr);
        let req = reqwest::Client::new().get(url).bearer_auth(&self.owner);
        req.send().await.unwrap().json().await.unwrap()
    }

    fn is_on(&self, id: &str) -> bool {
        let p = self.store.get_project(id).unwrap().unwrap();
        self.store.disk_backup_on(&p).unwrap().is_some()
    }
}

fn on() -> serde_json::Value {
    json!({ "enabled": true, "micro_usd_per_gb_month": PRICING.micro_usd_per_gb_month })
}

/// The switch is off unless something sets it, and then nobody, the operator included, sees disk
/// backups or turns them on; the summary is as it was, the disk named as in no backup.
#[tokio::test]
async fn not_offered_they_do_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("x.redb")).unwrap();
    let fresh = AppState::new(s, LogStore::new(dir.path().join("l")), dir.path().into());
    assert!(!fresh.disk_backups_offered.into_inner());

    let w = world(false).await;
    for admin in [false, true] {
        for body in [on(), json!({ "enabled": false })] {
            let (status, text) = w.post(&w.owner, admin, "app", body).await;
            assert_eq!(status, 404);
            assert!(text.contains("doesn't offer disk backups"), "{text}");
        }
    }
    assert!(!w.is_on("app"));
    let s = w.get().await;
    assert!(s.get("disk").is_none(), "{s}");
    assert_eq!(s["items"], json!([]));
    assert_eq!(s["not_covered"], json!(["mail", "disk"]));
}

#[tokio::test]
async fn the_owner_or_the_operator_and_nobody_else() {
    let w = world(true).await;
    let git = auth::generate_git_token();
    for (token, want) in [(&w.other, 404), (&git, 401)] {
        assert_eq!(w.post(token, false, "app", on()).await.0, want);
    }
    assert_eq!(w.post(&w.other, false, "gone", on()).await.0, 404);
    assert!(!w.is_on("app"));
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    assert!(w.is_on("app"));
    let off = json!({ "enabled": false });
    assert_eq!(w.post(&w.other, false, "app", off.clone()).await.0, 404);
    assert!(w.is_on("app"));
    assert_eq!(w.post(&w.other, true, "app", off).await.0, 200);
    assert!(!w.is_on("app"));
}

/// Nobody agrees to a price they weren't shown, also if it is on already, as an off may land first;
/// nor pays for a disk that isn't there.
#[tokio::test]
async fn on_needs_the_price_and_a_disk() {
    let w = world(true).await;
    let old = json!({ "enabled": true, "micro_usd_per_gb_month": 1 });
    for body in [json!({ "enabled": true }), old.clone()] {
        assert_eq!(w.post(&w.owner, false, "app", body).await.0, 409);
    }
    assert_eq!(w.post(&w.owner, false, "app", json!({})).await.0, 422);
    for id in ["bare", "db"] {
        let (status, text) = w.post(&w.owner, false, id, on()).await;
        assert_eq!(status, 409, "{id}");
        assert!(text.contains("no data disk"), "{text}");
        assert!(!w.is_on(id));
    }
    assert!(!w.is_on("app"));
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    for (body, want) in [(json!({ "enabled": true }), 409), (old, 409), (on(), 200)] {
        assert_eq!(w.post(&w.owner, false, "app", body).await.0, want);
        assert!(w.is_on("app"));
    }
}

/// Once on, the price agreed to is the one shown, billed and to be named; off again, today's.
#[tokio::test]
async fn the_price_agreed_to_stays() {
    let w = world(true).await;
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    let p = w.store.get_project("app").unwrap().unwrap();
    let g = p.generation.clone().unwrap();
    let item = w.store.disk_backup_item("app", &g).unwrap().unwrap();
    test_support::edit_backup_item(&w.store, &item, |i| {
        i.agreed_micro_usd_per_gb_month = Some(100_000)
    });
    let shown =
        |v: &serde_json::Value| -> DiskBackup { serde_json::from_value(v.clone()).unwrap() };
    let d = shown(&w.get().await["disk"]);
    let month = d.bytes_in_use.unwrap().div_ceil(10_000);
    assert_eq!(d.pricing.micro_usd_per_gb_month, 100_000);
    assert_eq!(d.full_month_micro_usd, Some(month));
    assert!(d.cost.unwrap().month_micro_usd <= month);
    let same = json!({ "enabled": true, "micro_usd_per_gb_month": 100_000 });
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 409);
    assert_eq!(w.post(&w.owner, false, "app", same.clone()).await.0, 200);
    let off = json!({ "enabled": false });
    let (_, body) = w.post(&w.owner, false, "app", off).await;
    let d = shown(&serde_json::from_str(&body).unwrap());
    assert_eq!((d.enabled, d.pricing), (false, PRICING));
    assert_eq!(w.post(&w.owner, false, "app", same).await.0, 409);
}

#[tokio::test]
async fn the_summary_tells_price_size_and_cost() {
    let w = world(true).await;
    let read = |v: serde_json::Value| serde_json::from_value::<BackupSummary>(v).unwrap();
    let before = read(w.get().await);
    assert_eq!(before.not_covered, ["mail", "disk"]);
    let d = before.disk.unwrap();
    let used = d.bytes_in_use.unwrap();
    assert!((4 << 20..64 << 20).contains(&used), "{used}");
    assert_eq!((d.offered, d.enabled, d.has_disk), (true, false, true));
    assert_eq!((d.since_unix, d.cost, d.pricing), (None, None, PRICING));
    let month = (u128::from(used) * 300_000).div_ceil(1_000_000_000) as u64;
    assert_eq!(d.full_month_micro_usd, Some(month));

    let (status, body) = w.post(&w.owner, false, "app", on()).await;
    assert_eq!(status, 200);
    let after = read(w.get().await);
    assert_eq!(after.disk, Some(serde_json::from_str(&body).unwrap()));
    let d = after.disk.unwrap();
    assert!(d.enabled && d.since_unix.is_some());
    let cost = d.cost.unwrap();
    assert_eq!(cost.so_far_micro_usd, 0, "no copy yet, no charge");
    assert!((1..=month).contains(&cost.month_micro_usd));
    assert_eq!(after.not_covered, ["mail"]);
    assert_eq!(after.items.len(), 1);
    assert_eq!(after.items[0].kind, "disk");
    assert_eq!(after.items[0].nightly, None, "never called backed up yet");
}

/// If the operator stops offering them, whoever has them on can still see that and turn them off,
/// at no price; then there is nothing left to see, nor a way back.
#[tokio::test]
async fn withdrawn_they_can_only_be_turned_off() {
    let mut w = world(true).await;
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    w.addr = serve(&w.store, w.dir.path(), false).await;
    let d: DiskBackup = serde_json::from_value(w.get().await["disk"].clone()).unwrap();
    assert_eq!((d.offered, d.enabled), (false, true));
    assert_eq!((d.cost, d.full_month_micro_usd), (None, None));
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 404);
    assert!(w.is_on("app"));
    let (status, body) = w
        .post(&w.owner, false, "app", json!({ "enabled": false }))
        .await;
    assert_eq!(status, 200);
    let d: DiskBackup = serde_json::from_str(&body).unwrap();
    assert_eq!((d.enabled, d.since_unix), (false, None));
    assert!(!w.is_on("app") && w.get().await.get("disk").is_none());
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 404);
}

/// How the last try at a copy ended is the owner's to see while they are on; turned off it is gone,
/// and nothing is kept for the retired item.
#[tokio::test]
async fn the_last_try_is_shown_while_on() {
    let w = world(true).await;
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    let p = w.store.get_project("app").unwrap().unwrap();
    // As a copy does, so that the item stays when retired.
    let generation = p.generation.as_deref().unwrap();
    let item = w.store.disk_backup_item("app", generation).unwrap().unwrap();
    assert!(w.get().await["disk"].get("last_attempt").is_none());
    let attempt = DiskAttempt {
        at_unix: 7,
        failed: Some(DiskCopyFailure::NoRoom),
    };
    w.store.note_disk_attempt(&item, attempt).unwrap();
    let want = json!({ "at_unix": 7, "failed": "no-room" });
    assert_eq!(w.get().await["disk"]["last_attempt"], want);

    let off = json!({ "enabled": false });
    let (status, body) = w.post(&w.owner, false, "app", off).await;
    assert_eq!(status, 200);
    assert!(!body.contains("last_attempt"), "{body}");
    let late = DiskAttempt {
        at_unix: 9,
        failed: None,
    };
    w.store.note_disk_attempt(&item, late).unwrap();
    let row = w.store.get_backup_item(&item).unwrap().unwrap();
    assert_eq!(row.last_attempt, Some(attempt));
    assert_eq!(w.post(&w.owner, false, "app", on()).await.0, 200);
    assert!(w.get().await["disk"].get("last_attempt").is_none());
}
