//! `[storage.*]` — how the project's object-store buckets are kept
//! (docs/cold-storage-tier-design.md, "Customer objects: `SegmentStore`").
//!
//! ```toml
//! # Slow files: new writes under these key prefixes go to the slow tier.
//! [storage.slow]
//! archive = [""]              # the whole bucket: "" must be written explicitly
//! pw-assets = ["raw/", "old/"]
//! ```
//!
//! `[storage]` is a table of SECTIONS, not a bucket map, so the public-files table
//! (`[storage.public]`) and the upload rules (`[[storage.upload]]`) of
//! docs/static-edge-cdn-design.md Part B sit beside `slow` with the same bucket → prefixes shape.
//!
//! The host validates the section at intake, bakes it into the deployment's `_slow.json` sidecar,
//! and copies it into the control store at the deploy's commit point ([`SlowSet`]). A raw
//! `POST /deploy` artifact can carry its own `_slow.json`, so the sidecar is re-validated there:
//! it is tenant input either way, and only ever selects the tenant's own buckets.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Most buckets `[storage.slow]` may name (the default per-project bucket cap).
pub const MAX_SLOW_BUCKETS: usize = 100;
/// Most prefixes one bucket may list.
pub const MAX_SLOW_PREFIXES_PER_BUCKET: usize = 64;
/// Most prefixes across all buckets: bounds the per-write match and the stored row.
pub const MAX_SLOW_PREFIXES: usize = 256;
/// Longest object key (and so prefix): the S3 limit, as the object store enforces it.
pub const MAX_KEY_LEN: usize = 1024;

/// `[storage]`: one optional table per concern, each keyed by bucket.
///
/// **Invariant: slow objects are never public.** Nothing under a `[storage.slow]` prefix is ever
/// served by the public files host or put behind the CDN (`[storage.public]`,
/// docs/static-edge-cdn-design.md Part B). Slow objects are read only with authentication: SigV4,
/// or a short-lived signed link. So when `[storage.public]` lands, [`Self::validate`] must refuse a
/// deploy whose public prefix overlaps a slow one in the same bucket — either a prefix of the
/// other, `""` included — through [`refuse_slow_overlap`], which is written and tested here so
/// that check is a one-line call.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// `[storage.slow]`: bucket → key prefixes whose new writes go to the slow tier.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slow: BTreeMap<String, Vec<String>>,
}

impl StorageConfig {
    /// Deploy preflight: a bad table refuses the deploy before anything changes.
    pub fn validate(&self) -> Result<()> {
        SlowSet::new(self.slow.clone())?;
        // `[storage.public]` will add here: `refuse_slow_overlap(&self.slow, &self.public, "public")?`.
        Ok(())
    }

    /// The `_slow.json` sidecar, or `None` when no prefix is slow (no sidecar = nothing slow).
    /// Re-validates rather than trusting that [`Self::validate`] ran: an invalid table is an
    /// error, never a silently dropped sidecar (which would read as "nothing is slow").
    pub fn slow_json(&self) -> Result<Option<String>> {
        if self.slow.is_empty() {
            return Ok(None);
        }
        let set = SlowSet::new(self.slow.clone())?;
        Ok(Some(serde_json::to_string_pretty(&set)?))
    }
}

/// A project's COMMITTED slow set: which (bucket, key) writes go to the slow tier. Validated on
/// construction and on every decode from a deployment sidecar ([`SlowSet::from_sidecar`]).
///
/// It decides where NEW writes land, nothing else. Taking a prefix out of the set (a later deploy
/// makes it standard again) leaves the objects already in the slow tier where they are; only
/// writes from then on are standard. Moving existing objects is an explicit copy, never a side
/// effect of a deploy — otherwise a deploy could trigger an unbounded re-copy (and read fees).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlowSet {
    /// Bucket → prefixes. A prefix is `""` (the whole bucket, then alone) or ends in `/`.
    buckets: BTreeMap<String, Vec<String>>,
}

impl SlowSet {
    /// Validate `buckets` (see the module doc and [`validate_slow_table`]).
    pub fn new(buckets: BTreeMap<String, Vec<String>>) -> Result<Self> {
        validate_slow_table(&buckets)?;
        Ok(Self { buckets })
    }

    /// Decode and validate a `_slow.json` sidecar. It may come from a raw artifact upload, so
    /// nothing about it is trusted.
    pub fn from_sidecar(bytes: &[u8]) -> Result<Self> {
        let raw: SlowSet = serde_json::from_slice(bytes)?;
        Self::new(raw.buckets)
    }

    /// True when a write of `key` into `bucket` goes to the slow tier.
    pub fn is_slow(&self, bucket: &str, key: &str) -> bool {
        self.buckets
            .get(bucket)
            .is_some_and(|prefixes| prefixes.iter().any(|p| key.starts_with(p.as_str())))
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Bucket → prefixes, sorted by bucket.
    pub fn buckets(&self) -> &BTreeMap<String, Vec<String>> {
        &self.buckets
    }
}

/// True when key prefixes `a` and `b` select a common key: one is a prefix of the other (`""`,
/// the whole bucket, overlaps everything). Prefixes end in `/`, so `raw/` and `rawx/` don't.
pub fn overlaps(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Refuse a bucket → prefixes table (`what`, e.g. `public`) any of whose prefixes overlaps a slow
/// prefix in the same bucket: slow objects are never public (see [`StorageConfig`]).
pub fn refuse_slow_overlap(
    slow: &BTreeMap<String, Vec<String>>,
    other: &BTreeMap<String, Vec<String>>,
    what: &str,
) -> Result<()> {
    for (bucket, prefixes) in other {
        let Some(slow_prefixes) = slow.get(bucket) else {
            continue;
        };
        for p in prefixes {
            if let Some(s) = slow_prefixes.iter().find(|s| overlaps(p, s)) {
                bail!(
                    "[storage.{what}] {bucket}: prefix {p:?} overlaps slow prefix {s:?}; slow \
                     objects are never {what}"
                );
            }
        }
    }
    Ok(())
}

/// Bucket names as the object store accepts them (`jkbase_objectstore::store::validate_bucket`,
/// kept in step by hand: this crate doesn't depend on the engine): 3–63 bytes of `[a-z0-9-]`,
/// not starting or ending with `-`.
pub fn is_valid_bucket_name(bucket: &str) -> bool {
    (3..=63).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !bucket.starts_with('-')
        && !bucket.ends_with('-')
}

/// The rules of a bucket → prefixes table: valid bucket names; a non-empty list per bucket; each
/// prefix `""` (alone: it already means the whole bucket) or a valid key prefix ending in `/`
/// (at most [`MAX_KEY_LEN`] bytes, no NUL); no duplicates; and the entry caps.
pub fn validate_slow_table(buckets: &BTreeMap<String, Vec<String>>) -> Result<()> {
    ensure!(
        buckets.len() <= MAX_SLOW_BUCKETS,
        "[storage.slow] names {} buckets; at most {MAX_SLOW_BUCKETS}",
        buckets.len()
    );
    let mut total = 0usize;
    for (bucket, prefixes) in buckets {
        ensure!(
            is_valid_bucket_name(bucket),
            "[storage.slow] bucket {bucket:?} is not a valid bucket name (3-63 chars of a-z, 0-9 \
             and '-', not starting or ending with '-')"
        );
        ensure!(
            !prefixes.is_empty(),
            "[storage.slow] {bucket} = []: list the slow prefixes, or [\"\"] for the whole bucket"
        );
        ensure!(
            prefixes.len() <= MAX_SLOW_PREFIXES_PER_BUCKET,
            "[storage.slow] {bucket} lists {} prefixes; at most {MAX_SLOW_PREFIXES_PER_BUCKET}",
            prefixes.len()
        );
        total += prefixes.len();
        for (i, p) in prefixes.iter().enumerate() {
            if p.is_empty() {
                ensure!(
                    prefixes.len() == 1,
                    "[storage.slow] {bucket}: \"\" already means the whole bucket; list it alone"
                );
                continue;
            }
            if !p.ends_with('/') {
                bail!(
                    "[storage.slow] {bucket}: prefix {p:?} must end in '/' (use [\"\"] for the whole bucket)"
                );
            }
            ensure!(
                p.len() <= MAX_KEY_LEN && !p.contains('\0'),
                "[storage.slow] {bucket}: prefix {p:?} is not a valid key prefix (at most \
                 {MAX_KEY_LEN} bytes, no NUL)"
            );
            ensure!(
                !prefixes[..i].contains(p),
                "[storage.slow] {bucket}: prefix {p:?} is listed twice"
            );
        }
    }
    ensure!(
        total <= MAX_SLOW_PREFIXES,
        "[storage.slow] lists {total} prefixes; at most {MAX_SLOW_PREFIXES}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(b, ps)| (b.to_string(), ps.iter().map(|p| p.to_string()).collect()))
            .collect()
    }

    #[test]
    fn parses_from_toml_beside_room_for_siblings() {
        let cfg: crate::config::ProjectConfig = toml::from_str(
            "[storage.slow]\narchive = [\"\"]\npw-assets = [\"raw/\", \"old/x/\"]\n",
        )
        .unwrap();
        let storage = cfg.storage.unwrap();
        storage.validate().unwrap();
        assert_eq!(storage.slow["archive"], vec![""]);
        // An unknown section (a typo, or a sibling this binary doesn't know) refuses the parse.
        assert!(
            toml::from_str::<crate::config::ProjectConfig>("[storage.slw]\na = [\"\"]\n").is_err()
        );
    }

    #[test]
    fn matcher_selects_prefixes_and_whole_buckets_only() {
        let set = SlowSet::new(table(&[
            ("archive", &[""]),
            ("pw-assets", &["raw/", "old/"]),
        ]))
        .unwrap();
        assert!(set.is_slow("archive", "anything/at/all"));
        assert!(set.is_slow("pw-assets", "raw/a.bin"));
        assert!(set.is_slow("pw-assets", "old/x/y"));
        assert!(
            !set.is_slow("pw-assets", "raw"),
            "the prefix is raw/, not raw"
        );
        assert!(!set.is_slow("pw-assets", "rawx/a"));
        assert!(!set.is_slow("pw-assets", "public/raw/a"));
        assert!(!set.is_slow("other", "raw/a"));
        assert!(!SlowSet::default().is_slow("archive", "a"));
    }

    #[test]
    fn rejects_bad_tables() {
        let bad: &[&[(&str, &[&str])]] = &[
            &[("Archive", &[""])],             // upper case
            &[("ab", &[""])],                  // too short
            &[("-ab", &[""])],                 // leading '-'
            &[("a_b", &[""])],                 // '_'
            &[("archive", &[])],               // nothing listed
            &[("archive", &["raw"])],          // no trailing '/'
            &[("archive", &["", "raw/"])],     // "" not alone
            &[("archive", &["raw/", "raw/"])], // duplicate
            &[("archive", &["a\0/"])],         // NUL
        ];
        for t in bad {
            assert!(SlowSet::new(table(t)).is_err(), "{t:?} should be refused");
        }
        let long = format!("{}/", "a".repeat(MAX_KEY_LEN));
        assert!(SlowSet::new(table(&[("archive", &[long.as_str()])])).is_err());
    }

    #[test]
    fn entry_caps_hold() {
        let many: Vec<String> = (0..=MAX_SLOW_PREFIXES_PER_BUCKET)
            .map(|i| format!("p{i}/"))
            .collect();
        let mut t = BTreeMap::new();
        t.insert("archive".to_string(), many);
        assert!(SlowSet::new(t).is_err());

        let buckets: BTreeMap<String, Vec<String>> = (0..=MAX_SLOW_BUCKETS)
            .map(|i| (format!("bucket-{i}"), vec![String::new()]))
            .collect();
        assert!(SlowSet::new(buckets).is_err());

        // Under each per-bucket cap, over the total.
        let buckets: BTreeMap<String, Vec<String>> = (0..5)
            .map(|b| {
                let ps = (0..MAX_SLOW_PREFIXES_PER_BUCKET)
                    .map(|i| format!("p{i}/"))
                    .collect();
                (format!("bucket-{b}"), ps)
            })
            .collect();
        assert!(SlowSet::new(buckets).is_err());
    }

    #[test]
    fn overlap_is_either_direction_and_whole_bucket() {
        assert!(overlaps("raw/", "raw/"));
        assert!(overlaps("raw/", "raw/x/"));
        assert!(overlaps("raw/x/", "raw/"));
        assert!(overlaps("", "raw/"));
        assert!(overlaps("raw/", ""));
        assert!(!overlaps("raw/", "rawx/"));
        assert!(!overlaps("raw/", "old/"));
    }

    #[test]
    fn a_public_prefix_overlapping_a_slow_one_is_refused() {
        let slow = table(&[("pw-assets", &["raw/"]), ("archive", &[""])]);
        // Disjoint prefixes, or a bucket with nothing slow: fine.
        refuse_slow_overlap(&slow, &table(&[("pw-assets", &["releases/"])]), "public").unwrap();
        refuse_slow_overlap(&slow, &table(&[("other", &[""])]), "public").unwrap();
        for bad in [
            table(&[("pw-assets", &["raw/"])]),
            table(&[("pw-assets", &["raw/sub/"])]),
            table(&[("pw-assets", &[""])]),
            table(&[("archive", &["anything/"])]),
        ] {
            assert!(
                refuse_slow_overlap(&slow, &bad, "public").is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn sidecar_round_trips_and_is_revalidated() {
        let cfg = StorageConfig {
            slow: table(&[("pw-assets", &["raw/"])]),
        };
        let json = cfg.slow_json().unwrap().unwrap();
        let set = SlowSet::from_sidecar(json.as_bytes()).unwrap();
        assert!(set.is_slow("pw-assets", "raw/a"));
        assert!(StorageConfig::default().slow_json().unwrap().is_none());
        // An invalid table is an error, not a dropped sidecar.
        let bad = StorageConfig {
            slow: table(&[("BAD", &["raw/"])]),
        };
        assert!(bad.slow_json().is_err());
        // A hand-made sidecar is held to the same rules, and to the same shape.
        assert!(SlowSet::from_sidecar(br#"{"buckets":{"BAD":[""]}}"#).is_err());
        assert!(SlowSet::from_sidecar(br#"{"buckets":{},"extra":1}"#).is_err());
    }
}
