use super::super::mail_outbound_tests::{json, tenant};
use super::super::mailboxes_tests::ready;
use super::*;
use serde_json::Value;
use tower::ServiceExt;

const ROOM: u64 = 2 * jkbase_common::mailbox::MAIL_VM_SHARE_MIB as u64;
const OLD: &str = "mail-replaced-m-1.img";

fn none(_: &FsPath) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
}

fn busy(_: &FsPath) -> anyhow::Result<Vec<String>> {
    Ok(vec!["/dev/loop7".into()])
}

/// A project with a mail disk, and one a restore replaced.
fn machine(tag: &str, users: DiskUsers) -> Arc<AppState> {
    let mut st = Arc::into_inner(ready(tag, true)).unwrap();
    st.admin_token = Some("op".into());
    st.disk_users = Default::default();
    st.disk_users.set(users).unwrap();
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    let st = Arc::new(st);
    std::fs::create_dir_all(live(&st).parent().unwrap()).unwrap();
    std::fs::create_dir_all(own(&st)).unwrap();
    std::fs::write(live(&st), b"live").unwrap();
    std::fs::write(mark(&st), "m").unwrap();
    std::fs::write(own(&st).join(OLD), b"old").unwrap();
    st
}

fn live(st: &AppState) -> std::path::PathBuf {
    data_disk_image(data_dir(st), "a", VmRole::Mail)
}

fn mark(st: &AppState) -> std::path::PathBuf {
    live(st).with_extension("mbx")
}

fn own(st: &AppState) -> std::path::PathBuf {
    data_dir(st).join(kept_mail_disks::ROOT).join("a")
}

async fn ask(st: &Arc<AppState>, token: &str, name: &str) -> (StatusCode, Value) {
    let app = super::super::mailboxes::routes().layer(tenant("t1"));
    let req = axum::http::Request::builder()
        .method("DELETE")
        .uri(format!("/admin/mail/planes/a/kept-disks/{name}"))
        .header("X-Admin-Token", token)
        .body(axum::body::Body::empty())
        .unwrap();
    json(app.with_state(st.clone()).oneshot(req).await.unwrap()).await
}

#[tokio::test]
async fn one_is_given_up_by_name_and_may_be_again() {
    let st = machine("kept-gone", none);
    assert_eq!(kept(&st, "a").unwrap()[0].name, OLD);
    assert_eq!(ask(&st, "no", OLD).await.0, StatusCode::NOT_FOUND);
    // An app's, the record of whose it is, and no name at all.
    std::fs::write(own(&st).join("replaced-1.img"), b"app").unwrap();
    for name in ["replaced-1.img", "owner.json", "mail-replaced-..%2F..%2Fx"] {
        let (s, v) = ask(&st, "op", name).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{name}: {v}");
    }
    let (s, v) = ask(&st, "op", OLD).await;
    assert_eq!((s, &v["deleted"]), (StatusCode::OK, &Value::Bool(true)));
    assert!(!own(&st).join(OLD).exists() && live(&st).exists());
    assert!(own(&st).join("replaced-1.img").exists());
    let (s, v) = ask(&st, "op", OLD).await;
    assert_eq!((s, &v["deleted"]), (StatusCode::OK, &Value::Bool(false)));
}

async fn refused(st: &Arc<AppState>, says: &str) {
    let (s, v) = ask(st, "op", OLD).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains(says), "{v}");
    assert!(own(st).join(OLD).exists());
}

#[tokio::test]
async fn not_while_it_may_be_needed() {
    refused(&machine("kept-busy", busy), "/dev/loop7").await;

    let st = machine("kept-marked", none);
    std::fs::write(mark(&st), "m\n{not to be read").unwrap();
    refused(&st, "isn't finished").await;

    let st = machine("kept-held", none);
    let p = st.store.mailbox_plane("a").unwrap().unwrap();
    st.store
        .hold_restored_mail("a", &p.mbx_id, 7, 5, 9)
        .unwrap();
    refused(&st, "isn't finished").await;
    let v = serde_json::to_value(super::super::mailboxes::admin_status_for_test(&st, "a")).unwrap();
    assert_eq!(v["restore_unfinished"]["taken_unix"], 5);
    assert_eq!(v["kept_disks"][0]["mib"], 1);

    let st = machine("kept-lost", none);
    std::fs::remove_file(live(&st)).unwrap();
    refused(&st, "the last there is").await;

    // A second name of the disk in use.
    let st = machine("kept-live", none);
    std::fs::remove_file(own(&st).join(OLD)).unwrap();
    std::fs::hard_link(live(&st), own(&st).join(OLD)).unwrap();
    refused(&st, "has now").await;

    let mut st = Arc::into_inner(machine("kept-unknown", none)).unwrap();
    st.disk_users = Default::default();
    let (s, _) = ask(&Arc::new(st), "op", OLD).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}
