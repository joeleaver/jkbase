//! Bunny (`api.bunny.net`). What it does was measured on real zones, 2026-12-28; where this code
//! relies on that rather than on its documentation, the comment says "measured".
//!
//! The key is limited to our pool's zone ids, without the right to create or delete zones. That
//! limit isn't relied on: every path here names one zone id, and the one call that can't
//! ([`Bunny::purge_file`]) takes a hostname its caller has on record.

mod client;
mod model;
mod rules;
mod settings;
#[cfg(test)]
mod tests;

use crate::purge_limit::PurgeLimits;
use crate::{
    Cap, CdnError, CdnProvider, Certificate, Month, Secret, Wanted, Zone, ZoneId, ZoneUsage,
};
use async_trait::async_trait;
use base64::Engine;
use client::{Call, Client};
use model::RawZone;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::HashMap;

pub struct Bunny {
    client: Client,
    limits: PurgeLimits,
}

impl Bunny {
    /// Touches no network: a provider that is down or a key that has run out must not keep the
    /// server from starting.
    pub fn new(key: Secret) -> Result<Self, CdnError> {
        Ok(Self {
            client: Client::new("https://api.bunny.net".into(), key, client::RETRY_AFTER)?,
            limits: PurgeLimits::default(),
        })
    }

    #[cfg(test)]
    fn at(base: String, key: &str) -> Self {
        let quick = std::time::Duration::from_millis(5);
        Self {
            client: Client::new(base, Secret::new(key), quick).unwrap(),
            limits: PurgeLimits::default(),
        }
    }

    async fn raw(&self, zone: ZoneId) -> Result<RawZone, CdnError> {
        let call = Call::new("read zone", Method::GET, format!("/pullzone/{zone}"));
        RawZone::new(zone, self.client.json(call).await?)
    }

    async fn post(
        &self,
        name: &'static str,
        zone: ZoneId,
        what: &str,
        body: Value,
    ) -> Result<(), CdnError> {
        let call = Call::new(name, Method::POST, format!("/pullzone/{zone}{what}"));
        self.client.send(call.body(body)).await
    }

    /// Make the zone's rule of `want`'s description as `want`, and the only one. Not repeated
    /// blindly while it has no id yet: that would add a second one.
    async fn put_rule(&self, raw: &RawZone, want: &Value) -> Result<(), CdnError> {
        let mut have = rules::ours(raw.rules(), want);
        if let Some((guid, rule)) = have.next() {
            if !rules::same(rule, want) {
                let mut body = want.clone();
                body["Guid"] = json!(guid);
                self.post("change rule", raw.id, "/edgerules/addOrUpdate", body)
                    .await?;
            }
            for (extra, _) in have {
                self.delete_rule(raw.id, extra).await?;
            }
            return Ok(());
        }
        let path = format!("/pullzone/{}/edgerules/addOrUpdate", raw.id);
        let call = Call::new("add rule", Method::POST, path);
        self.client.send(call.body(want.clone()).once()).await
    }

    async fn delete_rule(&self, zone: ZoneId, guid: &str) -> Result<(), CdnError> {
        let path = format!("/pullzone/{zone}/edgerules/{guid}");
        let call = Call::new("delete rule", Method::DELETE, path);
        match self.client.send(call).await {
            Err(CdnError::NotFound { .. }) => Ok(()),
            r => r,
        }
    }
}

#[async_trait]
impl CdnProvider for Bunny {
    async fn read(&self, zone: ZoneId, wanted: Option<&Wanted>) -> Result<Zone, CdnError> {
        self.raw(zone).await?.zone(wanted)
    }

    async fn configure(&self, zone: ZoneId, wanted: &Wanted) -> Result<(), CdnError> {
        let raw = self.raw(zone).await?;
        if wanted.blocked {
            self.put_rule(&raw, &rules::block(true)).await?;
        }
        if !settings::differences(raw.value(), wanted).is_empty() {
            self.post("change settings", zone, "", settings::wanted(wanted))
                .await?;
        }
        if raw.token_key() != Some(wanted.token_key.expose()) {
            let body = json!({ "SecurityKey": wanted.token_key.expose() });
            self.post("set token key", zone, "/resetSecurityKey", body)
                .await?;
        }
        for rule in rules::standing(wanted) {
            self.put_rule(&raw, &rule).await?;
        }
        // The zone is ours alone: a rule we didn't make could only send its traffic elsewhere.
        for guid in rules::foreign(raw.rules()) {
            self.delete_rule(zone, guid).await?;
        }
        if !wanted.blocked {
            self.put_rule(&raw, &rules::block(false)).await?;
        }
        Ok(())
    }

    async fn set_blocked(&self, zone: ZoneId, blocked: bool) -> Result<(), CdnError> {
        let raw = self.raw(zone).await?;
        self.put_rule(&raw, &rules::block(blocked)).await
    }

    async fn set_cap(&self, zone: ZoneId, cap: Cap) -> Result<(), CdnError> {
        let body = json!({ "MonthlyBandwidthLimit": cap.get() });
        self.post("set cap", zone, "", body).await
    }

    async fn add_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError> {
        valid_host(host)?;
        let path = format!("/pullzone/{zone}/addHostname");
        let call = Call::new("add hostname", Method::POST, path);
        self.client
            .send(call.body(json!({ "Hostname": host })))
            .await
    }

    async fn set_certificate(
        &self,
        zone: ZoneId,
        host: &str,
        cert: &Certificate,
    ) -> Result<(), CdnError> {
        valid_host(host)?;
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let body = json!({
            "Hostname": host,
            "Certificate": b64(&cert.chain_pem),
            "CertificateKey": b64(cert.key_pem.expose()),
        });
        self.post("upload certificate", zone, "/addCertificate", body)
            .await?;
        let body = json!({ "Hostname": host, "ForceSSL": true });
        self.post("force HTTPS", zone, "/setForceSSL", body).await
    }

    async fn remove_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError> {
        valid_host(host)?;
        if self.raw(zone).await?.zone(None)?.host(host).is_none() {
            return Ok(());
        }
        let path = format!("/pullzone/{zone}/removeHostname");
        let call = Call::new("remove hostname", Method::DELETE, path);
        self.client
            .send(call.body(json!({ "Hostname": host })))
            .await
    }

    async fn purge_zone(&self, zone: ZoneId) -> Result<(), CdnError> {
        self.limits.zones.take().await;
        self.post("purge zone", zone, "/purgeCache", json!({}))
            .await
    }

    async fn purge_file(&self, host: &str, path: &str) -> Result<(), CdnError> {
        valid_host(host)?;
        // `*` would purge a whole prefix; it and the rest come percent-encoded in a real path.
        let ok = |b: u8| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'*' | b'\\');
        if !path.starts_with('/') || !path.bytes().all(ok) {
            return Err(CdnError::Invalid("not a path that can be purged"));
        }
        self.limits.files.take().await;
        let call = Call::new("purge file", Method::POST, "/purge".into())
            .query("url", format!("https://{host}{path}"))
            .query("async", "false".into())
            .query("exactPath", "true".into());
        self.client.send(call).await
    }

    async fn usage(&self, zone: ZoneId, month: &Month) -> Result<ZoneUsage, CdnError> {
        // Never with `hourly`: that leaves the total at 0 (measured).
        let days = month.end_unix.saturating_sub(month.start_unix) / 86_400;
        let call = Call::new("read usage", Method::GET, "/statistics".into())
            .query("pullZone", zone.to_string())
            .query("dateFrom", format!("{}-01T00:00:00Z", month.name))
            .query("dateTo", format!("{}-{days:02}T23:59:59Z", month.name))
            .query("loadBandwidthUsed", "true".into())
            .query("loadGeographicTrafficDistribution", "true".into());
        model::usage(&self.client.json(call).await?)
    }
}

/// A plain lowercase DNS name: nothing that could be read as another host or a path.
fn valid_host(host: &str) -> Result<(), CdnError> {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    };
    if host.len() <= 253 && host.contains('.') && host.split('.').all(label) {
        Ok(())
    } else {
        Err(CdnError::Invalid("not a hostname"))
    }
}

/// Query pairs in a fixed order.
type Query = Vec<(&'static str, String)>;
/// `EdgeRules` as read.
type Rules = [Value];
type Json = HashMap<String, Value>;
