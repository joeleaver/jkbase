//! Where the users of a mail VM get the source of the very version it runs (AGPL section 13;
//! docs/mail-layer.md, "Publish the source").
//!
//! **The address comes from the layer the VM has**, not from what is newest: during an upgrade VMs of
//! two layers run side by side. `tools/ship-stalwart-layer.sh` leaves a record beside each layer's blob
//! of the source it was built from, and whether anyone can download that. While they can't, the
//! layer starts for one project alone, the operator's own.

use crate::layer_plan::LayerPlan;
use anyhow::{Context, Result, bail, ensure};
use jkbase_common::mailbox::is_source_url;
use serde::Deserialize;
use std::path::Path;
use tracing::{error, warn};

/// In the address, the name of a published version.
const TAG: &str = "{tag}";

/// `<blob>.source.json`, by content address like the blob, so it can't be about another layer.
#[derive(Deserialize)]
struct Record {
    version: String,
    commit: String,
    published: bool,
}

impl Record {
    /// `None`: none was left, by a ship script from before them. That says nothing is published.
    fn of(blob: &Path) -> Result<Option<Self>> {
        let path = blob.with_extension("source.json");
        let bytes = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            read => read.with_context(|| format!("read {}", path.display()))?,
        };
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
    }

    /// As `source_names` in tools/stalwart/source-names.sh.
    fn tag(&self) -> Result<String> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        ensure!(
            self.commit.len() == 40 && self.commit.bytes().all(hex),
            "the mail layer's source record has no full commit"
        );
        Ok(format!("v{}-{}", self.version, &self.commit[..12]))
    }
}

/// The operator's two settings about it.
#[derive(Clone, Default)]
pub(crate) struct SourceOffer {
    /// `--mail-source-url`: an address with [`TAG`] in it.
    pub(crate) published: Option<String>,
    /// `--mail-unpublished-source`: `<project>=<address>`.
    pub(crate) unpublished: Option<String>,
}

impl SourceOffer {
    pub(super) fn new(published: Option<String>, unpublished: Option<String>) -> Self {
        let offer = Self {
            published,
            unpublished,
        };
        if let Some(Err(e)) = offer.published.as_ref().map(|_| offer.published_at("v0")) {
            error!(
                "JKBASE_MAIL_SOURCE_URL: {e:#}. Mail VMs keep the address they have, and no new one \
                 starts on a published layer (docs/mail-vm.md, \"The address of the source\")"
            );
        }
        if let Some(Err(e)) = offer.unpublished.as_ref().map(|_| offer.own()) {
            error!(
                "JKBASE_MAIL_UNPUBLISHED_SOURCE: {e:#}. Mail VMs keep the address they have, and no new \
                 one starts on an unpublished layer (docs/mail-vm.md, \"The address of the source\")"
            );
        }
        offer
    }

    /// Where the version `tag` is published. What a mail VM would refuse is an error here, before a
    /// mailbox that runs is restarted for it.
    fn published_at(&self, tag: &str) -> Result<String> {
        let address = self
            .published
            .as_ref()
            .context("the server has no --mail-source-url")?;
        ensure!(
            address.contains(TAG),
            "--mail-source-url has no {TAG} in it, so it names no version"
        );
        let address = address.replace(TAG, tag);
        ensure!(
            is_source_url(&address),
            "--mail-source-url is not a plain https URL"
        );
        Ok(address)
    }

    /// The operator's own project, and the address for it.
    fn own(&self) -> Result<(&str, &str)> {
        self.unpublished
            .as_deref()
            .and_then(|s| s.split_once('='))
            .filter(|(project, address)| !project.is_empty() && is_source_url(address))
            .context("--mail-unpublished-source is not <project>=<plain https URL>")
    }

    /// As [`Self::address`]; if the settings give none, `kept`, what this VM was given with these very
    /// layers. A setting that is wrong now stops no mailbox that had begun, also when its VM has to
    /// boot again.
    pub(super) fn address_or(
        &self,
        plan: &LayerPlan,
        project: &str,
        kept: Option<&str>,
    ) -> Result<String> {
        match (self.address(plan, project), kept) {
            (Err(e), Some(kept)) => {
                error!(%project, "mail VM keeps the source address it has, {kept}: {e:#}");
                Ok(kept.into())
            }
            (address, _) => address,
        }
    }

    /// For the VM of `project` with these layers. An error starts none.
    pub(super) fn address(&self, plan: &LayerPlan, project: &str) -> Result<String> {
        let blob = plan.layer_paths.last().context("no mail layer")?;
        let record = Record::of(blob)?;
        if let Some(record) = record.as_ref().filter(|r| r.published) {
            return self.published_at(&record.tag()?);
        }
        match self.own() {
            Ok((own, address)) if own == project => {
                warn!(%project, layer = %blob.display(), "the source of this mail layer isn't published: only the operator's own mailboxes may run on it");
                Ok(address.into())
            }
            _ => bail!("the source of this mail layer isn't published yet"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::layers::RuntimeLayers;

    fn plan(blob: &Path) -> LayerPlan {
        LayerPlan {
            layer_paths: vec!["/base.erofs".into(), blob.into()],
            runtime_layers: RuntimeLayers::new(),
        }
    }

    #[test]
    fn each_layer_names_its_own_source_and_an_unpublished_one_is_the_operators_alone() {
        let dir = tempfile::tempdir().unwrap();
        let layer = |name: &str, record: Option<(&str, bool)>| {
            let blob = dir.path().join(format!("sha256-{name}.erofs"));
            if let Some((commit, published)) = record {
                let json = serde_json::json!({"version": "1.3.1", "commit": commit,
                    "sha256": "0", "published": published});
                let path = dir.path().join(format!("sha256-{name}.source.json"));
                std::fs::write(path, json.to_string()).unwrap();
            }
            plan(&blob)
        };
        let old = layer("a", Some((&"a".repeat(40), true)));
        let new = layer("b", Some((&"b".repeat(40), true)));
        let held = layer("c", Some((&"c".repeat(40), false)));
        let unknown = layer("d", None);
        let odd = layer("e", Some(("../../x", true)));
        let offer = SourceOffer {
            published: Some("https://example.com/tag/{tag}".into()),
            unpublished: Some("own=https://example.com/ask".into()),
        };
        for project in ["own", "shop"] {
            let of = |plan| offer.address(plan, project).unwrap();
            assert_eq!(of(&old), "https://example.com/tag/v1.3.1-aaaaaaaaaaaa");
            assert_eq!(of(&new), "https://example.com/tag/v1.3.1-bbbbbbbbbbbb");
            assert!(offer.address(&odd, project).is_err());
        }
        for plan in [&held, &unknown] {
            let own = offer.address(plan, "own").unwrap();
            assert_eq!(own, "https://example.com/ask");
            assert!(offer.address(plan, "shop").is_err());
            assert!(SourceOffer::default().address(plan, "own").is_err());
        }
        // One address for all versions would soon be wrong for some.
        let fixed = SourceOffer {
            published: Some("https://example.com/source".into()),
            ..offer
        };
        assert!(fixed.address(&old, "own").is_err());
        let not_https = SourceOffer {
            published: Some("http://example.com/tag/{tag}".into()),
            unpublished: Some("own=http://example.com/ask".into()),
        };
        assert!(not_https.address(&old, "own").is_err());
        assert!(not_https.address(&held, "own").is_err());
        // Which stops none that had begun, and doesn't outlive a setting that is right.
        let had = "https://example.com/source";
        assert_eq!(fixed.address_or(&old, "shop", Some(had)).unwrap(), had);
        assert!(fixed.address_or(&old, "shop", None).is_err());
        let right = SourceOffer {
            published: Some("https://example.com/tag/{tag}".into()),
            unpublished: None,
        };
        assert!(
            right
                .address_or(&old, "shop", Some(had))
                .unwrap()
                .ends_with("-aaaaaaaaaaaa")
        );
    }
}
