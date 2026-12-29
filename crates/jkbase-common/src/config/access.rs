//! Who may read a stored file: a project's access map (docs/static-edge-cdn-design.md Part B,
//! "Who may read a stored file").
//!
//! ```toml
//! [storage.public]
//! pw-assets = ["releases/"]
//! [storage.signed]
//! pw-assets = ["releases/beta/"]      # a deeper prefix wins
//! [storage.private]
//! pw-assets = ["releases/internal/"]  # a hole
//! ```
//!
//! **Invariant: every doubt is private.** A key no prefix matches is private, a (bucket, prefix)
//! named twice is refused rather than resolved, and [`AccessMap::narrow`] keeps a class only where
//! both maps give it. The map travels as a LIST of entries, not as nested objects: JSON readers
//! keep the last of two equal keys, which could silently drop a private hole.

use super::storage::{
    MAX_SLOW_BUCKETS, MAX_SLOW_PREFIXES, MAX_SLOW_PREFIXES_PER_BUCKET, check_bucket, check_prefix,
    refuse_slow_overlap, validate_prefix_table,
};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How strangers may read a key. The owner's own requests (SigV4, presigned) don't ask.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessClass {
    #[default]
    Private,
    Public,
    /// Only through a link jkbase signed.
    Signed,
}

impl AccessClass {
    /// The `[storage.*]` table that gives this class.
    fn table(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
            Self::Signed => "signed",
        }
    }
}

/// Which class each (bucket, key) has. Validated on construction and on every decode.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Wire", into = "Wire")]
pub struct AccessMap {
    /// Bucket → prefix → class. A prefix is `""` (the whole bucket) or ends in `/`.
    buckets: BTreeMap<String, BTreeMap<String, AccessClass>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    bucket: String,
    prefix: String,
    class: AccessClass,
}

/// The shape alone, not the config caps: a map [`AccessMap::narrow`] made may hold more prefixes
/// than one config may list.
impl TryFrom<Wire> for AccessMap {
    type Error = anyhow::Error;

    fn try_from(wire: Wire) -> Result<Self> {
        let mut map = Self::default();
        for e in wire.entries {
            check_bucket(e.class.table(), &e.bucket)?;
            check_prefix(e.class.table(), &e.bucket, &e.prefix)?;
            map.add(&e.bucket, &e.prefix, e.class)?;
        }
        Ok(map)
    }
}

impl From<AccessMap> for Wire {
    fn from(map: AccessMap) -> Self {
        let entries = map
            .entries()
            .map(|(bucket, prefix, class)| Entry {
                bucket: bucket.into(),
                prefix: prefix.into(),
                class,
            })
            .collect();
        Wire { entries }
    }
}

impl AccessMap {
    /// The map of the three `[storage.*]` tables, each bucket → prefixes.
    pub fn from_tables(
        public: &BTreeMap<String, Vec<String>>,
        signed: &BTreeMap<String, Vec<String>>,
        private: &BTreeMap<String, Vec<String>>,
    ) -> Result<Self> {
        let mut map = Self::default();
        for (class, table) in [
            (AccessClass::Public, public),
            (AccessClass::Signed, signed),
            (AccessClass::Private, private),
        ] {
            validate_prefix_table(class.table(), table, true)?;
            for (bucket, prefixes) in table {
                for p in prefixes {
                    map.add(bucket, p, class)?;
                }
            }
        }
        map.check_caps()?;
        Ok(map)
    }

    /// Decode and validate an `_access.json` sidecar. It may come from a raw artifact upload, so
    /// it is held to everything a config is.
    pub fn from_sidecar(bytes: &[u8]) -> Result<Self> {
        let map: Self = serde_json::from_slice(bytes)?;
        map.check_caps()?;
        Ok(map)
    }

    fn add(&mut self, bucket: &str, prefix: &str, class: AccessClass) -> Result<()> {
        let prefixes = self.buckets.entry(bucket.to_string()).or_default();
        if let Some(had) = prefixes.insert(prefix.to_string(), class) {
            bail!(
                "[storage.{}] {bucket}: prefix {prefix:?} is already in [storage.{}]; a prefix \
                 has one class",
                class.table(),
                had.table()
            );
        }
        Ok(())
    }

    /// The caps of `[storage.slow]`, over the three tables together.
    fn check_caps(&self) -> Result<()> {
        const TABLES: &str = "[storage.public], [storage.signed] and [storage.private] together";
        ensure!(
            self.buckets.len() <= MAX_SLOW_BUCKETS,
            "{TABLES} name {} buckets; at most {MAX_SLOW_BUCKETS}",
            self.buckets.len()
        );
        for (bucket, prefixes) in &self.buckets {
            ensure!(
                prefixes.len() <= MAX_SLOW_PREFIXES_PER_BUCKET,
                "{TABLES} list {} prefixes of {bucket}; at most {MAX_SLOW_PREFIXES_PER_BUCKET}",
                prefixes.len()
            );
        }
        let total = self.entries().count();
        ensure!(
            total <= MAX_SLOW_PREFIXES,
            "{TABLES} list {total} prefixes; at most {MAX_SLOW_PREFIXES}"
        );
        Ok(())
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str, AccessClass)> {
        self.buckets.iter().flat_map(|(b, prefixes)| {
            prefixes
                .iter()
                .map(move |(p, c)| (b.as_str(), p.as_str(), *c))
        })
    }

    /// The class of the LONGEST prefix matching `key`, the exact key the store will look up;
    /// private if none does.
    pub fn class(&self, bucket: &str, key: &str) -> AccessClass {
        let Some(prefixes) = self.buckets.get(bucket) else {
            return AccessClass::Private;
        };
        // Every prefix but `""` ends in `/`, so these are all that can match, longest first.
        key.rmatch_indices('/')
            .map(|(i, _)| &key[..=i])
            .chain([""])
            .find_map(|p| prefixes.get(p).copied())
            .unwrap_or_default()
    }

    /// True when no key can be anything but private.
    pub fn is_all_private(&self) -> bool {
        self.entries().all(|(_, _, c)| c == AccessClass::Private)
    }

    /// The map giving each key its class where `self` and `other` agree on it, else private: never
    /// wider than either. Any key's longest prefix in each map is also the longest one matching
    /// the key's longest prefix in their union, so comparing at the union's prefixes covers every
    /// key.
    pub fn narrow(&self, other: &Self) -> Self {
        let mut out = Self::default();
        // Sorted, so a prefix comes after every shorter one that contains it.
        let mut union: Vec<_> = self.entries().chain(other.entries()).collect();
        union.sort_unstable_by_key(|(b, p, _)| (*b, *p));
        union.dedup_by_key(|(b, p, _)| (*b, *p));
        for (bucket, prefix, _) in union {
            let mine = self.class(bucket, prefix);
            let class = if mine == other.class(bucket, prefix) {
                mine
            } else {
                AccessClass::Private
            };
            // Only what the shorter prefixes don't already say.
            if out.class(bucket, prefix) != class {
                out.buckets
                    .entry(bucket.to_string())
                    .or_default()
                    .insert(prefix.to_string(), class);
            }
        }
        out
    }

    /// Slow objects are never read by strangers: refuse a public or signed prefix overlapping one
    /// of `slow`, whatever private hole is cut in it (a later deploy could drop the hole).
    pub fn refuse_slow_overlap(&self, slow: &BTreeMap<String, Vec<String>>) -> Result<()> {
        for class in [AccessClass::Public, AccessClass::Signed] {
            let mut table: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (b, p, _) in self.entries().filter(|(_, _, c)| *c == class) {
                table.entry(b.into()).or_default().push(p.into());
            }
            refuse_slow_overlap(slow, &table, class.table())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::AccessClass::{Private, Public, Signed};
    use super::*;

    fn storage(toml: &str) -> crate::config::StorageConfig {
        let cfg: crate::config::ProjectConfig = toml::from_str(toml).unwrap();
        cfg.storage.unwrap()
    }

    #[test]
    fn the_longest_prefix_gives_the_class() {
        let s = storage(
            "[storage.public]\nassets = [\"\", \"rel/beta/open/\"]\nother = [\"x/\"]\n\
             [storage.signed]\nassets = [\"rel/beta/\"]\n\
             [storage.private]\nassets = [\"drafts/\", \"rel/beta/secret/\"]\n",
        );
        s.validate().unwrap();
        // What the host reads back is what the config said.
        let map = AccessMap::from_sidecar(s.access_json().unwrap().unwrap().as_bytes()).unwrap();
        for (bucket, key, class) in [
            ("assets", "a", Public),
            ("assets", "rel/a", Public),
            ("assets", "rel/beta", Public), // the prefix is rel/beta/
            ("assets", "rel/betas/a", Public),
            ("assets", "rel/beta/a", Signed),
            ("assets", "rel/beta/x/y/z", Signed),
            ("assets", "rel/beta/open/a", Public),
            ("assets", "rel/beta/secret/a", Private),
            ("assets", "drafts/a", Private),
            ("other", "x/a", Public),
            ("other", "a", Private),
            ("other", "/x/a", Private),
            ("nobody", "x/a", Private),
        ] {
            assert_eq!(map.class(bucket, key), class, "{bucket} {key}");
        }
        assert!(!map.is_all_private());
        let none = crate::config::StorageConfig::default();
        assert!(none.access_json().unwrap().is_none());
    }

    #[test]
    fn bad_tables_are_refused_naming_their_own() {
        for (toml, says) in [
            ("[storage.public]\nBAD = [\"\"]\n", "[storage.public]"),
            ("[storage.signed]\nassets = [\"a\"]\n", "[storage.signed]"),
            ("[storage.private]\nassets = []\n", "[storage.private]"),
            ("[storage.public]\nassets = [\"a/\", \"a/\"]\n", "twice"),
            ("[storage.public]\nassets = [\"\", \"\"]\n", "twice"),
            (
                "[storage.public]\nassets = [\"a/\"]\n[storage.private]\nassets = [\"a/\"]\n",
                "already in [storage.public]",
            ),
            // Slow objects are never public or signed, not even around a hole.
            (
                "[storage.slow]\nassets = [\"raw/\"]\n[storage.public]\nassets = [\"\"]\n\
                 [storage.private]\nassets = [\"raw/\"]\n",
                "overlaps slow",
            ),
            (
                "[storage.slow]\nassets = [\"raw/\"]\n[storage.signed]\nassets = [\"raw/x/\"]\n",
                "overlaps slow",
            ),
        ] {
            let s = storage(toml);
            let err = s.validate().unwrap_err().to_string();
            assert!(err.contains(says), "{toml}: {err}");
            assert!(s.access_json().is_err(), "{toml}: rendered anyway");
        }
        storage("[storage.slow]\nassets = [\"raw/\"]\n[storage.private]\nassets = [\"raw/\"]\n")
            .validate()
            .unwrap();
    }

    #[test]
    fn caps_count_the_three_tables_together() {
        let table = |tag: &str| -> BTreeMap<String, Vec<String>> {
            let prefixes = |b| (0..25).map(|i| format!("{tag}{b}-{i}/")).collect();
            (0..4)
                .map(|b| (format!("bucket-{b}"), prefixes(b)))
                .collect()
        };
        let none = BTreeMap::new();
        // 200 prefixes, then 300, each table on its own within every cap.
        AccessMap::from_tables(&table("a"), &table("b"), &none).unwrap();
        assert!(AccessMap::from_tables(&table("a"), &table("b"), &table("c")).is_err());
    }

    #[test]
    fn a_hand_made_sidecar_is_held_to_the_rules() {
        let entry =
            |p: &str, c: &str| format!(r#"{{"bucket":"assets","prefix":"{p}","class":"{c}"}}"#);
        let of = |entries: &[String]| format!(r#"{{"entries":[{}]}}"#, entries.join(","));
        AccessMap::from_sidecar(of(&[entry("a/", "public")]).as_bytes()).unwrap();
        for bad in [
            of(&[entry("a/", "private"), entry("a/", "public")]),
            of(&[entry("a", "public")]),
            of(&[entry("a/", "open")]),
            r#"{"entries":[],"entries":[]}"#.to_string(),
            r#"{"entries":[],"extra":1}"#.to_string(),
            "{}".to_string(),
        ] {
            assert!(AccessMap::from_sidecar(bad.as_bytes()).is_err(), "{bad}");
        }
        // Over the config caps: no sidecar may be, a stored map may.
        let many: Vec<_> = (0..300)
            .map(|i| entry(&format!("{i}/"), "public"))
            .collect();
        assert!(AccessMap::from_sidecar(of(&many).as_bytes()).is_err());
        serde_json::from_str::<AccessMap>(&of(&many)).unwrap();
    }

    /// Every pair of maps over four nested and sibling prefixes, against the definition.
    #[test]
    fn narrow_keeps_a_class_only_where_both_agree() {
        const PREFIXES: [&str; 4] = ["", "a/", "a/b/", "c/"];
        const KEYS: [&str; 7] = ["k", "a", "a/k", "a/b", "a/b/k", "a/bb/k", "c/k"];
        let choices = [None, Some(Private), Some(Public), Some(Signed)];
        let maps: Vec<AccessMap> = (0..256usize)
            .map(|n| {
                let mut m = AccessMap::default();
                for (i, p) in PREFIXES.iter().enumerate() {
                    if let Some(c) = choices[(n >> (2 * i)) & 3] {
                        m.add("assets", p, c).unwrap();
                    }
                }
                m
            })
            .collect();
        for a in &maps {
            for b in &maps {
                let n = a.narrow(b);
                for key in KEYS {
                    let (x, y) = (a.class("assets", key), b.class("assets", key));
                    let want = if x == y { x } else { Private };
                    assert_eq!(n.class("assets", key), want, "{key}: {a:?} with {b:?}");
                }
            }
            assert!(a.narrow(&AccessMap::default()).buckets.is_empty());
            let again = serde_json::from_slice(&serde_json::to_vec(a).unwrap()).unwrap();
            assert_eq!(*a, again);
        }
    }
}
