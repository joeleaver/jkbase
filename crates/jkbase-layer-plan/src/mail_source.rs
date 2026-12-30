//! Where the users of a mail VM get the source of the very version it runs (AGPL section 13;
//! docs/mail-layer.md, "Publish the source").
//!
//! **The address comes from the layer the VM has**, not from what is newest: during an upgrade VMs of
//! two layers run side by side. `tools/ship-stalwart-layer.sh` leaves a record beside each layer's blob
//! of the source it was built from, and whether anyone can download that. While they can't, the
//! layer starts only on an offer: a page that says how its users get the source from the operator. The
//! operator makes it to its own project alone, or to every project. **This is no gate for who gets
//! mailboxes:** that is the project's mail approval, which the store asks at each start.

use crate::{LayerPlan, mail_facts_of, mail_plan, mail_plan_of};
use anyhow::{Context, Result, anyhow, ensure};
use jkbase_common::mailbox::{MailboxFacts, is_source_url};
use serde::Deserialize;
use std::path::Path;
use tracing::{error, info, warn};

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

/// The page that says how a user gets the source, for the mailbox setup page, which is the same for
/// all: the offer to every project, or else the address that is about all versions
/// (`--mail-source-url`). One that no mail VM would take is left out; the log has it
/// ([`SourceOffer::new`]).
pub fn source_page(on_request: Option<&str>, all_versions: Option<&str>) -> Option<String> {
    let mut given = [on_request, all_versions].into_iter().flatten();
    given.find(|url| is_source_url(url)).map(Into::into)
}

/// The operator's settings about it.
#[derive(Clone, Default)]
pub struct SourceOffer {
    /// `--mail-source-template`: an address with [`TAG`] in it.
    pub published: Option<String>,
    /// `--mail-unpublished-source`: `<project>=<address>`.
    pub unpublished: Option<String>,
    /// `--mail-source-on-request`: an address, for every project without one of its own.
    pub on_request: Option<String>,
}

impl SourceOffer {
    /// `older`: `--mail-source-url`, which servers from before the template give to every mail VM, and
    /// this one to none.
    pub fn new(
        older: Option<&str>,
        published: Option<String>,
        unpublished: Option<String>,
        on_request: Option<String>,
    ) -> Self {
        let offer = Self {
            published,
            unpublished,
            on_request,
        };
        for wrong in offer.wrong(older) {
            error!("{wrong} (docs/mail-vm.md, \"The address of the source\")");
        }
        offer
    }

    /// What is wrong with the settings, for the log.
    fn wrong(&self, older: Option<&str>) -> Vec<String> {
        const KEPT: &str = "Mail VMs keep the address they have, and no new one starts on";
        let mut wrong = Vec::new();
        // With an offer alone nothing is published yet, and nothing is wrong.
        let offers = self.unpublished.is_some() || self.on_request.is_some();
        if (self.published.is_some() || (older.is_some() && !offers))
            && let Err(e) = self.published_at("v0")
        {
            wrong.push(format!(
                "JKBASE_MAIL_SOURCE_TEMPLATE: {e:#}. {KEPT} a published layer"
            ));
        }
        if self.unpublished.is_some()
            && let Err(e) = self.own()
        {
            wrong.push(format!(
                "JKBASE_MAIL_UNPUBLISHED_SOURCE: {e:#}. {KEPT} an unpublished layer"
            ));
        }
        if let Some(Err(e)) = self.on_request() {
            wrong.push(format!(
                "JKBASE_MAIL_SOURCE_ON_REQUEST: {e:#}. {KEPT} an unpublished layer by it"
            ));
        }
        if (self.published.is_some() || offers) && !older.is_some_and(is_source_url) {
            wrong.push(
                "JKBASE_MAIL_SOURCE_URL isn't a plain https URL: after going back to an older server no \
                 mail VM would start"
                    .into(),
            );
        }
        wrong
    }

    /// The layers a VM of `project` with `image` is to boot, and what the image says if it has those.
    ///
    /// A `restored` disk gets the newest ([`mail_plan`]). If this project may not run that, it stays with
    /// the image's own: a mailbox isn't down until a source is published.
    pub fn layers(
        &self,
        store_dir: &Path,
        image: &Path,
        project: &str,
        restored: bool,
    ) -> Result<(LayerPlan, Option<MailboxFacts>)> {
        let plan = mail_plan(store_dir, image, restored)?;
        let Some(own) = mail_plan_of(image).ok().flatten() else {
            return Ok((plan, None));
        };
        let facts = || mail_facts_of(image).ok().flatten();
        if own.layer_paths == plan.layer_paths {
            return Ok((plan, facts()));
        }
        if let Err(e) = self.address(&plan, project) {
            warn!(%project, "a restored mail disk stays with the layers its VM had, not the newest: {e:#}");
            return Ok((own, facts()));
        }
        Ok((plan, None))
    }

    /// Whether a restored disk of `project` could boot, whose VM has `image`. Asked before a disk that
    /// is there gives way to it.
    pub fn may_restore(&self, store_dir: &Path, image: &Path, project: &str) -> Result<()> {
        let (plan, kept) = self.layers(store_dir, image, project, true)?;
        self.address_or(&plan, project, kept.as_ref().map(|f| f.source_url.as_str()))?;
        Ok(())
    }

    /// Where the version `tag` is published. What a mail VM would refuse is an error here, before a
    /// mailbox that runs is restarted for it.
    fn published_at(&self, tag: &str) -> Result<String> {
        let address = self
            .published
            .as_ref()
            .context("the server has no --mail-source-template")?;
        ensure!(
            address.contains(TAG),
            "--mail-source-template has no {TAG} in it, so it names no version"
        );
        let address = address.replace(TAG, tag);
        ensure!(
            is_source_url(&address),
            "--mail-source-template is not a plain https URL"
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

    /// The address for every project. `None`: no such offer is made.
    fn on_request(&self) -> Option<Result<&str>> {
        let address = self.on_request.as_deref()?;
        Some(match is_source_url(address) {
            true => Ok(address),
            false => Err(anyhow!("--mail-source-on-request is not a plain https URL")),
        })
    }

    /// As [`Self::address`]; if the settings give none, `kept`, what this VM was given with these very
    /// layers. A setting that is wrong now stops no mailbox that had begun, also when its VM has to
    /// boot again.
    pub fn address_or(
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
    pub fn address(&self, plan: &LayerPlan, project: &str) -> Result<String> {
        let blob = plan.layer_paths.last().context("no mail layer")?;
        let record = Record::of(blob)?;
        if let Some(record) = record.as_ref().filter(|r| r.published) {
            return self.published_at(&record.tag()?);
        }
        if let Ok((own, address)) = self.own()
            && own == project
        {
            warn!(%project, layer = %blob.display(), "the source of this mail layer isn't published: it runs on the offer to the operator's own project");
            return Ok(address.into());
        }
        let address = self
            .on_request()
            .context("the source of this mail layer isn't published yet")??;
        info!(%project, layer = %blob.display(), "the source of this mail layer isn't published: it runs on the offer to give it on request");
        Ok(address.into())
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
            on_request: None,
        };
        // An older server gives its one setting to the VMs as it is.
        assert!(offer.wrong(Some("https://example.com/all")).is_empty());
        for older in [None, Some("https://example.com/tag/{tag}")] {
            let wrong = offer.wrong(older);
            assert_eq!(wrong.len(), 1, "{wrong:?}");
            assert!(wrong[0].contains("JKBASE_MAIL_SOURCE_URL"), "{wrong:?}");
        }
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
        // To every project, beside the older setting or alone; a published layer names its own.
        let all = SourceOffer {
            on_request: Some("https://example.com/all".into()),
            ..offer.clone()
        };
        assert!(all.wrong(Some("https://example.com/all")).is_empty());
        assert_eq!(
            all.address(&held, "own").unwrap(),
            "https://example.com/ask"
        );
        assert_eq!(
            all.address(&held, "shop").unwrap(),
            "https://example.com/all"
        );
        assert!(
            all.address(&old, "shop")
                .unwrap()
                .ends_with("-aaaaaaaaaaaa")
        );
        let alone = |address: &str| SourceOffer {
            on_request: Some(address.into()),
            ..SourceOffer::default()
        };
        let right = alone("https://example.com/all");
        assert_eq!(
            right.address(&unknown, "own").unwrap(),
            "https://example.com/all"
        );
        assert!(right.wrong(Some("https://example.com/all")).is_empty());
        for bad in ["", "http://example.com/all", "https://example.com/?a=\"b"] {
            assert!(alone(bad).address(&held, "shop").is_err(), "{bad}");
            assert_eq!(alone(bad).wrong(Some("https://example.com/all")).len(), 1);
            assert_eq!(source_page(Some(bad), None), None);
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
            on_request: None,
        };
        assert!(not_https.address(&old, "own").is_err());
        assert!(not_https.address(&held, "own").is_err());
        // Which stops none that had begun, and doesn't outlive a setting that is right.
        let had = "https://example.com/source";
        assert_eq!(fixed.address_or(&old, "shop", Some(had)).unwrap(), had);
        assert!(fixed.address_or(&old, "shop", None).is_err());
        let right = SourceOffer {
            published: Some("https://example.com/tag/{tag}".into()),
            ..SourceOffer::default()
        };
        assert!(
            right
                .address_or(&old, "shop", Some(had))
                .unwrap()
                .ends_with("-aaaaaaaaaaaa")
        );
    }
}
