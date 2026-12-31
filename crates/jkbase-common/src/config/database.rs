//! `[database]`: a managed RhypeDB instance — engine, placement tier and data-disk size,
//! each resolved fail-closed.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `[database]` — a managed RhypeDB instance for the project. Mirrors the
/// `[servers.*]`/`[sites.*]` typed-section pattern: an `engine` resolver that fails
/// closed on an unknown value (a typo must abort the deploy, never silently skip
/// provisioning). See `docs/managed-rhypedb-design.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// Database engine. Only `rhypedb` is supported today; an unknown value is
    /// rejected at preflight (mirrors [`SiteConfig::build_strategy`]). Omitted →
    /// the default (and only) engine.
    ///
    /// [`SiteConfig::build_strategy`]: super::SiteConfig::build_strategy
    #[serde(default)]
    pub engine: Option<String>,
    /// Schema file (RhypeDB SDL) in the uploaded source tree, e.g. `"schema.rhype"`.
    /// REQUIRED — a managed DB with no schema has nothing to serve.
    pub schema: String,
    /// Security-rules file (RhypeDB rules) in the source tree. OPTIONAL for v1
    /// ("managed RhypeDB for your own backend": the DB is reachable only by the
    /// project's own app, trusted by the tenant). REQUIRED before the DB is exposed
    /// to untrusted clients (the Firestore-style tier).
    #[serde(default)]
    pub rules: Option<String>,
    /// Persistent data-disk size for the DB, e.g. `"4GiB"`. The platform default
    /// data disk is too small for a real DB; this sizes the DB's own volume,
    /// parsed host-side at deploy. Omitted → the platform default.
    #[serde(default)]
    pub size: Option<String>,
    /// Placement tier (P2). `colocated` (default) runs the DB as a second supervised
    /// process inside the project's app VM (the v1/GA shape). `dedicated` runs it in a
    /// **sibling DB VM** — noisy-neighbor isolation + per-role sizing, and the required
    /// posture before any untrusted client reaches the engine. Opt-in: co-located stays
    /// the default so the existing fleet is untouched. Unknown value → rejected at
    /// preflight (fail-closed, mirrors [`Self::engine`]).
    #[serde(default)]
    pub tier: Option<String>,
}

/// Resolved database engine. Only RhypeDB exists today; the enum is the fail-closed
/// boundary so the deploy path rejects an unknown `engine` rather than provisioning
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseEngine {
    Rhypedb,
}

/// Resolved DB placement tier (P2). The fail-closed boundary for `[database].tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseTier {
    /// DB co-located in the app VM on loopback (v1/GA default).
    Colocated,
    /// DB in a dedicated sibling VM, reached host-mediated (P2).
    Dedicated,
}

/// Parse a human data-disk size (`"4GiB"`, `"512MiB"`, `"1GB"`, `"2G"`, `"1048576"`)
/// into bytes. Binary (`KiB`/`MiB`/`GiB`/`TiB`) and decimal (`KB`/`MB`/`GB`/`TB`, or a
/// bare `K`/`M`/`G`/`T` = decimal) suffixes, case-insensitive; a bare number is bytes.
/// Fails closed on a malformed value so a typo aborts the deploy.
fn parse_size_bytes(s: &str) -> Result<u64> {
    let t = s.trim();
    if t.is_empty() {
        anyhow::bail!("empty size");
    }
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let num: f64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid size number in {s:?}"))?;
    if !num.is_finite() || num < 0.0 {
        anyhow::bail!("invalid size {s:?}");
    }
    let kib = 1024.0_f64;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "ki" | "kib" => kib,
        "m" | "mb" => 1e6,
        "mi" | "mib" => kib.powi(2),
        "g" | "gb" => 1e9,
        "gi" | "gib" => kib.powi(3),
        "t" | "tb" => 1e12,
        "ti" | "tib" => kib.powi(4),
        other => anyhow::bail!("unknown size unit {other:?} in {s:?}"),
    };
    Ok((num * mult).ceil() as u64)
}

/// A data-disk size in whole MiB (rounded up), the unit the host sizes disks in.
pub(super) fn parse_size_mib(s: &str) -> Result<u64> {
    const MIB: u64 = 1024 * 1024;
    let mib = parse_size_bytes(s)?.div_ceil(MIB);
    if mib == 0 {
        anyhow::bail!("{s:?} rounds to 0 MiB (too small)");
    }
    Ok(mib)
}

impl DatabaseConfig {
    /// Resolve the `engine` field. Omitted/empty → RhypeDB (the only engine);
    /// errors on an unrecognised value so `engine = "rhypdb"` fails the deploy
    /// instead of quietly provisioning no database.
    pub fn engine(&self) -> Result<DatabaseEngine> {
        match self.engine.as_deref().map(str::trim) {
            None | Some("") | Some("rhypedb") => Ok(DatabaseEngine::Rhypedb),
            Some(other) => {
                anyhow::bail!("unknown database engine {other:?} (expected \"rhypedb\")")
            }
        }
    }

    /// Resolve the `tier` field. Omitted/empty → `Colocated` (the v1/GA default);
    /// errors on an unrecognised value so `tier = "dedcated"` fails the deploy instead
    /// of silently co-locating a DB the tenant asked to isolate.
    pub fn tier(&self) -> Result<DatabaseTier> {
        match self.tier.as_deref().map(str::trim) {
            None | Some("") | Some("colocated") => Ok(DatabaseTier::Colocated),
            Some("dedicated") => Ok(DatabaseTier::Dedicated),
            Some(other) => {
                anyhow::bail!("unknown database tier {other:?} (expected \"colocated\" or \"dedicated\")")
            }
        }
    }

    /// True when the DB should run in its own sibling VM (P2). Convenience over
    /// [`Self::tier`]; treats an unresolved tier as not-dedicated (preflight
    /// [`Self::validate`] rejects a bad value before this is consulted).
    pub fn is_dedicated(&self) -> bool {
        matches!(self.tier(), Ok(DatabaseTier::Dedicated))
    }

    /// Validate the `[database]` section at deploy preflight: resolve the engine
    /// (reject unknown), reject an empty `schema` path, reject a malformed `size`, and
    /// resolve the tier (reject unknown). File existence (the schema/rules files actually
    /// being present) is checked where the source tree is available — the CLI and the
    /// build VM.
    pub fn validate(&self) -> Result<()> {
        self.engine()?;
        if self.schema.trim().is_empty() {
            anyhow::bail!("[database]: `schema` must not be empty (path to the RhypeDB SDL file)");
        }
        self.size_mib()
            .context("[database]: `size` is not a valid data-disk size (e.g. \"4GiB\")")?;
        self.tier()?;
        Ok(())
    }

    /// Resolve `size` to whole MiB (rounded up), or `None` when unset. The data disk
    /// is sized in MiB host-side (`DATA_DISK_MIB`), so this is the unit the host wants.
    /// Errors on a malformed value (surfaced at preflight by [`Self::validate`]).
    pub fn size_mib(&self) -> Result<Option<u64>> {
        match self.size.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(s) => parse_size_mib(s).map(Some),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    #[test]
    fn database_section_parses_resolves_and_emits_sidecar() {
        // Full section: engine omitted defaults to rhypedb; schema required; rules + size optional.
        let cfg: ProjectConfig = toml::from_str(
            "[project]\nname = \"d\"\n[database]\nschema = \"schema.rhype\"\nrules = \"rules.rhype\"\nsize = \"4GiB\"\n",
        )
        .unwrap();
        let db = cfg.database.as_ref().unwrap();
        assert_eq!(db.engine().unwrap(), DatabaseEngine::Rhypedb);
        assert_eq!(db.schema, "schema.rhype");
        assert_eq!(db.rules.as_deref(), Some("rules.rhype"));
        assert_eq!(db.size.as_deref(), Some("4GiB"));
        assert_eq!(db.size_mib().unwrap(), Some(4096));
        db.validate().unwrap();

        // Sidecar emits engine/schema/rules/size_mib and NEVER a credential.
        let sidecar = cfg.database_json().unwrap();
        assert!(sidecar.contains("rhypedb"));
        assert!(sidecar.contains("schema.rhype"));
        assert!(sidecar.contains("rules.rhype"));
        assert!(sidecar.contains("\"size_mib\": 4096"));
        assert!(!sidecar.to_lowercase().contains("token"));

        // Explicit engine = "rhypedb" is accepted.
        let cfg: ProjectConfig =
            toml::from_str("[database]\nengine = \"rhypedb\"\nschema = \"s.rhype\"\n").unwrap();
        assert_eq!(
            cfg.database.as_ref().unwrap().engine().unwrap(),
            DatabaseEngine::Rhypedb
        );

        // Unknown engine is rejected (typo must fail the deploy, not silently skip).
        let cfg: ProjectConfig =
            toml::from_str("[database]\nengine = \"rhypdb\"\nschema = \"s.rhype\"\n").unwrap();
        assert!(cfg.database.as_ref().unwrap().engine().is_err());
        assert!(cfg.database.as_ref().unwrap().validate().is_err());

        // Empty schema is rejected by validate().
        let cfg: ProjectConfig = toml::from_str("[database]\nschema = \"\"\n").unwrap();
        assert!(cfg.database.as_ref().unwrap().validate().is_err());

        // No [database] → no sidecar, no field.
        let bare: ProjectConfig = toml::from_str("[project]\nname = \"x\"\n").unwrap();
        assert!(bare.database.is_none());
        assert!(bare.database_json().is_none());
    }

    #[test]
    fn database_tier_resolves_defaults_colocated_and_fails_closed() {
        // Omitted tier → colocated (the GA default); sidecar carries it explicitly.
        let cfg: ProjectConfig =
            toml::from_str("[database]\nschema = \"s.rhype\"\n").unwrap();
        let db = cfg.database.as_ref().unwrap();
        assert_eq!(db.tier().unwrap(), DatabaseTier::Colocated);
        assert!(!db.is_dedicated());
        assert!(cfg.database_json().unwrap().contains("\"tier\": \"colocated\""));

        // Explicit dedicated opts into the sibling VM.
        let cfg: ProjectConfig =
            toml::from_str("[database]\nschema = \"s.rhype\"\ntier = \"dedicated\"\n").unwrap();
        let db = cfg.database.as_ref().unwrap();
        assert_eq!(db.tier().unwrap(), DatabaseTier::Dedicated);
        assert!(db.is_dedicated());
        db.validate().unwrap();
        assert!(cfg.database_json().unwrap().contains("\"tier\": \"dedicated\""));

        // Unknown tier is rejected at preflight (typo must fail, not silently co-locate).
        let cfg: ProjectConfig =
            toml::from_str("[database]\nschema = \"s.rhype\"\ntier = \"dedcated\"\n").unwrap();
        let db = cfg.database.as_ref().unwrap();
        assert!(db.tier().is_err());
        assert!(db.validate().is_err());
        assert!(!db.is_dedicated()); // fail-closed: a bad tier is not treated as dedicated
    }

    #[test]
    fn database_size_parses_units_rounds_and_fails_closed() {
        // Binary + decimal units, case-insensitive; rounds UP to whole MiB.
        for (s, want) in [
            ("4GiB", 4096_u64),
            ("512MiB", 512),
            ("1mib", 1),
            ("1GB", 954),        // 1e9 bytes → ceil(/MiB) = 954
            ("2G", 1908),        // bare G = decimal
            ("1048576", 1),      // bare number = bytes = exactly 1 MiB
            ("1048577", 2),      // one byte over → rounds up
            ("  8 GiB  ", 8192), // surrounding + inner whitespace tolerated
        ] {
            let db = DatabaseConfig {
                engine: None,
                schema: "s.rhype".into(),
                rules: None,
                size: Some(s.into()),
                tier: None,
            };
            assert_eq!(db.size_mib().unwrap(), Some(want), "size {s:?}");
            db.validate().unwrap();
        }

        // Unset → None (the host falls back to the platform default).
        let db = DatabaseConfig {
            engine: None,
            schema: "s.rhype".into(),
            rules: None,
            size: None,
            tier: None,
        };
        assert_eq!(db.size_mib().unwrap(), None);
        // Sidecar carries an explicit null so the host reads Option::None.
        let bare_size: ProjectConfig =
            toml::from_str("[database]\nschema = \"s.rhype\"\n").unwrap();
        assert!(
            bare_size
                .database_json()
                .unwrap()
                .contains("\"size_mib\": null")
        );

        // Malformed sizes fail closed (a typo must abort the deploy). An empty/
        // whitespace `size` is treated as unset (Ok(None)), like an omitted field.
        for bad in ["banana", "4 quux", "GiB", "-1MiB", "1 2 3"] {
            let db = DatabaseConfig {
                engine: None,
                schema: "s.rhype".into(),
                rules: None,
                size: Some(bad.into()),
                tier: None,
            };
            assert!(db.size_mib().is_err(), "size {bad:?} should be rejected");
            assert!(db.validate().is_err(), "validate should reject {bad:?}");
        }
    }
}
