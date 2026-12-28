//! P0-CAT-3 in the worker: a row of ours that can't be read stops its own thing's copies and no other's,
//! of whichever tenant.

use super::disk_mail_tests::{Lane, copied, lane, mail, round, vm};
use super::disk_stand_in::{Rig, rig};
use super::worker::{DbCopy, now_unix};
use jkbase_backup::ItemId;
use jkbase_backup::record::open_retire_note;
use jkbase_control::store::test_support::{BadRow, plant_project_row};
use sha2::Digest;

/// Tenant `t` has the first two and `u` the others, with an app's disk and a mail disk each.
const GOOD: [&str; 4] = ["app-t", "mail-t.mail", "app-u", "mail-u.mail"];

fn good(r: &Rig) {
    for t in ["t", "u"] {
        r.project(&format!("app-{t}"), t);
        mail(r, &format!("mail-{t}"), t);
    }
}

fn sorted(report: &super::disk_round::DiskReport) -> Vec<&str> {
    let mut all = copied(report);
    all.sort_unstable();
    all
}

fn all_good() -> Vec<&'static str> {
    let mut all = GOOD.to_vec();
    all.sort_unstable();
    all
}

/// One failure of `vm`, which then waits, and is copied once its row is mended.
async fn costs_only(r: &Rig, l: &mut Lane, vm: &str, mend: impl FnOnce(), case: &str) {
    let report = round(r, l).await;
    assert_eq!(sorted(&report), all_good(), "{case}");
    assert_eq!(report.failed, [(vm.to_string(), 1)], "{case}");
    let report = round(r, l).await;
    assert!(report.done.is_empty(), "{case}: nothing is due");
    assert!(report.failed.is_empty(), "{case}: it waits");
    l.state.try_all_now();
    let report = round(r, l).await;
    assert_eq!(report.failed, [(vm.to_string(), 2)], "{case}");
    mend();
    l.state.try_all_now();
    assert_eq!(copied(&round(r, l).await), [vm], "{case}");
}

#[tokio::test]
async fn a_bad_row_costs_an_apps_disk_and_no_other() {
    for bad in BadRow::ALL {
        let r = rig().await;
        // First in the row, by name and by turn.
        let (_, item) = r.project("a-bad", "t");
        good(&r);
        let mend = bad.plant(&r.store, &item);
        costs_only(&r, &mut lane(), "a-bad", mend, &format!("{bad:?}")).await;
    }
}

#[tokio::test]
async fn a_bad_row_costs_a_mail_disk_and_no_other() {
    for bad in BadRow::ALL {
        let r = rig().await;
        let item = mail(&r, "a-bad", "t");
        good(&r);
        let mend = bad.plant(&r.store, &item);
        let case = format!("{bad:?}");
        costs_only(&r, &mut lane(), &vm("a-bad"), mend, &case).await;
    }
}

#[tokio::test]
async fn a_projects_bad_row_stops_no_other_project() {
    let r = rig().await;
    r.project("a-bad", "t");
    good(&r);
    plant_project_row(&r.store, "a-bad", b"{");
    let report = round(&r, &mut lane()).await;
    assert_eq!(sorted(&report), all_good());
    assert!(report.failed.is_empty(), "whose it is isn't known");
}

fn db_of(r: &Rig, id: &str) -> DbCopy {
    let tar = r.dir.path().join(format!("{id}.tar"));
    let data = format!("made-up database of {id}").repeat(100);
    std::fs::write(&tar, &data).unwrap();
    let db = r.store.db_incarnation(id).unwrap().unwrap();
    DbCopy {
        backup_id: "b".into(),
        project_id: id.into(),
        generation: db.project_generation,
        db_incarnation: db.incarnation,
        tar,
        tar_sha256: format!("{:x}", sha2::Sha256::digest(data)),
        taken_unix: now_unix(),
    }
}

fn db_item(r: &Rig, id: &str) -> ItemId {
    let db = r.store.db_incarnation(id).unwrap().unwrap();
    let item = (r.store).db_backup_item(id, &db.project_generation, &db.incarnation);
    item.unwrap()
}

/// Beside a disk's bad row databases go on being copied: its project's and another tenant's.
#[tokio::test]
async fn a_bad_row_stops_no_databases_copy() {
    for bad in BadRow::ALL {
        let r = rig().await;
        let (_, item) = r.project("app-t", "t");
        r.project("app-u", "u");
        let ids = ["app-t", "app-u"];
        for id in ids {
            r.store.set_deployed_tier(id, "colocated").unwrap();
        }
        let _ = bad.plant(&r.store, &item);
        let jobs = ids.map(|id| db_of(&r, id)).into();
        r.worker.round(jobs).await;
        for id in ids {
            assert_eq!(r.copies(&db_item(&r, id)).len(), 1, "{bad:?} {id}");
        }
    }
}

/// A deleted project's item that can't be read holds up no other's retire note; its own goes once it can.
#[tokio::test]
async fn a_retire_note_waits_for_its_own_row_alone() {
    let r = rig().await;
    let ids = ["app-t", "app-u"];
    for (id, t) in ids.into_iter().zip(["t", "u"]) {
        r.project(id, t);
        r.store.set_deployed_tier(id, "colocated").unwrap();
    }
    r.worker.round(ids.map(|id| db_of(&r, id)).into()).await;
    let [bad, good] = ids.map(|id| db_item(&r, id));
    let mend = BadRow::Item.plant(&r.store, &bad);
    for id in ids {
        assert!(r.store.delete_project(id).unwrap());
    }
    assert_eq!(r.worker.send_retire_notes().await.unwrap(), 1);
    assert_eq!(noted(&r), [good]);
    assert_eq!(r.worker.send_retire_notes().await.unwrap(), 0);
    mend();
    assert_eq!(r.worker.send_retire_notes().await.unwrap(), 1);
    let all = noted(&r);
    assert!(all.len() == 2 && all.contains(&bad), "{all:?}");
}

/// Of what the retire notes at the provider are.
fn noted(r: &Rig) -> Vec<ItemId> {
    let s3 = r.s3.state();
    let notes = s3.objects.iter().filter(|(k, _)| k.starts_with("t/"));
    notes
        .map(|(_, v)| {
            let note = open_retire_note(&r.keeper, v[0].data.as_ref().unwrap());
            note.unwrap().item
        })
        .collect()
}
