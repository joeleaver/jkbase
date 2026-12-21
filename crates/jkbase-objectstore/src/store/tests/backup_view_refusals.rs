//! Each row a copy refuses, written as a bookkeeping bug would write it: the copy is
//! refused with no file, and the row put back, the next one is made.

use super::backup_view::{copy_root, mixed};
use super::*;
use serde_json::{Value, json};

/// A copy of `s` is refused, saying `why`, and leaves no file; then `undo` puts the row
/// back and a copy is made, so the refusal was the row's and nothing else's.
async fn refused(s: &ObjectStore, tag: &str, why: &str, undo: impl FnOnce(&ObjectStore)) {
    let (out, dst) = copy_root(tag);
    let err = s.backup_snapshot(&dst).await.unwrap_err();
    assert!(err.to_string().contains(why), "{tag}: {err}");
    assert!(!dst.exists());
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "temp removed");
    undo(s);
    s.backup_snapshot(&dst).await.unwrap();
    let _ = std::fs::remove_dir_all(&out);
}

/// Set one field or array place of a row (a field added if absent), returning the undo.
fn poke(
    s: &ObjectStore,
    table: &str,
    at: &str,
    path: &str,
    v: Value,
) -> impl FnOnce(&ObjectStore) + use<> {
    let (table, at) = (table.to_string(), at.to_string());
    let (parent, name) = path.rsplit_once('/').unwrap();
    let (parent, name) = (parent.to_string(), name.to_string());
    let set = move |row: &mut Value, v: Value| match row.pointer_mut(&parent).unwrap() {
        Value::Array(a) => std::mem::replace(&mut a[name.parse::<usize>().unwrap()], v),
        Value::Object(o) => match v {
            Value::Null => o.remove(&name),
            v => o.insert(name.clone(), v),
        }
        .unwrap_or_default(),
        other => panic!("{other} has no fields"),
    };
    let mut old = Value::Null;
    s.inner
        .index
        .poke_row(&table, &at, |mut row| {
            old = set(&mut row, v);
            row
        })
        .unwrap();
    move |s: &ObjectStore| {
        s.inner
            .index
            .poke_row(&table, &at, |mut row| {
                set(&mut row, old);
                row
            })
            .unwrap()
    }
}

fn field(s: &ObjectStore, table: &str, at: &str, path: &str) -> Value {
    let row = s.inner.index.peek_row(table, at).unwrap();
    row.pointer(path).unwrap().clone()
}

fn first_segment(s: &ObjectStore, at: &str) -> String {
    field(s, "backup_sent", at, "/manifest/0/id")
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_segment_sent_at_another_size_refuses() {
    let dir = root("view-size");
    let (s, _remote, _) = mixed(&dir).await;
    let seg = first_segment(&s, "bkt/named");
    let size = field(&s, "segment_sent", &seg, "/sent/data_size");
    let undo = poke(
        &s,
        "segment_sent",
        &seg,
        "/sent/data_size",
        json!(size.as_u64().unwrap() + 1),
    );
    refused(&s, "view-size-out", "sent at another size", undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Named from a later change than live, or from before the key's incarnation was born.
#[tokio::test]
async fn a_sent_version_outside_its_key_life_refuses() {
    let dir = root("view-life");
    let (s, _remote, _) = mixed(&dir).await;
    let why = "sent version outside its key's life";
    let live = field(&s, "key_state", "bkt/named", "/change")
        .as_u64()
        .unwrap();
    let undo = poke(&s, "backup_sent", "bkt/named", "/change", json!(live + 1));
    refused(&s, "view-life-late", why, undo).await;
    // `over`'s sent version is older than its live one: a born after it is a later life.
    let sent = field(&s, "backup_sent", "bkt/over", "/change")
        .as_u64()
        .unwrap();
    let live = field(&s, "key_state", "bkt/over", "/change")
        .as_u64()
        .unwrap();
    assert!(sent < live);
    let undo = poke(&s, "key_state", "bkt/over", "/born", json!(sent + 1));
    refused(&s, "view-life-born", why, undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sent manifest whose segment says it is remote: its sent file is not what a restore
/// would read.
#[tokio::test]
async fn a_remote_segment_in_a_sent_version_refuses() {
    let dir = root("view-remote-seg");
    let (s, _remote, _) = mixed(&dir).await;
    let placement =
        serde_json::to_value(row(&s, "bkt", "remote").segments[0].remote.clone()).unwrap();
    assert!(!placement.is_null());
    let undo = poke(
        &s,
        "backup_sent",
        "bkt/named",
        "/manifest/0/remote",
        placement,
    );
    refused(&s, "view-remote-seg-out", "has no sent file", undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// An all-remote version with a sent row: the swap that moved it unnamed its sent one.
#[tokio::test]
async fn a_remote_version_with_a_sent_row_refuses() {
    let dir = root("view-remote-sent");
    let (s, _remote, _) = mixed(&dir).await;
    let sent = s.inner.index.peek_row("backup_sent", "bkt/named").unwrap();
    s.inner
        .index
        .poke_row("backup_sent", "bkt/remote", |_| sent)
        .unwrap();
    refused(
        &s,
        "view-remote-sent-out",
        "is remote and also named",
        |s| {
            s.inner
                .index
                .poke_row("backup_sent", "bkt/remote", |_| Value::Null)
                .unwrap()
        },
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// One file named for two places in a version (and so twice in the copy's parts).
#[tokio::test]
async fn a_segment_named_twice_refuses() {
    let dir = root("view-twice");
    let (s, _remote, _) = mixed(&dir).await;
    let first = field(&s, "backup_sent", "bkt/mp", "/manifest/0");
    let undo = poke(&s, "backup_sent", "bkt/mp", "/manifest/1", first);
    refused(&s, "view-twice-out", "named twice", undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A segment's sent file recorded for another key, another incarnation, or another place
/// in the version (`first` carries the file count).
#[tokio::test]
async fn a_segment_sent_for_another_version_refuses() {
    let dir = root("view-owner");
    let (s, _remote, _) = mixed(&dir).await;
    let why = "was sent for another version";
    let seg = first_segment(&s, "bkt/named");
    let undo = poke(&s, "segment_sent", &seg, "/owner/key", json!("fresh"));
    refused(&s, "view-owner-key", why, undo).await;
    let undo = poke(&s, "segment_sent", &seg, "/owner/bucket", json!("bk2"));
    refused(&s, "view-owner-bucket", why, undo).await;
    let change = field(&s, "segment_sent", &seg, "/owner/change")
        .as_u64()
        .unwrap();
    let undo = poke(&s, "segment_sent", &seg, "/owner/change", json!(change - 1));
    refused(&s, "view-owner-change", why, undo).await;
    let second = field(&s, "backup_sent", "bkt/mp", "/manifest/1/id");
    let second = second.as_str().unwrap();
    let undo = poke(&s, "segment_sent", second, "/owner/first", json!(true));
    refused(&s, "view-owner-first", why, undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A remote row sharing a copied slow-tier version's segment id, or one of its copies by
/// target and object: a restored sweep would delete that version's only bytes.
#[tokio::test]
async fn a_remote_row_naming_a_copied_version_refuses() {
    let dir = root("view-remote-rows");
    let (s, _remote, _) = mixed(&dir).await;
    let why = "names a copied version's bytes";
    let seg = row(&s, "bkt", "remote").segments.remove(0);
    let copies = serde_json::to_value(&seg.remote.as_ref().unwrap().copies).unwrap();
    let other =
        json!([{"target": "elsewhere", "object_id": "o", "version_id": "v", "sealed_len": 1}]);
    let garbage = |copies: &Value| json!({"size": 1, "written": 0, "retired": 0, "copies": copies});
    let pending = |copies: &Value| json!({"since": 0, "size": 1, "copies": copies});
    let put = |s: &ObjectStore, t: &str, id: &str, v: Value| {
        s.inner.index.poke_row(t, id, |_| v).unwrap();
    };
    let unput = |t: &'static str, id: String| {
        move |s: &ObjectStore| s.inner.index.poke_row(t, &id, |_| Value::Null).unwrap()
    };
    for (t, row) in [
        ("remote_garbage", garbage(&other)),
        ("remote_pending", pending(&other)),
    ] {
        put(&s, t, &seg.id, row);
        refused(&s, &format!("view-{t}-id"), why, unput(t, seg.id.clone())).await;
    }
    for (t, row) in [
        ("remote_garbage", garbage(&copies)),
        ("remote_pending", pending(&copies)),
    ] {
        put(&s, t, "unrelated-id", row);
        refused(
            &s,
            &format!("view-{t}-copy"),
            why,
            unput(t, "unrelated-id".into()),
        )
        .await;
    }
    put(
        &s,
        "remote_garbage",
        "unrelated-id",
        json!({"not": "a row"}),
    );
    let undo = unput("remote_garbage", "unrelated-id".into());
    refused(&s, "view-remote-unparsed", "does not parse", undo).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A key named at an older version than live has, in the copy, the sent version's change:
/// the copy's next write must look newer than what it holds, not than what it dropped.
#[tokio::test]
async fn the_copy_key_state_is_the_sent_versions() {
    let dir = root("view-ks");
    let (s, _remote, _) = mixed(&dir).await;
    let sent = field(&s, "backup_sent", "bkt/over", "/change");
    let live = field(&s, "key_state", "bkt/over", "/change");
    assert_ne!(sent, live);
    let (out, dst) = copy_root("view-ks-out");
    s.backup_snapshot(&dst).await.unwrap();
    let copy = ObjectStore::open(&out).unwrap();
    assert_eq!(field(&copy, "key_state", "bkt/over", "/change"), sent);
    assert_eq!(
        field(&copy, "key_state", "bkt/over", "/born"),
        field(&s, "key_state", "bkt/over", "/born")
    );
    drop(copy);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}
