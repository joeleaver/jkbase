//! Exports by the routes as they are served, over a stand-in for the server that makes them: whose
//! they are, and what is said when there is none.

use super::mailbox_access_tests::{with_jo, with_jo_not_made};
use super::mailboxes_tests::call;
use super::*;
use crate::store::{ExportState, MailboxExport, NewExport};
use serde_json::{Value, json as j};

const PATH: &str = "/projects/a/mail/mailboxes/jo@a.example/export";

/// Writes them down, and makes none.
struct Writes(Store);

#[async_trait::async_trait]
impl MailExport for Writes {
    async fn begin(self: Arc<Self>, what: ExportRequest) -> Result<MailboxExport, ExportNotBegun> {
        if what.bucket != "b" {
            return Err(ExportNotBegun::NoBucket);
        }
        let new = NewExport {
            project_id: &what.project_id,
            tenant_id: &what.tenant_id,
            mailbox_id: &what.mailbox_id,
            id: "export-1",
            bucket: &what.bucket,
            key: &format!("{}.tar", what.address),
        };
        let row = self.0.begin_mailbox_export(new, 7).unwrap();
        row.map_err(ExportNotBegun::Refused)
    }
}

fn set(st: &Arc<AppState>) {
    let writes = Arc::new(Writes(st.store.clone()));
    assert!(st.mail_exports.set(writes).is_ok());
}

async fn ask(st: &Arc<AppState>, who: &str, method: &str, body: Value) -> (u16, Value) {
    let (s, v) = call(st, who, method, PATH, body).await;
    (s.as_u16(), v)
}

fn says(v: &Value) -> &str {
    v["error"].as_str().unwrap()
}

#[tokio::test]
async fn an_export_is_begun_and_its_state_told() {
    let (st, _) = with_jo("mbx-export").await;
    set(&st);
    assert_eq!(ask(&st, "t1", "GET", j!({})).await, (200, Value::Null));
    let (code, begun) = ask(&st, "t1", "POST", j!({"bucket": "b"})).await;
    assert_eq!((code, &begun["state"]), (202, &j!("waiting")));
    assert_eq!(begun["key"], "jo@a.example.tar");
    assert_eq!(begun["includes"], j!(["letters", "calendars", "contacts"]));
    for count in ["letters", "events", "contacts"] {
        assert_eq!(begun[count], Value::Null, "nothing is there yet");
    }
    assert_eq!(ask(&st, "t1", "GET", j!({})).await, (200, begun));
    let (code, again) = ask(&st, "t1", "POST", j!({"bucket": "b"})).await;
    assert_eq!(code, 409);
    assert!(says(&again).contains("waiting already"), "{again}");
    let row = st.store.unsettled_mailbox_exports().unwrap().remove(0);
    let done = |r: &mut MailboxExport| {
        r.state = ExportState::Done;
        (r.letters, r.events, r.contacts) = (3, 2, 1);
    };
    st.store.step_mailbox_export(&row, done).unwrap();
    let (_, now) = ask(&st, "t1", "GET", j!({})).await;
    assert_eq!((&now["state"], &now["letters"]), (&j!("done"), &j!(3)));
    assert_eq!((&now["events"], &now["contacts"]), (&j!(2), &j!(1)));
}

#[tokio::test]
async fn nobody_exports_anothers_mailbox_or_hears_of_it() {
    let (st, _) = with_jo("mbx-export-other").await;
    set(&st);
    for method in ["GET", "POST"] {
        let (code, v) = ask(&st, "t2", method, j!({"bucket": "b"})).await;
        assert_eq!(code, 404, "{v}");
    }
    assert!(st.store.unsettled_mailbox_exports().unwrap().is_empty());
}

#[tokio::test]
async fn a_refusal_says_why() {
    let (st, _) = with_jo("mbx-export-no").await;
    let body = || j!({"bucket": "b"});
    // Nobody there to make one.
    assert_eq!(ask(&st, "t1", "POST", body()).await.0, 503);
    set(&st);
    let (code, v) = ask(&st, "t1", "POST", j!({"bucket": "c"})).await;
    assert_eq!((code, says(&v)), (404, "the project has no such bucket"));
    let jo = "/projects/a/mail/mailboxes/jo@a.example";
    call(&st, "t1", "PATCH", jo, j!({"suspended": true})).await;
    let (code, v) = ask(&st, "t1", "POST", body()).await;
    assert!(code == 409 && says(&v).contains("suspended"), "{code} {v}");
    call(&st, "t1", "PATCH", jo, j!({"suspended": false})).await;
    st.store.delete_mail_approval("a").unwrap();
    let (code, v) = ask(&st, "t1", "POST", body()).await;
    assert!(code == 403 && says(&v).contains("approv"), "{code} {v}");
    let (st, _) = with_jo_not_made("mbx-export-new").await;
    set(&st);
    let (code, v) = ask(&st, "t1", "POST", body()).await;
    assert!(
        code == 503 && says(&v).contains("still making"),
        "{code} {v}"
    );
}

/// Off as a whole, nothing begins even if somebody could do it.
#[tokio::test]
async fn nothing_is_exported_while_mailboxes_are_off() {
    let (st, servers) = with_jo("mbx-export-off").await;
    set(&st);
    drop(servers);
    let mut inner = Arc::into_inner(st).unwrap();
    inner.mailboxes = false;
    let st = Arc::new(inner);
    let (code, _) = ask(&st, "t1", "POST", j!({"bucket": "b"})).await;
    assert_eq!(code, 503);
    assert!(st.store.unsettled_mailbox_exports().unwrap().is_empty());
}
