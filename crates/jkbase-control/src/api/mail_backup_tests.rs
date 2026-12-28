//! How a mail disk's copies stand, for its owner and for the operator.

use super::mail_outbound_tests::{admin, json};
use super::mailbox_disks::DiskOnHold;
use super::mailboxes::admin_list_planes;
use super::mailboxes_tests::{call, ready};
use super::*;
use crate::store::{CopyFile, CopyVerdict, PlaneStep, SentObject};
use jkbase_common::disk_backup::{DiskAttempt, DiskCopyFailure};
use jkbase_common::mail_backup::MailBackup;
use serde_json::{Value, json as j};

const BACKUP: &str = "/projects/a/backup";
const DAY: u64 = 86_400;

/// Mailboxes of `a`, whose server came up. `sends`: this server sends backups away.
async fn world(tag: &str, sends: bool) -> (Arc<AppState>, String) {
    let mut st = Arc::into_inner(ready(tag, true)).unwrap();
    st.backup_board = sends.then(|| Arc::new(BackupBoard::new(None)));
    let st = Arc::new(st);
    call(&st, "t1", "POST", "/projects/a/mail/plane", j!({})).await;
    assert_eq!(planes(&st).await["backup"], Value::Null, "no disk yet");
    let (_, v) = call(&st, "t1", "GET", BACKUP, j!({})).await;
    assert!(v.get("mail").is_none());
    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    let seen = st.store.record_mail_vm(&seen).unwrap().plane;
    (st.store.step_mailbox_plane(&seen, PlaneStep::On).unwrap()).unwrap();
    (st, seen.mbx_id)
}

async fn planes(st: &Arc<AppState>) -> Value {
    let all = json(admin_list_planes(State(st.clone()), admin()).await);
    all.await.1[0].clone()
}

async fn operators(st: &Arc<AppState>) -> Value {
    planes(st).await["backup"].clone()
}

fn copy(st: &AppState, mbx_id: &str, name: &str, taken: u64) {
    let item = st.store.mail_disk_item("a", mbx_id).unwrap().unwrap();
    let sent = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    let main = CopyFile {
        file_id: name.into(),
        version_id: "v".into(),
        sealed_size: 1,
        sealed_sha256: String::new(),
        inner_size: 1,
        encoding: "zstd".into(),
        data_size: 1,
        data_sha256: String::new(),
    };
    (st.store.record_mail_disk_copy(&item, sent, taken, main)).unwrap();
}

/// A restore's mark beside the disk, not to be understood.
fn mark(st: &AppState, mbx_id: &str) {
    let role = jkbase_common::vm_role::VmRole::Mail;
    let disk = jkbase_common::storage::data_disk_image(git::data_dir(st), "a", role);
    std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
    std::fs::write(disk.with_extension("mbx"), format!("{mbx_id}\n{{")).unwrap();
}

/// When the last copy was made and, apart from that, how far one was checked: never more than the letters.
#[tokio::test]
async fn copied_and_checked_are_told_apart() {
    let (st, mbx_id) = world("mbx-backup", true).await;
    let none = operators(&st).await;
    assert_eq!(
        (&none["state"], &none["last_copy"]),
        (&j!("no-copy"), &Value::Null)
    );
    let now = auth::timestamp();
    copy(&st, &mbx_id, "r/1", now - 20);
    let one = operators(&st).await;
    assert_eq!(one["state"], "copied");
    assert_eq!(one["last_copy"]["data_unix"], now - 20);
    assert_eq!(one["last_copy"]["checked_unix"], Value::Null);
    assert_eq!(one["last_checked"], Value::Null, "copied is not checked");

    st.store.record_copy_verdict("r/1", "v", true, now).unwrap();
    copy(&st, &mbx_id, "r/2", now - 10);
    let two = operators(&st).await;
    assert_eq!(two["last_copy"]["data_unix"], now - 10);
    assert_eq!(two["last_copy"]["checked_unix"], Value::Null);
    let checked = &two["last_checked"];
    assert_eq!(checked["copy"]["data_unix"], now - 20);
    assert_eq!(checked["copy"]["checked_unix"], now);
    assert_eq!(checked["read"], j!(["mail"]));
    assert!(checked.get("newest_may_be_missing").is_none(), "not told");

    let (s, _) = call(&st, "t2", "GET", BACKUP, j!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// What the keeper says of how far it looked reaches both; what it doesn't say is said not to be known.
#[tokio::test]
async fn how_far_a_check_went_is_shown_to_both() {
    let (st, mbx_id) = world("mbx-backup-far", true).await;
    let now = auth::timestamp();
    copy(&st, &mbx_id, "r/1", now - 20);
    let all = j!(["mail", "calendars", "contacts", "files"]);
    for (at, whole_store, missing, read, told) in [
        (1, false, false, j!(["mail"]), Value::Null),
        (2, false, true, j!(["mail"]), j!(true)),
        (3, true, true, all.clone(), j!(true)),
        (4, true, false, all, j!(false)),
    ] {
        let v = CopyVerdict {
            whole_store,
            newest_may_be_missing: missing,
            ..CopyVerdict::new(true, now + at)
        };
        st.store.record_copy_verdicts(&[("r/1", "v", v)]).unwrap();
        let owners = call(&st, "t1", "GET", BACKUP, j!({})).await.1["mail"].clone();
        for m in [operators(&st).await, owners] {
            let c = &m["last_checked"];
            assert_eq!((&c["read"], &c["newest_may_be_missing"]), (&read, &told));
        }
    }
}

/// Off, for both: a copy from before still shows, and nobody reads that all is well.
#[tokio::test]
async fn off_is_said_with_and_without_a_copy() {
    let (st, mbx_id) = world("mbx-backup-off", false).await;
    let now = auth::timestamp();
    for copied in [false, true] {
        if copied {
            copy(&st, &mbx_id, "r/1", now - 9 * DAY);
        }
        let owners = call(&st, "t1", "GET", BACKUP, j!({})).await.1["mail"].clone();
        for m in [operators(&st).await, owners] {
            assert_eq!(m["state"], "off");
            assert_eq!(m["last_copy"].is_null(), !copied);
        }
    }
}

/// The job never ran, so there is no item: the age of the disk tells, not that of mailboxes whose server
/// came up long after; of a row from before that was kept, the mailboxes'.
#[tokio::test]
async fn late_without_the_job_ever_looking() {
    let (st, mbx_id) = world("mbx-backup-late", true).await;
    let row = st.store.mailbox_plane("a").unwrap().unwrap();
    let now = auth::timestamp();
    for (made, late) in [
        (now - 2 * DAY + 600, false),
        (now - 2 * DAY, true),
        // By a clock that was far ahead: it must not keep quiet until then.
        (now + 900 * DAY, true),
    ] {
        for (disk, mailboxes) in [(Some(made), 1), (None, made)] {
            let mut row = serde_json::to_value(&row).unwrap();
            row["created_unix"] = mailboxes.into();
            row["disk_made_unix"] = disk.into();
            st.store
                .plant_plane_row("a", Some(row.to_string().as_bytes()));
            let m = operators(&st).await;
            assert_eq!((&m["late"], &m["since_unix"]), (&late.into(), &made.into()));
        }
    }
    copy(&st, &mbx_id, "r/1", now);
    assert_eq!(
        operators(&st).await["late"],
        false,
        "the item's from then on"
    );
}

/// By the row or by the mark beside the disk, one that can't be understood too: on hold for both, the last
/// copy still told, and late once it is two days old. Off where nothing is sent.
#[tokio::test]
async fn an_unfinished_restore_is_on_hold_and_grows_late() {
    for by_mark in [false, true] {
        for sends in [true, false] {
            let (st, mbx_id) = world(&format!("mbx-backup-hold-{by_mark}-{sends}"), sends).await;
            let now = auth::timestamp();
            copy(&st, &mbx_id, "r/1", now);
            match by_mark {
                false => {
                    st.store
                        .hold_restored_mail("a", &mbx_id, 7, 5, now)
                        .unwrap();
                }
                true => mark(&st, &mbx_id),
            }
            let project = st.store.get_project("a").unwrap().unwrap();
            let at = |t| mail_backup::view(&st, &project, sends, t).unwrap();
            // The page itself needs the object store's backups to be on.
            let owners = j!(mail_backup::for_owner(at(now + 60)));
            for m in [operators(&st).await, owners] {
                assert_eq!(m["state"], if sends { "on-hold" } else { "off" });
                assert_eq!(m["last_copy"]["data_unix"], now);
                assert_eq!(m["late"], false);
            }
            // From when it was sent, whatever the age of its data.
            let sent = at(now + 60).last_copy.unwrap().finished_unix;
            for (t, late) in [(sent + 2 * DAY - 1, false), (sent + 2 * DAY, true)] {
                let m = at(t);
                assert_eq!((m.late, m.last_copy.unwrap().data_unix), (late, now));
            }
        }
    }
}

/// The status asks what the copy job asks: a mark left by a crash after its restore was through holds no
/// copy, so it isn't said to. Where the job can't tell, any mark does.
#[tokio::test]
async fn a_mark_that_is_through_is_not_on_hold() {
    let asks: [(Option<DiskOnHold>, &str); 4] = [
        (Some(|_, _| Ok(false)), "copied"),
        (Some(|_, _| Ok(true)), "on-hold"),
        (Some(|_, _| anyhow::bail!("can't be told")), "on-hold"),
        (None, "on-hold"),
    ];
    for (n, (asks, state)) in asks.into_iter().enumerate() {
        let (st, mbx_id) = world(&format!("mbx-backup-through-{n}"), true).await;
        copy(&st, &mbx_id, "r/1", auth::timestamp());
        mark(&st, &mbx_id);
        if let Some(asks) = asks {
            st.disk_on_hold.set(asks).unwrap();
        }
        assert_eq!(operators(&st).await["state"], state, "{n}");
    }
}

/// Why the last try failed: the operator reads it as it was, the owner without what it says of the host.
/// "Too big" is a state of its own for both, until a try works.
#[tokio::test]
async fn a_failed_try_is_told_to_each_in_their_words() {
    let (st, mbx_id) = world("mbx-backup-failed", true).await;
    let item = st.store.mail_disk_item("a", &mbx_id).unwrap().unwrap();
    copy(&st, &mbx_id, "r/1", auth::timestamp() - DAY);
    let project = st.store.get_project("a").unwrap().unwrap();
    for (failed, owners, state) in [
        (
            Some(DiskCopyFailure::NoRoom),
            Some(DiskCopyFailure::Other),
            "copied",
        ),
        (
            Some(DiskCopyFailure::Unsent),
            Some(DiskCopyFailure::Other),
            "copied",
        ),
        (
            Some(DiskCopyFailure::TooBig),
            Some(DiskCopyFailure::TooBig),
            "too-big",
        ),
        (None, None, "copied"),
    ] {
        let last = DiskAttempt { at_unix: 7, failed };
        st.store.note_disk_attempt(&item, last).unwrap();
        let m: MailBackup = serde_json::from_value(operators(&st).await).unwrap();
        assert_eq!(m.last_attempt.unwrap().failed, failed);
        assert_eq!(serde_json::to_value(m.state).unwrap(), state);
        assert!(m.last_copy.is_some(), "the one there is still counts");
        let theirs = mail_backup::view(&st, &project, true, auth::timestamp());
        let theirs = mail_backup::for_owner(theirs.unwrap());
        assert_eq!(theirs.last_attempt.unwrap().failed, owners);
        // What is served is what `for_owner` leaves.
        let served = call(&st, "t1", "GET", BACKUP, j!({})).await.1;
        let served: MailBackup = serde_json::from_value(served["mail"].clone()).unwrap();
        assert_eq!(served.last_attempt, theirs.last_attempt);
    }
}
