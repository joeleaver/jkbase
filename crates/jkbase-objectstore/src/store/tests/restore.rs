//! Taking an index copy back: an honest one passes untouched, one rule broken refuses it whole,
//! and what it says of its own totals is recounted.

use super::backup::assert_backup_exact;
use super::backup_view::{copy_root, mixed};
use super::*;
use crate::{CheckedCopy, check_backup_copy};
use redb::{Database, Key, ReadableTable, TableDefinition, Value};
use serde_json::{Value as Json, json};
use std::collections::HashSet;

type Blobs = TableDefinition<'static, &'static [u8], &'static [u8]>;
type Named = TableDefinition<'static, &'static str, &'static [u8]>;
type Counts = TableDefinition<'static, &'static str, u64>;

const OBJECTS: Blobs = TableDefinition::new("objects");
const MANIFESTS: Blobs = TableDefinition::new("manifests");
const KEY_STATE: Blobs = TableDefinition::new("key_state");
const SENT: Blobs = TableDefinition::new("backup_sent");
const UPLOADS: Blobs = TableDefinition::new("uploads");
const SEGMENT_SENT: Named = TableDefinition::new("segment_sent");
const REMOTE_GARBAGE: Named = TableDefinition::new("remote_garbage");
const BUCKETS: Named = TableDefinition::new("buckets");
const META: Counts = TableDefinition::new("meta");

const NAMED: &[u8] = b"bkt\0named";
const REMOTE: &[u8] = b"bkt\0remote";

/// The mixed store's copy: its root, the copy in it, and its sequence.
pub(super) async fn copied(tag: &str) -> (PathBuf, PathBuf, u64) {
    let (s, _remote, _) = mixed(&root(tag)).await;
    let (out, dst) = copy_root(&format!("{tag}-out"));
    let view = s.backup_snapshot(&dst).await.unwrap();
    (out, dst, view.seq)
}

fn set<K: Key + 'static, V: Value + 'static>(
    db: &Database,
    t: TableDefinition<'static, K, V>,
    k: K::SelfType<'_>,
    v: V::SelfType<'_>,
) {
    let w = db.begin_write().unwrap();
    w.open_table(t).unwrap().insert(k, v).unwrap();
    w.commit().unwrap();
}

fn unset(db: &Database, t: Blobs, k: &[u8]) {
    let w = db.begin_write().unwrap();
    assert!(w.open_table(t).unwrap().remove(k).unwrap().is_some());
    w.commit().unwrap();
}

fn row(db: &Database, t: Blobs, k: &[u8]) -> Json {
    let r = db.begin_read().unwrap();
    let v = r.open_table(t).unwrap().get(k).unwrap().unwrap();
    serde_json::from_slice(v.value()).unwrap()
}

fn edit(db: &Database, t: Blobs, k: &[u8], f: impl FnOnce(&mut Json)) {
    let mut v = row(db, t, k);
    f(&mut v);
    set(db, t, k, &serde_json::to_vec(&v).unwrap());
}

/// Edit a key's live metadata and its sent version's alike.
fn edit_meta(db: &Database, k: &[u8], f: impl Fn(&mut Json)) {
    edit(db, OBJECTS, k, &f);
    edit(db, SENT, k, |v| f(&mut v["meta"]));
}

/// The segments of a manifest row.
fn segments(v: &mut Json) -> &mut Vec<Json> {
    v.as_array_mut().unwrap()
}

fn edit_segments(db: &Database, k: &[u8], f: impl Fn(&mut Vec<Json>)) {
    edit(db, MANIFESTS, k, |v| f(segments(v)));
    edit(db, SENT, k, |v| f(v["manifest"].as_array_mut().unwrap()));
}

fn segment_of(db: &Database, k: &[u8]) -> String {
    let mut m = row(db, MANIFESTS, k);
    segments(&mut m)[0]["id"].as_str().unwrap().to_string()
}

fn edit_sent_file(db: &Database, segment: &str, f: impl FnOnce(&mut Json)) {
    let mut v: Json = {
        let r = db.begin_read().unwrap();
        let v = r.open_table(SEGMENT_SENT).unwrap().get(segment).unwrap();
        serde_json::from_slice(v.unwrap().value()).unwrap()
    };
    f(&mut v);
    set(db, SEGMENT_SENT, segment, &serde_json::to_vec(&v).unwrap());
}

#[tokio::test]
async fn an_honest_copy_passes_and_opens_as_a_store() {
    let (out, dst, seq) = copied("restore-honest").await;
    let c = check_backup_copy(&dst, seq).unwrap();
    assert_eq!((c.objects, c.remote_objects, c.parts), (6, 1, 6));
    let s = ObjectStore::open(&out).unwrap();
    assert_totals_exact(&s);
    assert_backup_exact(&s);
}

/// Copies made before keys said since when they wait, or that they are unreadable, still restore.
#[tokio::test]
async fn copies_of_older_layouts_pass_and_open_as_a_store() {
    for old in [crate::index::LAYOUT_V4, crate::index::LAYOUT_V5] {
        let (out, dst, seq) = copied(&format!("restore-layout-{old}")).await;
        let db = Database::open(&dst).unwrap();
        set(&db, META, "layout", old);
        drop(db);
        assert_eq!(check_backup_copy(&dst, seq).unwrap().objects, 6);
        let s = ObjectStore::open(&out).unwrap();
        assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT);
        assert_eq!(s.waiting_files().await.unwrap(), WaitingFiles::default());
        assert_totals_exact(&s);
        assert_backup_exact(&s);
    }
}

#[tokio::test]
async fn an_empty_copy_passes() {
    let s = ObjectStore::open(root("restore-empty")).unwrap();
    let (_out, dst) = copy_root("restore-empty-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    let c = check_backup_copy(&dst, view.seq).unwrap();
    assert_eq!(c, CheckedCopy::default());
}

/// The totals meter the tenant: a copy that lies about them restores with the true ones.
#[tokio::test]
async fn a_copys_own_totals_are_not_believed() {
    let (out, dst, seq) = copied("restore-totals").await;
    let db = Database::open(&dst).unwrap();
    let counters: Vec<String> = {
        let r = db.begin_read().unwrap();
        let m = r.open_table(META).unwrap();
        let all = m.iter().unwrap().map(|i| i.unwrap().0.value().to_string());
        all.filter(|k| k.contains("bytes") || k.contains("files"))
            .collect()
    };
    assert!(counters.len() >= 3, "{counters:?}");
    for k in &counters {
        set(&db, META, k.as_str(), 1);
    }
    drop(db);
    check_backup_copy(&dst, seq).unwrap();
    let s = ObjectStore::open(&out).unwrap();
    assert_totals_exact(&s);
    assert_backup_exact(&s);
}

pub(super) type Harm = fn(&Database);

/// One rule broken each, and what the refusal says.
pub(super) const HARMS: &[(&str, Harm)] = &[
    ("unknown", |db| {
        set(db, TableDefinition::<&str, u64>::new("unknown"), "k", 1)
    }),
    ("table uploads is not empty", |db| {
        set(db, UPLOADS, b"bkt\0u", b"{}")
    }),
    ("meta key \"extra\"", |db| set(db, META, "extra", 1)),
    ("change_seq is", |db| {
        set(db, META, "backup.change_seq", u64::MAX)
    }),
    ("meta key \"backup.waiting_bytes\"", |db| {
        set(db, META, "backup.waiting_bytes", 1)
    }),
    ("layout Some(99)", |db| set(db, META, "layout", 99)),
    ("layout Some(7)", |db| set(db, META, "layout", 7)),
    ("layout Some(3)", |db| set(db, META, "layout", 3)),
    ("layout Some(1)", |db| set(db, META, "layout", 1)),
    ("bucket name", |db| set(db, BUCKETS, "../up", b"{}")),
    ("bucket \"bkt\" does not parse", |db| {
        set(db, BUCKETS, "bkt", b"[")
    }),
    ("no such bucket", |db| {
        let w = db.begin_write().unwrap();
        w.open_table(BUCKETS).unwrap().remove("bk2").unwrap();
        w.commit().unwrap();
    }),
    ("not bucket/key", |db| set(db, OBJECTS, b"nokey", b"{}")),
    ("key", |db| set(db, OBJECTS, b"bkt\0", b"{}")),
    ("metadata does not parse", |db| {
        set(db, OBJECTS, NAMED, b"{}")
    }),
    ("metadata is not this key's", |db| {
        edit_meta(db, NAMED, |m| m["key"] = json!("other"))
    }),
    ("metadata is not this key's", |db| {
        edit_meta(db, NAMED, |m| {
            m["content_type"] = json!("a\r\nSet-Cookie: x")
        })
    }),
    ("no manifest", |db| unset(db, MANIFESTS, NAMED)),
    ("don't add up", |db| {
        edit_segments(db, NAMED, |s| s[0]["size"] = json!(1u64 << 40))
    }),
    ("don't add up", |db| {
        edit_segments(db, NAMED, |s| {
            let again = s[0].clone();
            s.push(again);
            s[0]["size"] = json!(u64::MAX);
        })
    }),
    ("no key state", |db| unset(db, KEY_STATE, NAMED)),
    ("key state no copy holds", |db| {
        edit(db, KEY_STATE, NAMED, |v| v["queued_at"] = json!(1))
    }),
    ("key state no copy holds", |db| {
        edit(db, KEY_STATE, NAMED, |v| v["waiting_unix"] = json!(1))
    }),
    ("key state no copy holds", |db| {
        edit(db, KEY_STATE, NAMED, |v| v["queued_bytes"] = json!(1))
    }),
    ("key state no copy holds", |db| {
        edit(db, KEY_STATE, NAMED, |v| v["change"] = json!(1u64 << 40))
    }),
    ("invalid segment id", |db| {
        edit_segments(db, NAMED, |s| s[0]["id"] = json!("../../../etc/passwd"))
    }),
    ("names a segment twice", |db| {
        let id = segment_of(db, b"bk2\0x");
        edit_segments(db, NAMED, |s| s[0]["id"] = json!(id));
    }),
    ("no slow copy, or another", |db| {
        edit(db, MANIFESTS, REMOTE, |v| {
            segments(v)[0]["remote"]["copies"] = json!([])
        })
    }),
    ("part local, part slow", |db| {
        let sent = row(db, SENT, NAMED);
        set(db, SENT, REMOTE, &serde_json::to_vec(&sent).unwrap());
    }),
    ("no sent version", |db| unset(db, SENT, NAMED)),
    ("not its sent version", |db| {
        edit(db, SENT, NAMED, |v| v["meta"]["etag"] = json!("0"))
    }),
    ("a segment with no sent file", |db| {
        let id = segment_of(db, NAMED);
        let w = db.begin_write().unwrap();
        w.open_table(SEGMENT_SENT)
            .unwrap()
            .remove(id.as_str())
            .unwrap();
        w.commit().unwrap();
    }),
    ("sent file is another's", |db| {
        edit_sent_file(db, &segment_of(db, NAMED), |v| {
            v["owner"]["key"] = json!("other")
        })
    }),
    ("sent file is another's", |db| {
        edit_sent_file(db, &segment_of(db, NAMED), |v| {
            v["sent"]["data_size"] = json!(1u64 << 40)
        })
    }),
    ("two segments in one sent file", |db| {
        let mut file = json!(null);
        edit_sent_file(db, &segment_of(db, b"bk2\0x"), |v| {
            file = v["sent"]["file_id"].clone()
        });
        edit_sent_file(db, &segment_of(db, NAMED), |v| v["sent"]["file_id"] = file);
    }),
    ("rows that belong to no object", |db| {
        set(db, KEY_STATE, b"bkt\0nobody", b"{\"born\":1,\"change\":1}")
    }),
    ("rows that belong to no object", |db| {
        set(db, SEGMENT_SENT, "abcd", b"{}")
    }),
    ("names a copied version's bytes", |db| {
        let id = segment_of(db, REMOTE);
        let mut m = row(db, MANIFESTS, REMOTE);
        let copies = segments(&mut m)[0]["remote"]["copies"].clone();
        let garbage = json!({ "size": 1, "written": 1, "retired": 1, "copies": copies });
        set(
            db,
            REMOTE_GARBAGE,
            id.as_str(),
            &serde_json::to_vec(&garbage).unwrap(),
        );
    }),
];

#[tokio::test]
async fn one_rule_broken_refuses_the_whole_copy() {
    let (out, dst, seq) = copied("restore-harms").await;
    let mut wrong = Vec::new();
    for (n, (why, harm)) in HARMS.iter().enumerate() {
        let bad = out.join(format!("bad-{n}.redb"));
        std::fs::copy(&dst, &bad).unwrap();
        let db = Database::open(&bad).unwrap();
        harm(&db);
        drop(db);
        match check_backup_copy(&bad, seq) {
            Err(e) if e.to_string().contains(why) => {}
            r => wrong.push(format!("{n}: {why}: {r:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let e = check_backup_copy(&dst, seq + 1).unwrap_err();
    assert!(e.to_string().contains("its record says"), "{e}");
    std::fs::write(&dst, b"not an index").unwrap();
    assert!(check_backup_copy(&dst, seq).is_err());
}

#[tokio::test]
async fn objects_are_found_by_any_segment() {
    let (s, _remote, want) = mixed(&root("restore-naming")).await;
    let ids = |k: &str| super::row(&s, "bkt", k).segments;
    let mp = ids("mp");
    assert_eq!(mp.len(), 2);
    let asked: HashSet<String> = [&mp[1].id, &ids("named")[0].id]
        .into_iter()
        .cloned()
        .collect();
    let found = s.objects_naming(asked).await.unwrap();
    let names: Vec<_> = found.iter().map(|o| (o.key.as_str(), o.size)).collect();
    let size = |k: &str| want.iter().find(|w| w.1 == k).unwrap().2.size;
    assert_eq!(names, [("mp", size("mp")), ("named", 3)]);
    assert!(s.objects_naming(HashSet::new()).await.unwrap().is_empty());
}

/// Nothing of the old key's stays: slow objects go, the rest waits to be sent.
#[tokio::test]
async fn an_adopted_copy_names_nothing_off_host() {
    let (out, dst, seq) = copied("restore-adopt").await;
    check_backup_copy(&dst, seq).unwrap();
    let s = ObjectStore::open(&out).unwrap();
    let lost = s.adopt_as_new_project().await.unwrap();
    assert_eq!(lost.len(), 1);
    assert_eq!(
        (lost[0].bucket.as_str(), lost[0].key.as_str()),
        ("bkt", "remote")
    );
    assert!(s.head_object("bkt", "remote").await.is_err());
    assert!(s.all_remote_ids().await.unwrap().is_empty());
    assert_eq!(s.backup_named().await.unwrap(), (0, 0));
    assert_eq!(s.next_backup_batch(100).await.unwrap().len(), 5);
    assert_totals_exact(&s);
    assert_backup_exact(&s);
    // Nothing goes to the new owner's tail: those files were never its.
    assert!(super::backup::outbox(&s).await.is_empty());
}
