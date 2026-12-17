//! Object Lock retention of one version: read it (keeper, outside check) and extend it
//! (keeper only). Only Compliance mode is ever written: it can't be shortened or removed by
//! anyone, including the account owner. Governance mode (bypassable) is never used, and the
//! bypass header is never sent.

use crate::objects::digest_bytes;
use crate::{Body, EMPTY_SHA256, Error, Req, Result, S3Client};
use bytes::Bytes;
use reqwest::Method;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retention {
    /// `COMPLIANCE` or `GOVERNANCE`, as the provider reports it.
    pub mode: String,
    pub retain_until: u64,
}

pub(crate) fn parse(xml: &str) -> Result<Retention> {
    let mode = crate::xml::first_text(xml, "Mode")
        .ok_or_else(|| Error::Protocol("retention without a Mode".into()))?;
    let until = crate::xml::first_text(xml, "RetainUntilDate")
        .ok_or_else(|| Error::Protocol("retention without a RetainUntilDate".into()))?;
    Ok(Retention {
        mode,
        retain_until: crate::time::from_iso8601(&until)?,
    })
}

impl S3Client {
    /// The version's retention, or `None` if it has none.
    pub async fn get_retention(&self, key: &str, version_id: &str) -> Result<Option<Retention>> {
        let resp = self
            .send(Req {
                method: Method::GET,
                key: Some(key),
                query: vec![
                    ("retention".into(), String::new()),
                    ("versionId".into(), version_id.to_string()),
                ],
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) if e.code() == Some("NoSuchObjectLockConfiguration") => return Ok(None),
            Err(e) => return Err(e),
        };
        parse(&crate::body::capped_text(resp, crate::body::XML_MAX, "retention").await?).map(Some)
    }

    /// Set the version's Compliance retention to `until` (Unix seconds). The provider refuses
    /// a date earlier than the current one; this is only ever an extension.
    pub async fn extend_retention(&self, key: &str, version_id: &str, until: u64) -> Result<()> {
        let body = format!(
            "<Retention xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Mode>COMPLIANCE</Mode><RetainUntilDate>{}</RetainUntilDate></Retention>",
            crate::xml::escape(&crate::time::to_iso8601(until)?)
        );
        let d = digest_bytes(body.as_bytes());
        self.send(Req {
            method: Method::PUT,
            key: Some(key),
            query: vec![
                ("retention".into(), String::new()),
                ("versionId".into(), version_id.to_string()),
            ],
            headers: vec![("content-md5", d.md5_b64)],
            payload_sha256: d.sha256_hex,
            body: Body::Bytes(Bytes::from(body)),
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retention() {
        let x = r#"<?xml version="1.0"?><Retention xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Mode>COMPLIANCE</Mode><RetainUntilDate>2026-12-18T00:00:00.000Z</RetainUntilDate></Retention>"#;
        let r = parse(x).unwrap();
        assert_eq!(r.mode, "COMPLIANCE");
        assert_eq!(
            r.retain_until,
            crate::time::from_iso8601("2026-12-18T00:00:00Z").unwrap()
        );
        assert!(parse("<Retention><Mode>COMPLIANCE</Mode></Retention>").is_err());
    }
}
