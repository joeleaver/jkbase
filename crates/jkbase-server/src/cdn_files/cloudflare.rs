//! [`Records`] at Cloudflare. The token opens the whole zone, so every write is fenced here once
//! more: its name must be a files address, and a record to be changed or removed is first read by
//! its id, and must be one made here, at that name, as it is now.

use super::{Names, Record, Records, TTL, plain};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::OnceCell;

const API: &str = "https://api.cloudflare.com/client/v4";
/// Tells a record made here from any other, also for whoever looks at the zone by hand.
const COMMENT: &str = "jkbase cdn: kept by the server, don't edit";
const TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct Cloudflare {
    client: reqwest::Client,
    /// The zone's address in the API.
    zone: String,
    /// Never in a log, an address or an error.
    token: String,
    names: Names,
    /// The zone was found to be the one the files addresses are in.
    checked: OnceCell<()>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<Value>,
    result: Option<T>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    name: String,
    #[serde(rename = "type")]
    rtype: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    comment: Option<String>,
}

#[derive(Deserialize)]
struct Zone {
    name: String,
}

impl Row {
    fn ours(&self) -> bool {
        self.rtype == "CNAME" && self.comment.as_deref() == Some(COMMENT)
    }
}

impl Cloudflare {
    pub(crate) fn new(token: &str, zone_id: &str, names: Names) -> Result<Self> {
        Self::with_api(API, token, zone_id, names)
    }

    pub(super) fn with_api(api: &str, token: &str, zone_id: &str, names: Names) -> Result<Self> {
        ensure!(is_id(zone_id), "invalid Cloudflare zone id");
        Ok(Self {
            client: reqwest::Client::builder().timeout(TIMEOUT).build()?,
            zone: format!("{api}/zones/{zone_id}"),
            token: token.into(),
            names,
            checked: OnceCell::new(),
        })
    }

    async fn call<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let resp = req.bearer_auth(&self.token).send().await;
        let resp = resp.context("Cloudflare can't be reached")?;
        let status = resp.status();
        let read: reqwest::Result<Envelope<T>> = resp.json().await;
        let env = read.with_context(|| format!("Cloudflare's answer can't be read ({status})"))?;
        ensure!(
            env.success,
            "Cloudflare refused ({status}): {:?}",
            env.errors
        );
        env.result
            .with_context(|| format!("Cloudflare's answer is empty ({status})"))
    }

    fn records(&self) -> String {
        format!("{}/dns_records", self.zone)
    }

    /// `host` may be written to in this zone.
    async fn check(&self, host: &str) -> Result<()> {
        self.names.check(host)?;
        let look = || async {
            let zone: Zone = self.call(self.client.get(&self.zone)).await?;
            let name = plain(&zone.name);
            ensure!(
                self.names.zone.ends_with(&format!(".{name}")),
                "the Cloudflare zone is {name}, which {} isn't in",
                self.names.zone
            );
            Ok(())
        };
        self.checked.get_or_try_init(look).await.map(|_| ())
    }

    /// The address of record `id`, which is one made here, at `host`.
    async fn own(&self, id: &str, host: &str) -> Result<String> {
        self.check(host).await?;
        ensure!(is_id(id), "invalid DNS record id");
        let url = format!("{}/{id}", self.records());
        let row: Row = self.call(self.client.get(&url)).await?;
        ensure!(
            row.ours() && plain(&row.name) == host,
            "the DNS record isn't one this server made for {host}"
        );
        Ok(url)
    }

    fn body(host: &str, target: &str) -> Value {
        json!({
            "type": "CNAME",
            "name": host,
            "content": target,
            "ttl": TTL,
            "proxied": false,
            "comment": COMMENT,
        })
    }
}

/// Fit to stand in an address.
fn is_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[async_trait]
impl Records for Cloudflare {
    async fn at(&self, name: &str) -> Result<Vec<Record>> {
        let query = [("name", name), ("per_page", "100")];
        let get = self.client.get(self.records()).query(&query);
        let rows: Vec<Row> = self.call(get).await?;
        // The filter isn't relied on.
        let its = rows.into_iter().filter(|r| plain(&r.name) == name);
        let record = |r: Row| Record {
            ours: r.ours(),
            id: r.id,
            rtype: r.rtype,
            content: r.content,
        };
        Ok(its.map(record).collect())
    }

    async fn create(&self, host: &str, target: &str) -> Result<()> {
        self.check(host).await?;
        let post = self.client.post(self.records());
        let _: Value = self.call(post.json(&Self::body(host, target))).await?;
        Ok(())
    }

    async fn change(&self, id: &str, host: &str, target: &str) -> Result<()> {
        let put = self.client.put(self.own(id, host).await?);
        let _: Value = self.call(put.json(&Self::body(host, target))).await?;
        Ok(())
    }

    async fn remove(&self, id: &str, host: &str) -> Result<()> {
        let delete = self.client.delete(self.own(id, host).await?);
        let _: Value = self.call(delete).await?;
        Ok(())
    }
}
