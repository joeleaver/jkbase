//! The pluggable ACME DNS-01 backend seam, and its default Cloudflare implementation.

use anyhow::{Context, Result};
use async_trait::async_trait;

/// A pluggable ACME **DNS-01** backend: publish the `_acme-challenge` TXT record the CA
/// validates against, then remove it afterwards. `create_txt` returns an opaque handle
/// that the SAME provider interprets in `delete_txt` (a Cloudflare record id, an encoded
/// name+value for RFC2136, …) — so issuance is vendor-neutral above this seam.
#[async_trait]
pub trait DnsProvider: Send + Sync {
    /// Publish a TXT record at `name` (an FQDN like `_acme-challenge.example.com`) with
    /// `value`; return a handle for later deletion.
    async fn create_txt(&self, name: &str, value: &str) -> Result<String>;
    /// Remove the TXT record identified by a handle from [`create_txt`](Self::create_txt).
    async fn delete_txt(&self, handle: &str) -> Result<()>;
    /// Whether the zone itself holds an `A` or `AAAA` record of exactly `name`, not one a
    /// wildcard answers for. A backend that can't list its records says so with an error.
    async fn has_address_record(&self, name: &str) -> Result<bool> {
        anyhow::bail!("this DNS backend can't list records, so {name} can't be checked")
    }
}

/// Cloudflare DNS-01 backend (the default; reads the `CLOUDFLARE_*` config for back-compat).
pub struct CloudflareProvider {
    token: String,
    zone_id: String,
}

impl CloudflareProvider {
    pub fn new(token: impl Into<String>, zone_id: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            zone_id: zone_id.into(),
        }
    }
}

#[async_trait]
impl DnsProvider for CloudflareProvider {
    async fn create_txt(&self, name: &str, content: &str) -> Result<String> {
        let client = reqwest::Client::new();
        let resp = client
            .post(format!(
                "https://api.cloudflare.com/client/v4/zones/{}/dns_records",
                self.zone_id
            ))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({
                "type": "TXT",
                "name": name,
                "content": content,
                "ttl": 120,
            }))
            .send()
            .await
            .context("failed to create Cloudflare TXT record")?;

        let body: serde_json::Value = resp.json().await?;
        if !body["success"].as_bool().unwrap_or(false) {
            anyhow::bail!(
                "Cloudflare API error: {}",
                serde_json::to_string_pretty(&body["errors"])?
            );
        }
        body["result"]["id"]
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow::anyhow!("no record ID in Cloudflare response"))
    }

    async fn delete_txt(&self, record_id: &str) -> Result<()> {
        let client = reqwest::Client::new();
        client
            .delete(format!(
                "https://api.cloudflare.com/client/v4/zones/{}/dns_records/{}",
                self.zone_id, record_id
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .context("failed to delete Cloudflare TXT record")?;
        Ok(())
    }

    async fn has_address_record(&self, name: &str) -> Result<bool> {
        for kind in ["A", "AAAA"] {
            let resp = reqwest::Client::new()
                .get(format!(
                    "https://api.cloudflare.com/client/v4/zones/{}/dns_records",
                    self.zone_id
                ))
                .query(&[("type", kind), ("name", name)])
                .timeout(std::time::Duration::from_secs(20))
                .bearer_auth(&self.token)
                .send()
                .await
                .context("failed to list Cloudflare records")?;
            if lists_record(&resp.json().await?, kind, name)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Whether Cloudflare's answer to a record listing holds a `kind` record of exactly `name`: the
/// query's filters aren't relied on.
fn lists_record(body: &serde_json::Value, kind: &str, name: &str) -> Result<bool> {
    if !body["success"].as_bool().unwrap_or(false) {
        anyhow::bail!("Cloudflare API error: {}", body["errors"]);
    }
    let records = body["result"]
        .as_array()
        .context("no record list in Cloudflare response")?;
    Ok(records.iter().any(|r| {
        r["type"].as_str() == Some(kind)
            && r["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_exact_name_and_type_count_as_a_record() {
        let has = |body| lists_record(&body, "A", "mail.example.test");
        let rec = |t: &str, n: &str| json!({"success": true, "result": [{"type": t, "name": n}]});
        assert!(has(rec("A", "mail.example.test")).unwrap());
        assert!(!has(rec("A", "*.example.test")).unwrap());
        assert!(!has(rec("A", "x.mail.example.test")).unwrap());
        assert!(!has(rec("TXT", "mail.example.test")).unwrap());
        assert!(!has(json!({"success": true, "result": []})).unwrap());
        // No clear answer is no answer.
        assert!(has(json!({"success": false, "errors": ["x"], "result": []})).is_err());
        assert!(has(json!({"success": true})).is_err());
        assert!(has(json!("nonsense")).is_err());
    }
}
