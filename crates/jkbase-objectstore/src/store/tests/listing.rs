use super::*;

#[tokio::test]
async fn list_is_prefix_filtered_and_bucket_isolated() {
    let dir = root("list");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bucket-one").await.unwrap();
    s.create_bucket("bucket-two").await.unwrap();
    s.put_object("bucket-one", "img/a", &b"x"[..], "x", None)
        .await
        .unwrap();
    s.put_object("bucket-one", "img/b", &b"x"[..], "x", None)
        .await
        .unwrap();
    s.put_object("bucket-one", "doc/c", &b"x"[..], "x", None)
        .await
        .unwrap();
    s.put_object("bucket-two", "img/z", &b"x"[..], "x", None)
        .await
        .unwrap();

    let page = s
        .list_objects("bucket-one", "img/", None, 1000)
        .await
        .unwrap();
    let keys: Vec<_> = page.objects.into_iter().map(|m| m.key).collect();
    assert_eq!(keys, vec!["img/a".to_string(), "img/b".to_string()]);
    // Isolation: b2's object never shows up under b1.
    assert_eq!(
        s.list_objects("bucket-two", "", None, 1000)
            .await
            .unwrap()
            .objects
            .len(),
        1
    );
}

#[tokio::test]
async fn list_pagination() {
    let dir = root("page");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("page-bucket").await.unwrap();
    for i in 0..5u32 {
        s.put_object("page-bucket", &format!("k{i}"), &b"x"[..], "x", None)
            .await
            .unwrap();
    }
    let p1 = s.list_objects("page-bucket", "", None, 3).await.unwrap();
    assert_eq!(p1.objects.len(), 3);
    assert!(p1.is_truncated);
    let token = p1.next_continuation_token.unwrap();
    assert_eq!(token, "k2");

    let p2 = s
        .list_objects("page-bucket", "", Some(&token), 3)
        .await
        .unwrap();
    assert_eq!(p2.objects.len(), 2);
    assert!(!p2.is_truncated);
    assert!(p2.next_continuation_token.is_none());

    let all_keys: Vec<_> = p1
        .objects
        .iter()
        .chain(p2.objects.iter())
        .map(|m| m.key.clone())
        .collect();
    assert_eq!(all_keys, vec!["k0", "k1", "k2", "k3", "k4"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_v2_delimiter_folds_folders() {
    let dir = root("delim");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("buk").await.unwrap();
    // A mix of "files" at the root level and keys nested under folders.
    for k in ["root.txt", "a/1", "a/2", "a/3", "b/x", "b/y", "zeta.txt"] {
        s.put_object("buk", k, &b"x"[..], "x", None).await.unwrap();
    }
    let page = s.list_v2("buk", "", Some("/"), None, 1000).await.unwrap();
    // Folders folded; only top-level files listed as objects.
    let objs: Vec<_> = page.objects.iter().map(|m| m.key.clone()).collect();
    assert_eq!(objs, vec!["root.txt".to_string(), "zeta.txt".to_string()]);
    assert_eq!(
        page.common_prefixes,
        vec!["a/".to_string(), "b/".to_string()]
    );
    assert!(!page.is_truncated);

    // Descend into folder "a/": its members become the objects, no sub-folders.
    let sub = s.list_v2("buk", "a/", Some("/"), None, 1000).await.unwrap();
    let sub_objs: Vec<_> = sub.objects.iter().map(|m| m.key.clone()).collect();
    assert_eq!(
        sub_objs,
        vec!["a/1".to_string(), "a/2".to_string(), "a/3".to_string()]
    );
    assert!(sub.common_prefixes.is_empty());

    // Nested folders one level down are folded, not flattened.
    s.put_object("buk", "a/deep/z", &b"x"[..], "x", None)
        .await
        .unwrap();
    let sub2 = s.list_v2("buk", "a/", Some("/"), None, 1000).await.unwrap();
    assert_eq!(sub2.common_prefixes, vec!["a/deep/".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_v2_folder_marker_key_folds_like_s3() {
    // A key that ENDS in the delimiter (a zero-byte "folder marker", e.g. "dir/")
    // folds into the common prefix "dir/" at the parent level — it is NOT listed
    // as an object there. This matches AWS S3 ListObjectsV2 semantics exactly.
    // Descending into the folder (prefix="dir/") then surfaces the marker object.
    let dir = root("marker");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("buk").await.unwrap();
    s.put_object("buk", "dir/", &b""[..], "x", None)
        .await
        .unwrap();
    s.put_object("buk", "dir/file", &b"x"[..], "x", None)
        .await
        .unwrap();

    let root_page = s.list_v2("buk", "", Some("/"), None, 1000).await.unwrap();
    assert!(
        root_page.objects.is_empty(),
        "marker must not list as a root object"
    );
    assert_eq!(root_page.common_prefixes, vec!["dir/".to_string()]);

    // Inside the folder, the marker object (remainder "" has no delimiter) appears.
    let sub = s
        .list_v2("buk", "dir/", Some("/"), None, 1000)
        .await
        .unwrap();
    let keys: Vec<_> = sub.objects.iter().map(|m| m.key.clone()).collect();
    assert_eq!(keys, vec!["dir/".to_string(), "dir/file".to_string()]);
    assert!(sub.common_prefixes.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_v2_delimiter_pagination_skips_emitted_folder() {
    // The continuation token can be a FOLDER marker; the next page must skip the
    // whole folder even though its member keys sort after the marker string.
    let dir = root("delim-page");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("buk").await.unwrap();
    // Sorted entry order at root with delimiter "/": "a/", "b/", "c.txt", "d/".
    for k in ["a/1", "a/2", "b/1", "b/2", "b/3", "c.txt", "d/1"] {
        s.put_object("buk", k, &b"x"[..], "x", None).await.unwrap();
    }
    // Page 1: two entries → folders "a/" and "b/"; truncated, token = "b/".
    let p1 = s.list_v2("buk", "", Some("/"), None, 2).await.unwrap();
    assert_eq!(p1.common_prefixes, vec!["a/".to_string(), "b/".to_string()]);
    assert!(p1.objects.is_empty());
    assert!(p1.is_truncated);
    let token = p1.next_continuation_token.clone().unwrap();
    assert_eq!(token, "b/");

    // Page 2 must NOT re-list "b/" even though "b/1".."b/3" > "b/" lexically.
    let p2 = s
        .list_v2("buk", "", Some("/"), Some(&token), 2)
        .await
        .unwrap();
    assert_eq!(p2.common_prefixes, vec!["d/".to_string()]);
    assert_eq!(
        p2.objects.iter().map(|m| m.key.clone()).collect::<Vec<_>>(),
        vec!["c.txt".to_string()]
    );
    assert!(!p2.is_truncated);
    assert!(p2.next_continuation_token.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Listing over a mix of short and long keys matches a plain sort + filter of the
/// keys, for every prefix / delimiter / page size — including prefixes longer than
/// a hashed name's head, long keys that share one head, and a multi-byte character
/// straddling the head's cut.
#[tokio::test]
async fn listing_long_keys_matches_the_flat_keyspace() {
    let s = ObjectStore::open(root("longlist")).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let shared_head = "h/".to_string() + &"s".repeat(200); // > the head, in common
    let straddle = "é".repeat(100); // the head's cut (byte 153) splits an `é`
    let mut keys: Vec<String> = vec![
        "a.txt".into(),
        "docs/readme.md".into(),
        "docs/".to_string() + &"d".repeat(200) + "/deep/file.bin",
        "docs/".to_string() + &"d".repeat(200) + "/deep/other.bin",
        "docs/".to_string() + &"e".repeat(40) + "/" + &"f".repeat(300),
        "docs/".to_string() + &"g".repeat(140), // whole-key base64 name
        "docs/".to_string() + &"g".repeat(140) + "/in/base64",
        format!("{shared_head}/one"),
        format!("{shared_head}/two"),
        format!("{shared_head}0"),
        straddle.clone(),
        straddle.clone() + "/tail",
        "z".repeat(1024),
        "z".repeat(1023) + "/",
    ];
    for i in 0..30 {
        keys.push(format!(
            "bundle-inputs/{}/{i:04}/{}.tar.gz",
            "k".repeat(40),
            "n".repeat(80)
        ));
    }
    for k in &keys {
        s.put_object("bkt", k, k.as_bytes(), "t", None)
            .await
            .unwrap();
    }
    keys.sort();

    // Reference model: the S3 flat keyspace over the sorted key list.
    let model = |prefix: &str, delim: Option<&str>| -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = Vec::new();
        for k in keys.iter().filter(|k| k.starts_with(prefix)) {
            let e = match delim.and_then(|d| k[prefix.len()..].find(d).map(|i| (i, d))) {
                Some((i, d)) => (k[..prefix.len() + i + d.len()].to_string(), true),
                None => (k.clone(), false),
            };
            if !out.contains(&e) {
                out.push(e);
            }
        }
        out.sort();
        out
    };

    let deep = "docs/".to_string() + &"d".repeat(200) + "/";
    let prefixes = [
        "".to_string(),
        "docs/".into(),
        "bundle-inputs/".into(),
        format!("bundle-inputs/{}/00", "k".repeat(40)),
        deep.clone(),
        deep.clone() + "deep/f",
        shared_head.clone(),
        format!("{shared_head}/"),
        "é".repeat(44),
        "é".repeat(77),
        straddle.clone(),
        "docs/".to_string() + &"g".repeat(100),
        "z".repeat(1000),
        "nope/".into(),
    ];
    for prefix in &prefixes {
        for delim in [None, Some("/"), Some("deep/")] {
            for page in [1usize, 2, 7, 1000] {
                let want = model(prefix, delim);
                let mut got: Vec<(String, bool)> = Vec::new();
                let mut after: Option<String> = None;
                loop {
                    let p = s
                        .list_v2("bkt", prefix, delim, after.as_deref(), page)
                        .await
                        .unwrap();
                    let mut entries: Vec<(String, bool)> = p
                        .objects
                        .iter()
                        .map(|m| (m.key.clone(), false))
                        .chain(p.common_prefixes.iter().map(|c| (c.clone(), true)))
                        .collect();
                    entries.sort();
                    assert!(entries.len() <= page);
                    got.extend(entries);
                    if !p.is_truncated {
                        break;
                    }
                    after = p.next_continuation_token;
                    assert!(after.is_some());
                }
                assert_eq!(got, want, "prefix={prefix:?} delim={delim:?} page={page}");
            }
        }
    }
}

/// Listings of one store queue past `MAX_CONCURRENT_LISTS` instead of running at
/// once, and all complete.
#[tokio::test]
async fn concurrent_listings_are_bounded_and_all_complete() {
    let s = std::sync::Arc::new(ObjectStore::open(root("listcap")).unwrap());
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "a", &b"x"[..], "t", None)
        .await
        .unwrap();
    let held = s
        .inner
        .list_permits
        .acquire_many(MAX_CONCURRENT_LISTS as u32)
        .await
        .unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..3 * MAX_CONCURRENT_LISTS {
        let s = s.clone();
        tasks.spawn(async move {
            s.list_objects("bkt", "", None, 10)
                .await
                .unwrap()
                .objects
                .len()
        });
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        tasks.try_join_next().is_none(),
        "a listing ran past the cap"
    );
    drop(held);
    while let Some(n) = tasks.join_next().await {
        assert_eq!(n.unwrap(), 1);
    }
}
