//! Loading this VM's routing tables — `_routes.json` and `_sites.json` from the host-built
//! metadata image — for `jkbase_routing`, which makes the routing decision itself.

use jkbase_routing::tables::{TableError, parse_routes_in_vm, parse_sites_in_vm};
use jkbase_routing::{RouteEntry, SiteEntry, Tables};
use std::path::Path;
use tracing::warn;

/// The deployment's tables, parsed with the in-VM rules: as lenient as the agent has always
/// been, so a deployment that went live before deploy intake enforced the strict limits (more
/// than `MAX_SITES` sites, a site named `docs.v2`) still serves after the agent upgrades. A
/// missing, unreadable or malformed table is empty, as it always was. A site whose directory
/// is missing is dropped ([`Tables::retain_sites`]).
pub(crate) fn load_tables(serve_dir: &Path) -> Tables {
    let routes: Vec<RouteEntry> = load(serve_dir, "_routes.json", parse_routes_in_vm);
    let sites: Vec<SiteEntry> = load(serve_dir, "_sites.json", parse_sites_in_vm);
    let mut tables = Tables {
        routes,
        sites,
        ..Tables::default()
    };
    let Ok(()) = tables
        .retain_sites(|s| Ok::<_, std::convert::Infallible>(serve_dir.join(s.dir_name()).exists()));
    tables
}

fn load<T>(serve_dir: &Path, file: &str, parse: fn(&[u8]) -> Result<Vec<T>, TableError>) -> Vec<T> {
    let Ok(bytes) = std::fs::read(serve_dir.join(file)) else {
        return Vec::new();
    };
    parse(&bytes).unwrap_or_else(|e| {
        warn!(file, error = %e, "routing table unreadable");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sites whose directory is missing are dropped; a malformed table is empty; what the strict
    /// rules refuse still loads.
    #[test]
    fn loads_the_tables_from_the_image() {
        let dir = std::env::temp_dir().join(format!("jkagent-tables-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("_site_here")).unwrap();
        std::fs::write(
            dir.join("_sites.json"),
            r#"[{"name":"here","public":".","spa":true,"prefix":"/"},
                {"name":"gone","public":".","spa":false,"prefix":"/gone"}]"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("_routes.json"),
            r#"{"/api": {"service":"server","name":"api"}}"#,
        )
        .unwrap();
        let t = load_tables(&dir);
        let names: Vec<&str> = t.sites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["here"]);
        assert_eq!(t.routes.len(), 1);

        // What the strict intake rules refuse but an older deploy may have shipped: a
        // dotted site name and more than MAX_SITES sites still load, every one.
        let mut sites = vec![serde_json::json!(
            {"name": "docs.v2", "public": ".", "spa": false, "prefix": "/docs"}
        )];
        std::fs::create_dir_all(dir.join("_site_docs.v2")).unwrap();
        for i in 0..jkbase_routing::tables::MAX_SITES {
            std::fs::create_dir_all(dir.join(format!("_site_s{i}"))).unwrap();
            sites.push(serde_json::json!(
                {"name": format!("s{i}"), "public": ".", "spa": false, "prefix": format!("/s{i}")}
            ));
        }
        std::fs::write(dir.join("_sites.json"), serde_json::to_vec(&sites).unwrap()).unwrap();
        let t = load_tables(&dir);
        assert_eq!(t.sites.len(), jkbase_routing::tables::MAX_SITES + 1);
        assert!(t.sites.iter().any(|s| s.name == "docs.v2"));

        // A malformed table is empty, as it always was.
        std::fs::write(dir.join("_sites.json"), "not json").unwrap();
        std::fs::write(dir.join("_routes.json"), "[]").unwrap();
        let t = load_tables(&dir);
        assert!(t.sites.is_empty() && t.routes.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        let t = load_tables(&dir);
        assert!(t.sites.is_empty() && t.routes.is_empty());
    }
}
