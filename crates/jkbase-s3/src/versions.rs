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

pub(crate) fn parse_page(xml: &str) -> Result<(Vec<VersionEntry>, Option<Marker>)> {
    let bad = |m: String| Error::Protocol(format!("version listing: {m}"));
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
    let truncated = crate::xml::first_text(xml, "IsTruncated").as_deref() == Some("true");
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
    /// Every version and delete marker whose key starts with `prefix`, all pages.
    pub async fn list_versions(&self, prefix: &str) -> Result<Vec<VersionEntry>> {
        let mut all = Vec::new();
        let mut marker: Option<Marker> = None;
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("versions".to_string(), String::new()),
                ("prefix".into(), prefix.to_string()),
                ("max-keys".into(), PAGE.into()),
            ];
            if let Some((k, v)) = &marker {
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
            let text = resp.text().await.map_err(Error::Http)?;
            let (page, next) = parse_page(&text)?;
            all.extend(page);
            match next {
                Some(m) if Some(&m) == marker.as_ref() => {
                    return Err(Error::Protocol("version listing did not advance".into()));
                }
                Some(m) => marker = Some(m),
                None => return Ok(all),
            }
        }
        Err(Error::Protocol("version listing never ended".into()))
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
        let null = "<R><Version><Key>k</Key><VersionId>null</VersionId><Size>1</Size>\
                    <LastModified>2026-12-17T10:00:00Z</LastModified></Version></R>";
        assert!(parse_page(null).is_err());
        let nosize = "<R><Version><Key>k</Key><VersionId>v</VersionId>\
                      <LastModified>2026-12-17T10:00:00Z</LastModified></Version></R>";
        assert!(parse_page(nosize).is_err());
        assert!(parse_page("<R><IsTruncated>true</IsTruncated></R>").is_err());
        assert_eq!(
            parse_page("<R><IsTruncated>false</IsTruncated></R>")
                .unwrap()
                .0,
            vec![]
        );
    }
}
