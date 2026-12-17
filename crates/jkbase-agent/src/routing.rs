//! Loading this VM's routing tables — `_routes.json` and `_sites.json` from the host-built
//! metadata image — for `jkbase_routing`, which makes the routing decision itself.

use jkbase_routing::tables::{MAX_TABLE_BYTES, TableError, parse_routes, parse_sites};
use jkbase_routing::{RouteEntry, SiteEntry, Tables};
use std::io::Read;
use std::path::Path;
use tracing::warn;

/// The deployment's tables. A missing, unreadable or refused table is empty — the VM then
/// routes as if it were never declared, as it always has for an unparseable one. A site whose
/// directory is missing is dropped.
pub(crate) fn load_tables(serve_dir: &Path) -> Tables {
    let routes: Vec<RouteEntry> = load(serve_dir, "_routes.json", parse_routes);
    let sites: Vec<SiteEntry> = load(serve_dir, "_sites.json", parse_sites)
        .into_iter()
        .filter(|s| serve_dir.join(s.dir_name()).exists())
        .collect();
    Tables { routes, sites }
}

fn load<T>(serve_dir: &Path, file: &str, parse: fn(&[u8]) -> Result<Vec<T>, TableError>) -> Vec<T> {
    let Ok(f) = std::fs::File::open(serve_dir.join(file)) else {
        return Vec::new();
    };
    // Read one byte past the limit, so an oversized table is refused without reading it all.
    let mut bytes = Vec::new();
    if f.take(MAX_TABLE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    parse(&bytes).unwrap_or_else(|e| {
        warn!(file, error = %e, "routing table refused");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sites whose directory is missing are dropped; a refused table is empty.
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

        std::fs::write(
            dir.join("_sites.json"),
            r#"[{"name":"here","public":".","spa":true,"prefix":"/"},
                {"name":"../x","public":".","spa":false,"prefix":"/x"}]"#,
        )
        .unwrap();
        std::fs::write(dir.join("_routes.json"), vec![b' '; MAX_TABLE_BYTES + 1]).unwrap();
        let t = load_tables(&dir);
        assert!(t.sites.is_empty() && t.routes.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        let t = load_tables(&dir);
        assert!(t.sites.is_empty() && t.routes.is_empty());
    }
}
