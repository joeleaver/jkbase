//! `[volumes]`: the data disk that holds every server's volumes.

use super::database::parse_size_mib;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `[volumes]` — settings of the one data disk that all `[servers.*]` volumes share. A project
/// setting and no volume's own, for the volumes are folders on one disk, with no limit between them.
///
/// Unknown keys are refused: a mistyped `size` would leave the disk small, and an attempt to declare
/// a volume here would lose its data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumesConfig {
    /// Room for the volumes, in the format of `[database].size` (e.g. `"20GiB"`). With a co-located
    /// database that sets a size too, the disk gets both ([`crate::storage::DiskAsk`]).
    pub size: String,
}

impl VolumesConfig {
    /// Deploy preflight. `declared`: whether any server declares a volume.
    pub fn validate(&self, declared: bool) -> Result<()> {
        self.size_mib()?;
        anyhow::ensure!(
            declared,
            "[volumes]: no server declares `volumes`, so there is no disk to size \
             (for a database alone, set `size` under [database])"
        );
        Ok(())
    }

    /// `size` in whole MiB, rounded up.
    pub fn size_mib(&self) -> Result<u64> {
        parse_size_mib(&self.size).context(
            "[volumes]: `size` is not a valid data-disk size (e.g. \"20GiB\"). It counts in full \
             against the storage quota, and the disk can grow but never shrink",
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::config::ProjectConfig;

    #[test]
    fn volumes_size_parses_and_reaches_its_sidecar() {
        const SERVER: &str =
            "[servers.a]\nport = 80\nvolumes = [{ name = \"d\", mount = \"/d\" }]\n";
        let parse = |t: &str| ProjectConfig::parse(&format!("{SERVER}{t}"));
        assert!(parse("").unwrap().volumes_json().is_none());
        for (size, mib) in [("20GiB", 20480), ("20GB", 19074), ("1", 1)] {
            let cfg = parse(&format!("[volumes]\nsize = \"{size}\"\n")).unwrap();
            cfg.validate_volumes().unwrap();
            let json: serde_json::Value =
                serde_json::from_str(&cfg.volumes_json().unwrap()).unwrap();
            assert_eq!(json["size_mib"], mib, "{size}");
        }
        for size in ["", "0", "20 potatoes", "-1GiB"] {
            let cfg = parse(&format!("[volumes]\nsize = \"{size}\"\n")).unwrap();
            assert!(cfg.validate_volumes().is_err(), "{size:?}");
        }
        assert!(parse("[volumes]\nsise = \"1GiB\"\n").is_err());
        assert!(parse("[volumes]\nsize = \"1GiB\"\ndata = \"/d\"\n").is_err());
        // Nothing to size.
        let alone = ProjectConfig::parse("[volumes]\nsize = \"1GiB\"\n").unwrap();
        assert!(alone.validate_volumes().is_err());
    }
}
