//! The tenant route table (`_routes.json`): prefix → typed backend (server or function).

use std::path::Path;

/// A backend kind a tenant route can target. Resolved at the agent's deserialization
/// boundary ONLY (from `_routes.json` in this VM's host-built metadata image) — the proxy
/// stays unaware of function-vs-server (P0-INGRESS-HOST-TRUST). An unknown kind is dropped
/// (fail-closed) at load.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum RouteKind {
    Server,
    Function,
}

pub(crate) struct RouteEntry {
    pub(crate) prefix: String,
    /// Target backend name (server or function) within this project.
    pub(crate) name: String,
    pub(crate) kind: RouteKind,
}

pub(crate) fn load_route_config(serve_dir: &Path) -> Vec<RouteEntry> {
    let routes_path = serve_dir.join("_routes.json");
    if !routes_path.exists() {
        return Vec::new();
    }

    let content = match std::fs::read_to_string(&routes_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let routes: std::collections::HashMap<String, jkbase_common::config::RouteTarget> =
        match serde_json::from_str(&content) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

    let mut routes: Vec<RouteEntry> = routes
        .iter()
        .filter_map(|(prefix, target)| {
            // Typed backend kind; an unknown service is dropped (forward-compat + fail-closed)
            // rather than silently treated as a server.
            let kind = match target.service.as_str() {
                "server" => RouteKind::Server,
                "function" => RouteKind::Function,
                _ => return None,
            };
            Some(RouteEntry {
                prefix: prefix.clone(),
                name: target.name.clone(),
                kind,
            })
        })
        .collect();
    // The request loop takes the first match, so the most specific prefix must come first:
    // `/api/projects/*` wins over `/api/*` (the nginx `location` rule). `_routes.json` is
    // an unordered map, so without this, overlapping prefixes matched in whatever order
    // the map happened to iterate — differently across restarts. Ties break by name for a
    // stable order.
    routes.sort_by(|a, b| {
        let len = |r: &RouteEntry| r.prefix.trim_end_matches('*').len();
        len(b).cmp(&len(a)).then_with(|| a.prefix.cmp(&b.prefix))
    });
    routes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_config_maps_kinds_and_drops_unknown() {
        let dir = std::env::temp_dir().join(format!("jkagent-routes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // server + function are typed; an unknown service is dropped (fail-closed), never
        // silently treated as a server.
        std::fs::write(
            dir.join("_routes.json"),
            r#"{
              "/api": {"service":"function","name":"api"},
              "/":    {"service":"server","name":"web"},
              "/x":   {"service":"bogus","name":"x"}
            }"#,
        )
        .unwrap();
        let routes = load_route_config(&dir);
        assert_eq!(routes.len(), 2, "the unknown-service route must be dropped");
        let api = routes.iter().find(|r| r.prefix == "/api").unwrap();
        assert_eq!(api.kind, RouteKind::Function);
        assert_eq!(api.name, "api");
        let web = routes.iter().find(|r| r.prefix == "/").unwrap();
        assert_eq!(web.kind, RouteKind::Server);
        assert!(!routes.iter().any(|r| r.prefix == "/x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Overlapping route prefixes resolve to the most specific one, whatever order the
    /// unordered `_routes.json` map parses in.
    #[test]
    fn routes_are_ordered_longest_prefix_first() {
        let dir = std::env::temp_dir().join(format!("jkagent-route-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("_routes.json"),
            r#"{
              "/*":             {"service":"server","name":"web"},
              "/api/*":         {"service":"server","name":"accounts"},
              "/api/projects/*":{"service":"server","name":"store"},
              "/api":           {"service":"server","name":"bare"},
              "/":              {"service":"server","name":"root"}
            }"#,
        )
        .unwrap();
        let order: Vec<String> = load_route_config(&dir)
            .into_iter()
            .map(|r| r.prefix)
            .collect();
        assert_eq!(order, ["/api/projects/*", "/api/*", "/api", "/", "/*"]);
        let first = |path: &str| {
            load_route_config(&dir)
                .into_iter()
                .find(|r| path.starts_with(r.prefix.trim_end_matches('*')))
                .map(|r| r.name)
        };
        assert_eq!(first("/api/projects/7").as_deref(), Some("store"));
        assert_eq!(first("/api/me").as_deref(), Some("accounts"));
        assert_eq!(first("/index.html").as_deref(), Some("root"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
