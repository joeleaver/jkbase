//! Serving-level tests: decoding, folder indexes, SPA fallback, mounts, Range/conditional.

use super::*;
use http_body_util::BodyExt;
use std::fs;

/// `serve_static` as the image-root/site handlers call it: the client URI is `path`.
async fn serve_at(
    root: &Path,
    path: &str,
    spa: bool,
    block_internal: bool,
    conds: &ReqConds,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let uri: Uri = path.parse().unwrap();
    serve_static(root, path, &uri, spa, block_internal, conds).await
}

async fn status(root: &Path, path: &str, block_internal: bool) -> u16 {
    serve_at(root, path, false, block_internal, &ReqConds::default())
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn serve_conds(root: &Path, path: &str, conds: ReqConds) -> (u16, HeaderMap, Vec<u8>) {
    let resp = serve_at(root, path, false, false, &conds).await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn static_range_conditional_and_validators() {
    let dir = std::env::temp_dir().join(format!("ss-range-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("data.bin"), b"0123456789").unwrap();

    // Full GET: 200 + validators + Accept-Ranges.
    let (st, h, body) = serve_conds(&dir, "/data.bin", ReqConds::default()).await;
    assert_eq!(st, 200);
    assert_eq!(h.get("accept-ranges").unwrap(), "bytes");
    assert!(h.get("etag").is_some());
    assert!(h.get("last-modified").is_some());
    assert_eq!(body, b"0123456789");
    let etag = h.get("etag").unwrap().to_str().unwrap().to_string();

    // Range: 206 + Content-Range + slice.
    let (st, h, body) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            range: Some("bytes=2-5".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 206);
    assert_eq!(h.get("content-range").unwrap(), "bytes 2-5/10");
    assert_eq!(body, b"2345");

    // Suffix range.
    let (st, _, body) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            range: Some("bytes=-3".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 206);
    assert_eq!(body, b"789");

    // If-Range naming another version: the whole file, not a slice of this one.
    let (st, _, body) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            range: Some("bytes=2-5".into()),
            if_range: Some("\"other\"".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body, b"0123456789");
    // ...and naming this one: the slice.
    let (st, _, body) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            range: Some("bytes=2-5".into()),
            if_range: Some(etag.clone()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 206);
    assert_eq!(body, b"2345");

    // Unsatisfiable: 416 + bytes */10.
    let (st, h, _) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            range: Some("bytes=100-200".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 416);
    assert_eq!(h.get("content-range").unwrap(), "bytes */10");

    // If-None-Match with the current etag: 304, empty body.
    let (st, _, body) = serve_conds(
        &dir,
        "/data.bin",
        ReqConds {
            if_none_match: Some(etag),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 304);
    assert!(body.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fallthrough_blocks_internal_control_files() {
    let dir = std::env::temp_dir().join(format!("ss-guard-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("_servers")).unwrap();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("_servers/api.json"), r#"{"env":{"SECRET":"x"}}"#).unwrap();
    fs::write(dir.join("_layerpaths.json"), "[]").unwrap();
    fs::write(dir.join("index.html"), "<h1>ok</h1>").unwrap();
    fs::write(dir.join("assets/app.js"), "console.log(1)").unwrap();

    // Internal `_`-prefixed files are blocked at the image-root fallthrough,
    // including via `//`, `./`, and `dir/../` normalizations onto a real path.
    for p in [
        "/_servers/api.json",
        "//_servers/api.json",
        "/./_servers/api.json",
        "/assets/../_servers/api.json",
        "/_layerpaths.json",
    ] {
        assert_eq!(
            status(&dir, p, true).await,
            404,
            "fallthrough must block {p}"
        );
    }

    // Legit non-internal content is still served.
    assert_eq!(status(&dir, "/assets/app.js", true).await, 200);
    assert_eq!(status(&dir, "/index.html", true).await, 200);

    // Site serving (block_internal=false) keeps `_`-prefixed framework dirs.
    fs::create_dir_all(dir.join("_next")).unwrap();
    fs::write(dir.join("_next/app.js"), "x").unwrap();
    assert_eq!(
        status(&dir, "/_next/app.js", false).await,
        200,
        "sites allow _next/"
    );
    assert_eq!(
        status(&dir, "/_next/app.js", true).await,
        404,
        "fallthrough blocks _next/"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cache_control_by_asset_class() {
    let dir = std::env::temp_dir().join(format!("ss-cache-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.html"), "<h1>ok</h1>").unwrap();
    fs::write(dir.join("app-8f3a2b1c_bg.wasm"), b"\0asm").unwrap();
    fs::write(dir.join("index.4e2f8a91.js"), "x").unwrap();
    fs::write(dir.join("logo.png"), b"png").unwrap();

    let cc = |h: &HeaderMap| {
        h.get("cache-control")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };

    // HTML must revalidate so redeploys are seen.
    let (_, h, _) = serve_conds(&dir, "/index.html", ReqConds::default()).await;
    assert_eq!(cc(&h), "no-cache");

    // Fingerprinted assets are immutable-forever (trunk wasm + Vite js).
    let (_, h, _) = serve_conds(&dir, "/app-8f3a2b1c_bg.wasm", ReqConds::default()).await;
    assert_eq!(cc(&h), "public, max-age=31536000, immutable");
    let (_, h, _) = serve_conds(&dir, "/index.4e2f8a91.js", ReqConds::default()).await;
    assert_eq!(cc(&h), "public, max-age=31536000, immutable");

    // Un-hashed asset → short max-age (still ETag-revalidated once stale).
    let (_, h, _) = serve_conds(&dir, "/logo.png", ReqConds::default()).await;
    assert_eq!(cc(&h), "public, max-age=3600");

    // The policy rides 206 (Range) and 304 (conditional) responses too.
    let (st, h, _) = serve_conds(
        &dir,
        "/app-8f3a2b1c_bg.wasm",
        ReqConds {
            range: Some("bytes=0-1".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 206);
    assert_eq!(cc(&h), "public, max-age=31536000, immutable");

    let (_, h, _) = serve_conds(&dir, "/index.html", ReqConds::default()).await;
    let etag = h.get("etag").unwrap().to_str().unwrap().to_string();
    let (st, h, _) = serve_conds(
        &dir,
        "/index.html",
        ReqConds {
            if_none_match: Some(etag),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(st, 304);
    assert_eq!(cc(&h), "no-cache");

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spa_fallback_only_for_route_like_paths() {
    let dir = std::env::temp_dir().join(format!("ss-spa-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.html"), "<h1>app</h1>").unwrap();

    // Missing route-like path → SPA fallback serves index.html (no-cache).
    let resp = serve_at(
        &dir,
        "/some/client/route",
        true,
        false,
        &ReqConds::default(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-cache");
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/html; charset=utf-8"
    );

    // Missing hashed asset → 404, NOT index.html served as wasm.
    for missing in [
        "/app-deadbeef_bg.wasm",
        "/app-deadbeef.js",
        "/style-deadbeef.css",
    ] {
        let resp = serve_at(&dir, missing, true, false, &ReqConds::default())
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            404,
            "asset {missing} must 404, not SPA-fallback"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

/// A fresh directory under the temp dir, unique to this test and process.
fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ss-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

async fn get(root: &Path, path: &str, spa: bool, bi: bool) -> (u16, HeaderMap, Vec<u8>) {
    let resp = serve_at(root, path, spa, bi, &ReqConds::default())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn percent_encoded_paths_are_decoded() {
    let dir = scratch("decode");
    fs::create_dir_all(dir.join("My Photos")).unwrap();
    fs::write(dir.join("My Photos/pic one.JPG"), b"jpg").unwrap();
    fs::write(dir.join("café.html"), "<p>é</p>").unwrap();
    fs::write(dir.join("a+b.txt"), "plus").unwrap();

    let (st, h, body) = get(&dir, "/My%20Photos/pic%20one.JPG", false, false).await;
    assert_eq!(st, 200);
    assert_eq!(body, b"jpg");
    assert_eq!(h.get("content-type").unwrap(), "image/jpeg");
    assert_eq!(get(&dir, "/caf%C3%A9.html", false, false).await.0, 200);
    assert_eq!(get(&dir, "/a+b.txt", false, false).await.0, 200);
    assert_eq!(get(&dir, "/a%2Bb.txt", false, false).await.0, 200);
    // `+` is not a space in a path.
    assert_eq!(
        get(&dir, "/My+Photos/pic+one.JPG", false, false).await.0,
        404
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn decoding_cannot_escape_the_root_or_reach_internal_files() {
    let outer = scratch("escape");
    let dir = outer.join("site");
    fs::create_dir_all(dir.join("_servers")).unwrap();
    fs::create_dir_all(dir.join("pub")).unwrap();
    fs::write(outer.join("secret.txt"), "SECRET").unwrap();
    fs::create_dir_all(outer.join("elsewhere")).unwrap();
    fs::write(outer.join("elsewhere/index.html"), "SECRET").unwrap();
    fs::write(dir.join("_servers/api.json"), "SECRET").unwrap();
    fs::write(dir.join("index.html"), "ok").unwrap();
    std::os::unix::fs::symlink(&outer, dir.join("up")).unwrap();
    std::os::unix::fs::symlink(outer.join("elsewhere"), dir.join("away")).unwrap();

    for spa in [false, true] {
        for (path, want) in [
            // Encoded dot segments and separators: refused, never resolved.
            ("/%2e%2e/secret.txt", 404),
            ("/%2E%2E/secret.txt", 404),
            ("/pub/%2e%2e/%2e%2e/secret.txt", 404),
            ("/..%2Fsecret.txt", 400),
            ("/pub%2F..%2F..%2Fsecret.txt", 400),
            ("/%2e%2e%2fsecret.txt", 400),
            ("/%2F%2E%2E%2Fsecret.txt", 400),
            // NUL and malformed escapes.
            ("/index.html%00", 400),
            ("/index.html%00.png", 400),
            ("/%", 400),
            ("/%zz", 400),
            ("/index.html%2", 400),
            // Double encoding decodes once: `%252e` is the literal name `%2e`.
            ("/%252e%252e/secret.txt", 404),
            // Symlinks out of the root: neither the file nor a folder redirect.
            ("/up/secret.txt", 404),
            ("/away/", 404),
            ("/away/index.html", 404),
        ] {
            let (st, h, body) = get(&dir, path, spa, false).await;
            assert_ne!(body, b"SECRET", "{path} (spa={spa}) leaked");
            assert!(h.get("location").is_none(), "{path} (spa={spa}) redirected");
            if !(spa && st == 200) {
                assert_eq!(st, want, "{path} (spa={spa})");
            }
        }
        // `/away` must not even confirm the outside folder exists.
        let (st, h, _) = get(&dir, "/away", spa, false).await;
        assert!(
            h.get("location").is_none() && st != 301,
            "/away (spa={spa})"
        );
    }

    // The `_` block holds against an encoded underscore and a folder index.
    fs::write(dir.join("_servers/index.html"), "SECRET").unwrap();
    for path in [
        "/%5Fservers/api.json",
        "/%5fservers/api.json",
        "/_servers/",
        "/_servers",
        "/pub/%2E%2E/_servers/api.json",
    ] {
        let (st, h, body) = get(&dir, path, false, true).await;
        assert_ne!(body, b"SECRET", "{path}");
        assert!(st == 404 || st == 400, "{path}: {st}");
        assert!(h.get("location").is_none(), "{path}");
    }

    let _ = fs::remove_dir_all(&outer);
}

#[tokio::test]
async fn folders_serve_their_index_and_redirect_to_slash() {
    let dir = scratch("index");
    fs::create_dir_all(dir.join("sarah")).unwrap();
    fs::create_dir_all(dir.join("old")).unwrap();
    fs::create_dir_all(dir.join("ssi")).unwrap();
    fs::create_dir_all(dir.join("My Stuff")).unwrap();
    fs::create_dir_all(dir.join("empty")).unwrap();
    fs::write(dir.join("index.htm"), "root-htm").unwrap();
    fs::write(dir.join("sarah/index.html"), "sarah").unwrap();
    fs::write(dir.join("sarah/index.htm"), "not me").unwrap();
    fs::write(dir.join("old/index.htm"), "old").unwrap();
    fs::write(dir.join("ssi/index.shtml"), "ssi").unwrap();
    fs::write(dir.join("My Stuff/index.html"), "mine").unwrap();
    fs::write(dir.join("page.html"), "page").unwrap();

    // Folder form serves the first index that exists, root included.
    for (path, want) in [
        ("/", "root-htm"),
        ("/sarah/", "sarah"),
        ("/old/", "old"),
        ("/ssi/", "ssi"),
        ("/My%20Stuff/", "mine"),
    ] {
        let (st, h, body) = get(&dir, path, false, false).await;
        assert_eq!((st, body.as_slice()), (200, want.as_bytes()), "{path}");
        assert_eq!(h.get("content-type").unwrap(), "text/html; charset=utf-8");
        assert_eq!(h.get("cache-control").unwrap(), "no-cache");
    }

    // No slash → 301 to the folder form, relative, still encoded, query kept.
    for (path, loc) in [
        ("/sarah", "./sarah/"),
        ("/sarah?x=1&y=%20", "./sarah/?x=1&y=%20"),
        ("/My%20Stuff", "./My%20Stuff/"),
        ("/ssi?", "./ssi/?"),
    ] {
        let uri: Uri = path.parse().unwrap();
        let resp = serve_static(&dir, uri.path(), &uri, false, false, &ReqConds::default())
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 301, "{path}");
        assert_eq!(resp.headers().get("location").unwrap(), loc, "{path}");
    }

    // A folder without an index, and a file asked for as a folder, are not found.
    assert_eq!(get(&dir, "/empty/", false, false).await.0, 404);
    assert_eq!(get(&dir, "/empty", false, false).await.0, 404);
    assert_eq!(get(&dir, "/page.html/", false, false).await.0, 404);
    assert_eq!(get(&dir, "/page.html", false, false).await.0, 200);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spa_sites_keep_their_fallback_beside_folder_indexes() {
    let dir = scratch("spa-index");
    fs::create_dir_all(dir.join("docs")).unwrap();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("index.html"), "app").unwrap();
    fs::write(dir.join("docs/index.html"), "docs").unwrap();

    assert_eq!(get(&dir, "/docs/", true, false).await.2, b"docs");
    assert_eq!(get(&dir, "/docs", true, false).await.0, 301);
    // A folder with no index, and an unknown route, get the app shell.
    assert_eq!(get(&dir, "/assets/", true, false).await.2, b"app");
    assert_eq!(get(&dir, "/assets", true, false).await.2, b"app");
    assert_eq!(get(&dir, "/user/42", true, false).await.2, b"app");

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mounted_site_redirects_keep_the_mount_prefix() {
    let dir = scratch("mount");
    fs::create_dir_all(dir.join("sarah")).unwrap();
    fs::write(dir.join("index.html"), "site").unwrap();
    fs::write(dir.join("sarah/index.html"), "sarah").unwrap();

    // `select_site` hands a site mounted at `/byhis` the path below the mount; the
    // client URI still carries it. Each relative Location resolves back under it.
    for (client, sub, loc) in [
        ("/byhis", "", "./byhis/"),
        ("/byhis?q=1", "", "./byhis/?q=1"),
        ("/byhis/sarah", "/sarah", "./sarah/"),
    ] {
        let uri: Uri = client.parse().unwrap();
        for spa in [false, true] {
            let resp = handle_static_with_path(&dir, sub, &uri, spa, &ReqConds::default())
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 301, "{client}");
            assert_eq!(resp.headers().get("location").unwrap(), loc, "{client}");
        }
    }
    let uri: Uri = "/byhis/".parse().unwrap();
    let resp = handle_static_with_path(&dir, "/", &uri, false, &ReqConds::default())
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn malformed_and_encoded_paths_meet_the_spa_fallback() {
    let dir = scratch("spa-malformed");
    fs::write(dir.join("index.html"), "app").unwrap();

    // A bare `%` in a route: the app on an SPA site, 400 elsewhere.
    assert_eq!(get(&dir, "/tag/100%", true, false).await.2, b"app");
    assert_eq!(get(&dir, "/tag/100%", false, false).await.0, 400);
    // A malformed path that looks like an asset is not handed the app shell.
    assert_eq!(get(&dir, "/x%zz.js", true, false).await.0, 400);
    // A missing asset is recognised after decoding (`%2E` is `.`).
    assert_eq!(get(&dir, "/app-deadbeef%2Ejs", true, false).await.0, 404);
    assert_eq!(get(&dir, "/app-deadbeef%2Ewasm", true, false).await.0, 404);
    // Dot segments are refused even on an SPA site.
    assert_eq!(get(&dir, "/a/%2e%2e/index.html", true, false).await.0, 404);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn empty_client_path_is_the_root_not_a_redirect() {
    let dir = scratch("authority");
    fs::write(dir.join("index.html"), "root").unwrap();
    let uri: Uri = "example.com:80".parse().unwrap();
    assert_eq!(uri.path(), "");
    let resp = serve_static(&dir, "", &uri, false, true, &ReqConds::default())
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("location").is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn folder_index_honors_conditional_and_range() {
    let dir = scratch("index-conds");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/index.shtml"), "0123456789").unwrap();

    let (st, h, _) = serve_conds(&dir, "/sub/", ReqConds::default()).await;
    assert_eq!(st, 200);
    let etag = h.get("etag").unwrap().to_str().unwrap().to_string();
    let (st, _, body) = serve_conds(
        &dir,
        "/sub/",
        ReqConds {
            if_none_match: Some(etag),
            ..Default::default()
        },
    )
    .await;
    assert_eq!((st, body.len()), (304, 0));
    let (st, h, body) = serve_conds(
        &dir,
        "/sub/",
        ReqConds {
            range: Some("bytes=2-4".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!((st, body.as_slice()), (206, &b"234"[..]));
    assert_eq!(h.get("content-type").unwrap(), "text/html; charset=utf-8");

    let _ = fs::remove_dir_all(&dir);
}
