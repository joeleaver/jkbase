//! A raw upload's `_sites.json` / `_routes.json` are held to the strict routing rules at intake:
//! a table the host-side parser would refuse must never go live, or every site of the deploy
//! would vanish from that reader. Refused like any precheck: 409, `live` untouched.

use super::*;

fn sites_json(names: impl IntoIterator<Item = String>) -> String {
    let sites: Vec<_> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            serde_json::json!({"name": name, "public": ".", "spa": false, "prefix": format!("/s{i}")})
        })
        .collect();
    serde_json::to_string(&sites).unwrap()
}

#[tokio::test]
async fn deploy_refuses_routing_tables_the_strict_parser_refuses() {
    let h = spawn("routing-tables").await;
    let ok = h.deploy(&[("index.html", "v1")]).await;
    assert_eq!(ok.status().as_u16(), 200, "{}", ok.text().await.unwrap());

    let max = jkbase_routing::tables::MAX_SITES;
    let crowded = sites_json((0..=max).map(|i| format!("s{i}")));
    let dotted = sites_json(["www".to_string(), "docs.v2".to_string()]);
    let routes: serde_json::Map<_, _> = (0..=jkbase_routing::tables::MAX_ROUTES)
        .map(|i| {
            (
                format!("/r{i}"),
                serde_json::json!({"service": "server", "name": "web"}),
            )
        })
        .collect();
    let routes = serde_json::to_string(&routes).unwrap();
    for (file, body, expect) in [
        ("_sites.json", crowded.as_str(), "more than the 256 allowed"),
        (
            "_sites.json",
            dotted.as_str(),
            r#"invalid site name \"docs.v2\""#, // JSON-escaped in the error body
        ),
        ("_sites.json", "{}", "not valid table JSON"),
        (
            "_routes.json",
            routes.as_str(),
            "more than the 1024 allowed",
        ),
    ] {
        let r = h.deploy(&[("index.html", "v2"), (file, body)]).await;
        assert_eq!(r.status().as_u16(), 409, "{file}: {expect}");
        let text = r.text().await.unwrap();
        assert!(text.contains(file) && text.contains(expect), "{text}");
        assert!(same(&h.live_target(), &h.version_dir(1)), "{expect}");
        assert_eq!(h.current_version(), Some(1));
        assert_eq!(
            h.version_dirs(),
            vec!["v1"],
            "{expect}: refused tree removed"
        );
    }
    // The precheck callback never saw a refused tree.
    assert_eq!(h.prechecked.lock().unwrap().len(), 1);

    // A symlinked table is not read through; the sidecar symlink check refuses it.
    let victim = h.version_dir(1).join("index.html");
    let body = artifact_with_links(
        &[("index.html", "v2")],
        &[("_sites.json", victim.to_str().unwrap())],
    );
    let r = h.deploy_raw(body).await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(r.text().await.unwrap().contains("symlink"));

    // A table that is not a file is refused.
    let r = h
        .deploy(&[("index.html", "v2"), ("_routes.json/x", "")])
        .await;
    assert_eq!(r.status().as_u16(), 409);
    assert!(r.text().await.unwrap().contains("not a regular file"));

    // At the limits, with every allowed name shape, the deploy goes live.
    let at_limit = sites_json((0..max).map(|i| format!("_s-{i}")));
    let r = h
        .deploy(&[("index.html", "v2"), ("_sites.json", at_limit.as_str())])
        .await;
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    // (The symlink refusal above came from activation, which had already allocated a version.)
    let v = h.current_version().unwrap();
    assert!(v > 1 && same(&h.live_target(), &h.version_dir(v)));
}
