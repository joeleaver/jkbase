//! What the backup keeper's check VM says of an index copy.

use super::restore::{HARMS, copied};
use super::*;
use crate::{BackupCopyReader, CopyFault, judge_backup_copy};
use redb::{Database, TableDefinition};
use std::collections::HashMap;

type Judged = std::result::Result<(), CopyFault>;

type Parts = HashMap<String, [u8; 32]>;

fn parts(at: &Path) -> Parts {
    let r = BackupCopyReader::open(at).unwrap();
    let page = r.parts(None, 1000).unwrap();
    page.into_iter()
        .map(|p| (p.sent.file_id.clone(), p.sent.facts().digest()))
        .collect()
}

fn judge(at: &Path, seq: u64, parts: &Parts) -> Judged {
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
async fn an_honest_copy_needs_every_part_it_names_as_it_is_listed() {
    let (_out, dst, seq) = copied("judge-parts").await;
    let all = parts(&dst);
    assert_eq!(all.len(), 6);
    assert_eq!(judge(&dst, seq, &all), Ok(()));
    is_bad(judge(&dst, seq + 1, &all), "its record says");
    for id in all.keys() {
        let mut less = all.clone();
        less.remove(id);
        is_bad(judge(&dst, seq, &less), "lacks");
    }
    // A part the index doesn't name is one an older copy sharing the list needs.
    let mut more = all;
    more.insert("another".into(), [1; 32]);
    assert_eq!(judge(&dst, seq, &more), Ok(()));
}

/// As a restore does, which takes some of the facts from one place and some from the other.
#[tokio::test]
async fn one_fact_listed_otherwise_makes_a_copy_bad() {
    let (_out, dst, seq) = copied("judge-facts").await;
    let all = parts(&dst);
    let page = BackupCopyReader::open(&dst).unwrap().parts(None, 1000);
    let part = page.unwrap().remove(2).sent;
    type Change = fn(&mut SentSegment);
    let changes: [Change; 7] = [
        |s| s.version_id.push('x'),
        |s| s.sealed_size += 1,
        |s| s.sealed_sha256.replace_range(..1, "x"),
        |s| s.inner_size += 1,
        |s| s.encoding.push('x'),
        |s| s.data_size += 1,
        |s| s.data_sha256.replace_range(..1, "x"),
    ];
    for change in changes {
        let mut listed = part.clone();
        change(&mut listed);
        let mut other = all.clone();
        other.insert(part.file_id.clone(), listed.facts().digest());
        is_bad(judge(&dst, seq, &other), "disagree");
    }
    // Which list has it is the index's own note.
    let mut moved = part.clone();
    moved.list = Some("another".into());
    assert_eq!(moved.facts(), part.facts());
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
async fn what_a_restore_refuses_is_not_good() {
    let (out, dst, seq) = copied("judge-harms").await;
    let all = parts(&dst);
    // A newer layout isn't refused but left alone: above.
    let newer = ["layout Some(99)", "layout Some(7)"];
    // Whole, but nothing this version knows: a newer server may have written it.
    let unknown = ["unknown", "meta key \"extra\"", "metadata does not parse"];
    let harms = HARMS.iter().filter(|(why, _)| !newer.contains(why));
    for (n, (why, harm)) in harms.enumerate() {
        let at = out.join(format!("bad-{n}.redb"));
        std::fs::copy(&dst, &at).unwrap();
        let db = Database::open(&at).unwrap();
        harm(&db);
        drop(db);
        match judge(&at, seq, &all) {
            Err(CopyFault::Unknown(said)) if unknown.contains(why) => {
                assert!(said.contains(why), "{said}")
            }
            r => {
                assert!(!unknown.contains(why), "{why}: {r:?}");
                is_bad(r, why);
            }
        }
    }
}

#[tokio::test]
async fn a_row_of_another_shape_is_unknown_and_a_torn_one_bad() {
    let (out, dst, seq) = copied("judge-shapes").await;
    let all = parts(&dst);
    let mut n = 0;
    let mut judged = |put: &dyn Fn(&redb::WriteTransaction)| {
        n += 1;
        let at = out.join(format!("shape-{n}.redb"));
        std::fs::copy(&dst, &at).unwrap();
        let db = Database::open(&at).unwrap();
        let w = db.begin_write().unwrap();
        put(&w);
        w.commit().unwrap();
        drop(db);
        judge(&at, seq, &all)
    };
    type Rows = TableDefinition<'static, &'static [u8], &'static [u8]>;
    for table in ["objects", "manifests", "key_state", "backup_sent"] {
        let mut with = |row: &[u8]| {
            judged(&|w| {
                let mut t = w.open_table(Rows::new(table)).unwrap();
                t.insert(&b"bkt\0named"[..], row).unwrap();
            })
        };
        let r = with(br#"{"of":"a newer server"}"#);
        assert!(matches!(r, Err(CopyFault::Unknown(_))), "{table}: {r:?}");
        let r = with(br#"{"of":"a new"#);
        assert!(matches!(r, Err(CopyFault::Bad(_))), "{table}: {r:?}");
    }
    let r = judged(&|w| {
        let t = redb::MultimapTableDefinition::<&str, u64>::new("many");
        w.open_multimap_table(t).unwrap();
    });
    assert!(matches!(r, Err(CopyFault::Unknown(_))), "{r:?}");
}
