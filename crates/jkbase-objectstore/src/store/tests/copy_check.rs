//! What the backup keeper's check VM says of an index copy.

use super::restore::{HARMS, copied};
use super::*;
use crate::{BackupCopyReader, CopyFault, judge_backup_copy};
use redb::{Database, TableDefinition};
use std::collections::HashMap;

type Judged = std::result::Result<(), CopyFault>;

fn parts(at: &Path) -> HashMap<String, u64> {
    let r = BackupCopyReader::open(at).unwrap();
    let page = r.parts(None, 1000).unwrap();
    page.into_iter()
        .map(|p| (p.sent.file_id, p.sent.data_size))
        .collect()
}

fn judge(at: &Path, seq: u64, parts: &HashMap<String, u64>) -> Judged {
    let db = Database::open(at).unwrap();
    judge_backup_copy(db, seq, |id| parts.get(id).copied()).map(drop)
}

fn is_bad(r: Judged, why: &str) {
    let Err(CopyFault::Bad(said)) = r else {
        panic!("not bad: {r:?}");
    };
    assert!(said.contains(why), "{said}, wanted {why}");
}

#[tokio::test]
async fn an_honest_copy_needs_every_part_it_names_at_its_size() {
    let (_out, dst, seq) = copied("judge-parts").await;
    let all = parts(&dst);
    assert_eq!(all.len(), 6);
    assert_eq!(judge(&dst, seq, &all), Ok(()));
    is_bad(judge(&dst, seq + 1, &all), "its record says");
    for id in all.keys() {
        let mut less = all.clone();
        less.remove(id);
        is_bad(judge(&dst, seq, &less), "lacks");
        let mut other = all.clone();
        *other.get_mut(id).unwrap() += 1;
        is_bad(judge(&dst, seq, &other), "the index says");
    }
    // A part the index doesn't name is one an older copy sharing the list needs.
    let mut more = all;
    more.insert("another".into(), 1);
    assert_eq!(judge(&dst, seq, &more), Ok(()));
}

#[tokio::test]
async fn older_layouts_are_judged_and_a_newer_one_is_not() {
    const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
    let (_out, dst, seq) = copied("judge-layouts").await;
    let all = parts(&dst);
    for v in crate::index::LAYOUT_V4..=crate::index::LAYOUT + 1 {
        let db = Database::open(&dst).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(META).unwrap().insert("layout", v).unwrap();
        w.commit().unwrap();
        drop(db);
        match judge(&dst, seq, &all) {
            Ok(()) => assert!(v <= crate::index::LAYOUT),
            Err(CopyFault::Unknown(_)) => assert!(v > crate::index::LAYOUT),
            r => panic!("layout {v}: {r:?}"),
        }
    }
}

#[tokio::test]
async fn what_a_restore_refuses_is_bad() {
    let (out, dst, seq) = copied("judge-harms").await;
    let all = parts(&dst);
    // A newer layout isn't refused but left alone: above.
    let newer = ["layout Some(99)", "layout Some(7)"];
    let harms = HARMS.iter().filter(|(why, _)| !newer.contains(why));
    for (n, (why, harm)) in harms.enumerate() {
        let at = out.join(format!("bad-{n}.redb"));
        std::fs::copy(&dst, &at).unwrap();
        let db = Database::open(&at).unwrap();
        harm(&db);
        drop(db);
        is_bad(judge(&at, seq, &all), why);
    }
}
