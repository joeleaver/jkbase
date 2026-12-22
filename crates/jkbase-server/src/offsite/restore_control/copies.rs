//! Which control-store copies the provider holds. The catalogue went with the server, so the
//! bucket's own listing is all there is: anyone who could write to the bucket could add to it, and
//! its dates are upload dates.

use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::names::CONTROL_STORE;
use jkbase_control::store::CopySchedule;
use jkbase_s3::{S3Client, VersionKind};

/// One version of the control store's object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ControlCopy {
    pub(crate) version_id: String,
    /// Sealed.
    pub(crate) size: u64,
    /// By the provider's clock.
    pub(crate) uploaded_unix: u64,
    pub(crate) schedule: CopySchedule,
}

/// Every copy in the buckets given, newest upload first.
pub(super) async fn list(
    nightly: &S3Client,
    hourly: Option<&S3Client>,
) -> Result<Vec<ControlCopy>> {
    let mut out = Vec::new();
    let buckets = [
        (Some(nightly), CopySchedule::Nightly),
        (hourly, CopySchedule::Hourly),
    ];
    for (s3, schedule) in buckets {
        let Some(s3) = s3 else { continue };
        // A page at a time: whatever else a stranger filed under this prefix isn't held.
        s3.for_each_version_page(CONTROL_STORE, |page| {
            let ours = page
                .into_iter()
                .filter(|v| v.key == CONTROL_STORE && v.kind == VersionKind::Object);
            out.extend(ours.map(|v| ControlCopy {
                version_id: v.version_id,
                size: v.size,
                uploaded_unix: v.last_modified,
                schedule,
            }));
            Ok(())
        })
        .await
        .with_context(|| match schedule {
            CopySchedule::Nightly => "listing the nightly bucket's control-store copies",
            CopySchedule::Hourly => {
                "listing the hourly bucket's control-store copies (--nightly-only leaves it out)"
            }
        })?;
    }
    // Stable: a bucket lists the newer of two in one second first.
    out.sort_by_key(|c| std::cmp::Reverse(c.uploaded_unix));
    Ok(out)
}

/// The copy asked for: version `version`, or the newest.
pub(super) fn pick(copies: Vec<ControlCopy>, version: Option<&str>) -> Result<ControlCopy> {
    let Some(id) = version else {
        return copies
            .into_iter()
            .next()
            .context("there are no copies of the control store");
    };
    let mut named = copies.into_iter().filter(|c| c.version_id == id);
    let Some(copy) = named.next() else {
        bail!("there is no control-store copy {id:?}; run without --version to list them");
    };
    ensure!(
        named.next().is_none(),
        "both buckets have a control-store copy {id:?}; add --nightly-only for the nightly one"
    );
    Ok(copy)
}
