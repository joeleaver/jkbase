//! Listing every version (and delete marker) under a prefix: what the keeper and the outside
//! check see of the bucket. Listings carry no lock dates; those need a retention read or a
//! `HEAD` per version.

use crate::{Body, EMPTY_SHA256, Error, Req, Result, S3Client};
use reqwest::Method;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionKind {
    Object,
    DeleteMarker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionEntry {
    pub key: String,
    pub version_id: String,
    pub kind: VersionKind,
    pub is_latest: bool,
    /// 0 for delete markers.
    pub size: u64,
    pub last_modified: u64,
    /// `STANDARD` when the provider omits it; empty for delete markers.
    pub storage_class: String,
}

/// Page size asked for (S3's maximum).
const PAGE: &str = "1000";
/// A provider that never stops saying "truncated" mustn't loop us forever.
const MAX_PAGES: usize = 1_000_000;

/// Where the next page starts: `(key-marker, version-id-marker)`.
type Marker = (String, String);

/// One page. A key it doesn't name is taken as not held, so a body that isn't a whole listing
/// (empty, another document, cut off, or not saying whether more follows) is refused, never
/// read as "nothing there".
pub(crate) fn parse_page(xml: &str) -> Result<(Vec<VersionEntry>, Option<Marker>)> {
    let bad = |m: String| Error::Protocol(format!("version listing: {m}"));
    crate::xml::whole_document(xml, "ListVersionsResult").map_err(bad)?;
    let recs = crate::xml::records(xml, &["Version", "DeleteMarker"]).map_err(bad)?;
    let mut out = Vec::with_capacity(recs.len());
    for r in recs {
        let field = |k: &str| {
            r.get(k)
                .ok_or_else(|| bad(format!("{} without {k}", r.name)))
        };
        let kind = if r.name == "Version" {
            VersionKind::Object
        } else {
            VersionKind::DeleteMarker
        };
        let version_id = field("VersionId")?.to_string();
        if version_id.is_empty() || version_id == "null" {
            return Err(bad(
                "an unversioned object: the bucket must have versioning on".into(),
            ));
        }
        out.push(VersionEntry {
            key: field("Key")?.to_string(),
            version_id,
            kind,
            is_latest: r.get("IsLatest") == Some("true"),
            size: match kind {
                VersionKind::Object => {
                    field("Size")?.parse().map_err(|_| bad("bad Size".into()))?
                }
                VersionKind::DeleteMarker => 0,
            },
            last_modified: crate::time::from_iso8601(field("LastModified")?)?,
            storage_class: match kind {
                VersionKind::Object => r.get("StorageClass").unwrap_or("STANDARD").to_string(),
                VersionKind::DeleteMarker => String::new(),
            },
        });
    }
    let truncated = match crate::xml::first_text(xml, "IsTruncated").as_deref() {
        Some("true") => true,
        Some("false") => false,
        other => return Err(bad(format!("IsTruncated {other:?}"))),
    };
    let next = if truncated {
        let k = crate::xml::first_text(xml, "NextKeyMarker").unwrap_or_default();
        let v = crate::xml::first_text(xml, "NextVersionIdMarker").unwrap_or_default();
        if k.is_empty() {
            return Err(bad("truncated without a NextKeyMarker".into()));
        }
        Some((k, v))
    } else {
        None
    };
    Ok((out, next))
}

impl S3Client {
    /// Every version and delete marker whose key starts with `prefix`, all pages, refusing
    /// to collect more than `max_entries` (use [`S3Client::for_each_version_page`] to walk a
    /// bucket of any size).
    pub async fn list_versions(
        &self,
        prefix: &str,
        max_entries: usize,
    ) -> Result<Vec<VersionEntry>> {
        let mut all = Vec::new();
        self.for_each_version_page(prefix, |page| {
            if all.len() + page.len() > max_entries {
                return Err(Error::Protocol(format!(
                    "more than {max_entries} versions under {prefix:?}"
                )));
            }
            all.extend(page);
            Ok(())
        })
        .await?;
        Ok(all)
    }

    /// Walk every version and delete marker under `prefix` a page at a time, in the
    /// provider's (key) order, handing each page to `f`; an error from `f` stops the walk.
    pub async fn for_each_version_page(
        &self,
        prefix: &str,
        mut f: impl FnMut(Vec<VersionEntry>) -> Result<()>,
    ) -> Result<()> {
        let mut walk = Walk::default();
        for _ in 0..MAX_PAGES {
            let (page, next) = self.version_page(prefix, walk.marker.as_ref()).await?;
            f(page)?;
            match next {
                Some(m) => walk.advance(m)?,
                None => return Ok(()),
            }
        }
        Err(Error::Protocol("version listing never ended".into()))
    }

    /// The versions of exactly `keys` (sorted, unique, all under `prefix`), found by listing
    /// rather than a `HEAD` each: each request seeks to the next key not yet settled, so a
    /// dense set costs a page per 1000 bucket entries and a sparse one about a request per
    /// key, whichever is less. Entries for other keys are dropped as they are read.
    pub async fn versions_of(&self, prefix: &str, keys: &[String]) -> Result<Vec<VersionEntry>> {
        if keys.windows(2).any(|w| w[0] >= w[1]) || keys.iter().any(|k| !k.starts_with(prefix)) {
            return Err(Error::Config(
                "versions_of needs sorted, unique keys under the prefix".into(),
            ));
        }
        let mut found = Vec::new();
        let (mut i, mut walk) = (0, Walk::default());
        if let Some(first) = keys.first().map(|k| before(k)).filter(|b| !b.is_empty()) {
            walk.advance((first, String::new()))?;
        }
        while i < keys.len() {
            let (page, next) = self.version_page(prefix, walk.marker.as_ref()).await?;
            // Every key below the page's end has been listed in full; the end key itself may
            // have versions on the next page.
            let end = next.as_ref().map(|(k, _)| k.as_str());
            let mut entries = page.into_iter().peekable();
            while i < keys.len() && end.is_none_or(|e| keys[i].as_str() < e) {
                while entries.next_if(|v| v.key < keys[i]).is_some() {}
                while let Some(v) = entries.next_if(|v| v.key == keys[i]) {
                    found.push(v);
                }
                i += 1;
            }
            let Some((k, v)) = next else {
                return Ok(found);
            };
            if i < keys.len() && keys[i] == k {
                found.extend(entries.filter(|e| e.key == k));
            }
            // Go on within the end key while it is still wanted, else seek to the next key
            // wanted: just below it, as markers are exclusive.
            let seek = keys.get(i).map(|w| before(w)).filter(|b| *b > k);
            walk.advance(match seek {
                Some(b) => (b, String::new()),
                None => (k, v),
            })?;
        }
        Ok(found)
    }

    /// The provider's own clock (Unix seconds), from the `Date` of a one-entry listing: what a
    /// caller about to set a lock nobody can shorten checks its clock against.
    pub async fn provider_time(&self) -> Result<u64> {
        let resp = self
            .send(Req {
                method: Method::GET,
                key: None,
                query: vec![
                    ("versions".into(), String::new()),
                    ("max-keys".into(), "1".into()),
                ],
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        let date = crate::objects::header(resp.headers(), "date");
        crate::time::from_http_date(date.unwrap_or_default())
    }

    /// One page of versions under `prefix`, after `marker` (`(key, version id)`; with an
    /// empty version id, after every version of the key), and where the next one starts.
    async fn version_page(
        &self,
        prefix: &str,
        marker: Option<&Marker>,
    ) -> Result<(Vec<VersionEntry>, Option<Marker>)> {
        let mut query = vec![
            ("versions".to_string(), String::new()),
            ("prefix".into(), prefix.to_string()),
            ("max-keys".into(), PAGE.into()),
        ];
        if let Some((k, v)) = marker {
            query.push(("key-marker".into(), k.clone()));
            if !v.is_empty() {
                query.push(("version-id-marker".into(), v.clone()));
            }
        }
        let resp = self
            .send(Req {
                method: Method::GET,
                key: None,
                query,
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        let text = crate::body::capped_text(resp, crate::body::LIST_PAGE_MAX, "listing").await?;
        parse_page(&text)
    }
}

/// A marker just below `key`: its last byte one less. Listing after it starts at `key`, or
/// at a key no name of ours can be (ours are fixed-length).
fn before(key: &str) -> String {
    let mut b = key.as_bytes().to_vec();
    match b.last_mut() {
        Some(last) if *last > 0 => *last -= 1,
        _ => return String::new(),
    }
    String::from_utf8(b).unwrap_or_default()
}

/// Longest marker accepted: S3 keys are at most 1 KiB, and version ids are far shorter.
const MAX_MARKER: usize = 1024;
/// Most pages that may continue within one key: 100k pages is 100M versions of one object,
/// no real bucket, and bounds the walk's remembered markers to ~6 MiB of hashes.
const MAX_PAGES_PER_KEY: usize = 100_000;

/// Listing progress. S3 lists in key order, so the key marker may never go back, and within
/// one key no version marker may come twice: a provider that cycles its markers is caught
/// instead of looping until `MAX_PAGES`. Markers are length-capped and only their hashes are
/// kept, so what a hostile provider can make this hold is bounded.
#[derive(Default)]
struct Walk {
    marker: Option<Marker>,
    seen_for_key: std::collections::HashSet<[u8; 32]>,
}

impl Walk {
    fn advance(&mut self, next: Marker) -> Result<()> {
        use sha2::{Digest, Sha256};
        let stuck = || Error::Protocol("version listing did not advance".into());
        if next.0.len() > MAX_MARKER || next.1.len() > MAX_MARKER {
            return Err(Error::Protocol("version listing marker too long".into()));
        }
        let seen: [u8; 32] = Sha256::digest(next.1.as_bytes()).into();
        match &self.marker {
            Some((k, _)) if next.0 < *k => return Err(stuck()),
            Some((k, _)) if next.0 == *k => {
                if self.seen_for_key.len() >= MAX_PAGES_PER_KEY || !self.seen_for_key.insert(seen) {
                    return Err(stuck());
                }
            }
            _ => {
                self.seen_for_key.clear();
                self.seen_for_key.insert(seen);
            }
        }
        self.marker = Some(next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_truncated_page() {
        let x = r#"<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<IsTruncated>true</IsTruncated><NextKeyMarker>k2</NextKeyMarker><NextVersionIdMarker>v9</NextVersionIdMarker>
<Version><Key>k1</Key><VersionId>v1</VersionId><IsLatest>true</IsLatest>
<LastModified>2026-12-17T10:00:00.000Z</LastModified><ETag>"x"</ETag><Size>42</Size>
<StorageClass>STANDARD_IA</StorageClass></Version>
<DeleteMarker><Key>k2</Key><VersionId>v9</VersionId><IsLatest>false</IsLatest>
<LastModified>2026-12-17T11:00:00Z</LastModified></DeleteMarker></ListVersionsResult>"#;
        let (v, next) = parse_page(x).unwrap();
        assert_eq!(next, Some(("k2".into(), "v9".into())));
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].size, 42);
        assert_eq!(v[0].storage_class, "STANDARD_IA");
        assert!(v[0].is_latest);
        assert_eq!(v[1].kind, VersionKind::DeleteMarker);
        assert_eq!(v[1].last_modified, v[0].last_modified + 3600);
    }

    #[test]
    fn refuses_unversioned_and_malformed_pages() {
        let page = |inner: &str| {
            let end = "<IsTruncated>false</IsTruncated></ListVersionsResult>";
            parse_page(&format!("<ListVersionsResult>{inner}{end}"))
        };
        let null = "<Version><Key>k</Key><VersionId>null</VersionId><Size>1</Size>\
                    <LastModified>2026-12-17T10:00:00Z</LastModified></Version>";
        let whole = null.replace("null", "v");
        assert_eq!(page(&whole).unwrap().0.len(), 1);
        assert!(page(null).is_err());
        let nosize = "<Version><Key>k</Key><VersionId>v</VersionId>\
                      <LastModified>2026-12-17T10:00:00Z</LastModified></Version>";
        assert!(page(nosize).is_err());
        let no_marker = "<ListVersionsResult><IsTruncated>true</IsTruncated></ListVersionsResult>";
        assert!(parse_page(no_marker).is_err());
        assert_eq!(page("").unwrap(), (vec![], None));
    }

    /// A 200 whose body isn't a whole listing must not read as an empty one.
    #[test]
    fn refuses_a_body_that_is_not_a_whole_listing() {
        for body in [
            "",
            "OK",
            "<html><body>maintenance</body></html>",
            "<Error><Code>InternalError</Code></Error>",
            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
            "<ListVersionsResult/>",
            "<ListVersionsResult></ListVersionsResult>",
            "<ListVersionsResult><IsTruncated></IsTruncated></ListVersionsResult>",
            "<ListVersionsResult><IsTruncated>false</IsTruncated>",
        ] {
            assert!(parse_page(body).is_err(), "{body:?}");
        }
    }

    #[test]
    fn markers_must_move_forward() {
        let m = |k: &str, v: &str| (k.to_string(), v.to_string());
        let mut w = Walk::default();
        w.advance(m("a", "1")).unwrap();
        w.advance(m("a", "2")).unwrap();
        w.advance(m("b", "1")).unwrap();
        assert!(w.advance(m("a", "9")).is_err(), "went back a key");
        let mut w = Walk::default();
        w.advance(m("k", "x")).unwrap();
        w.advance(m("k", "y")).unwrap();
        assert!(
            w.advance(m("k", "x")).is_err(),
            "cycled versions within a key"
        );
        let mut w = Walk::default();
        w.advance(m("k", "")).unwrap();
        assert!(w.advance(m("k", "")).is_err(), "repeated itself");
        let mut w = Walk::default();
        assert!(w.advance(m(&"k".repeat(1025), "v")).is_err());
        assert!(w.advance(m("k", &"v".repeat(1025))).is_err());
        w.advance(m(&"k".repeat(1024), &"v".repeat(1024))).unwrap();
    }
}
