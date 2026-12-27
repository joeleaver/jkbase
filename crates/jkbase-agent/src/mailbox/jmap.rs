//! The few JMAP calls that put settings into Stalwart, over loopback, as its recovery
//! administrator. A refusal of any part of a call is an error: settings are applied whole or not.

use anyhow::{Context, Result, bail};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use std::time::Duration;

/// One call. Every one works on a handful of small objects in a local store.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Its answer: the largest is a list of settings objects.
const MAX_ANSWER: usize = 8 * 1024 * 1024;

/// The most objects Stalwart puts in one answer (its `maxObjectsInGet`; more are left out without
/// a word).
const MAX_OBJECTS: usize = 500;

/// An answer other than success. Found in an error by `downcast_ref`.
#[derive(Debug)]
pub(super) struct HttpStatus(pub StatusCode);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

pub(super) struct Client {
    addr: SocketAddr,
    authorization: String,
}

impl Client {
    pub fn new(addr: SocketAddr, user: &str, password: &str) -> Self {
        use base64::Engine;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Self {
            addr,
            authorization: format!("Basic {basic}"),
        }
    }

    /// One method call; its arguments never appear in an error, as they can hold a secret.
    pub async fn call(&self, method: &str, arguments: Value) -> Result<Value> {
        tokio::time::timeout(CALL_TIMEOUT, self.exchange(method, arguments))
            .await
            .map_err(|_| anyhow::anyhow!("no answer in {CALL_TIMEOUT:?}"))
            .and_then(|r| r)
            .with_context(|| format!("mail server call {method}"))
    }

    async fn exchange(&self, method: &str, arguments: Value) -> Result<Value> {
        let body = json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:stalwart:jmap",
            ],
            "methodCalls": [[method, arguments, "0"]],
        });
        let stream = tokio::net::TcpStream::connect(self.addr).await?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let conn = tokio::spawn(conn);
        let req = Request::post("/jmap/")
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, &self.authorization)
            .body(Full::new(Bytes::from(body.to_string())))?;
        let response = sender.send_request(req).await?;
        let status = response.status();
        let answer = Limited::new(response.into_body(), MAX_ANSWER)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("reading the answer: {e}"))?
            .to_bytes();
        conn.abort();
        if !status.is_success() {
            return Err(HttpStatus(status).into());
        }
        let mut answer: Value = serde_json::from_slice(&answer).context("answer is not JSON")?;
        let result = answer["methodResponses"][0].take();
        if result[0] != method {
            bail!("refused: {}", refusal(&result[1]));
        }
        Ok(result[1].clone())
    }

    /// All objects of a kind there are few of. As many as one answer holds may be a part of them,
    /// which is an error.
    pub async fn list(&self, kind: &str) -> Result<Vec<Value>> {
        let list = self.get(kind, json!({})).await?;
        if list.len() >= MAX_OBJECTS {
            bail!("{kind}: {MAX_OBJECTS} or more objects");
        }
        Ok(list)
    }

    /// The objects of a kind that match `filter`.
    pub async fn find(&self, kind: &str, filter: Value) -> Result<Vec<Value>> {
        let method = format!("{kind}/query");
        let answer = self.call(&method, json!({ "filter": filter })).await?;
        let Some(ids) = answer["ids"].as_array() else {
            bail!("{method} answered without ids");
        };
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.get(kind, json!({ "ids": ids })).await
    }

    async fn get(&self, kind: &str, arguments: Value) -> Result<Vec<Value>> {
        let mut answer = self.call(&format!("{kind}/get"), arguments).await?;
        match answer["list"].take() {
            Value::Array(list) => Ok(list),
            _ => bail!("{kind}/get answered without a list"),
        }
    }

    pub async fn create(&self, kind: &str, value: Value) -> Result<String> {
        let answer = self
            .set(kind, json!({ "create": { "new": value } }))
            .await?;
        match answer["created"]["new"]["id"].as_str() {
            Some(id) => Ok(id.to_string()),
            None => bail!("{kind} was not created"),
        }
    }

    pub async fn update(&self, kind: &str, id: &str, value: Value) -> Result<()> {
        let answer = self.set(kind, json!({ "update": { id: value } })).await?;
        if answer["updated"].get(id).is_none() {
            bail!("{kind} was not updated");
        }
        Ok(())
    }

    pub async fn destroy(&self, kind: &str, ids: &[String]) -> Result<()> {
        let answer = self.set(kind, json!({ "destroy": ids })).await?;
        if answer["destroyed"].as_array().map(Vec::len) != Some(ids.len()) {
            bail!("{kind}: not all of {} objects were removed", ids.len());
        }
        Ok(())
    }

    async fn set(&self, kind: &str, arguments: Value) -> Result<Value> {
        let answer = self.call(&format!("{kind}/set"), arguments).await?;
        for refused in ["notCreated", "notUpdated", "notDestroyed"] {
            let first = answer[refused].as_object().and_then(|m| m.values().next());
            if let Some(why) = first {
                bail!("{kind}: {refused}: {}", refusal(why));
            }
        }
        Ok(answer)
    }
}

/// What to say of a refusal: its kind and the fields it names. Not the description, which may
/// quote a value (P0-MBX-7).
fn refusal(error: &Value) -> String {
    let mut out = Map::new();
    if let Some(Value::String(kind)) = error.get("type") {
        out.insert(
            "type".into(),
            kind.chars().take(80).collect::<String>().into(),
        );
    }
    let mut fields: Vec<Value> = Vec::new();
    for key in ["properties", "validationErrors"] {
        for item in error[key].as_array().into_iter().flatten().take(8) {
            let name = item.as_str().or_else(|| item["property"].as_str());
            fields.extend(name.map(|n| n.chars().take(80).collect::<String>().into()));
        }
    }
    out.insert("fields".into(), fields.into());
    Value::Object(out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_names_fields_and_quotes_no_value() {
        let said = refusal(&json!({
            "type": "invalidProperties",
            "description": "secret 'hunter2' is too weak",
            "properties": ["credentials"],
            "validationErrors": [{"property": "secret", "value": "hunter2"}],
        }));
        assert!(said.contains("invalidProperties") && said.contains("credentials"));
        assert!(!said.contains("hunter2"), "{said}");
        assert_eq!(refusal(&Value::Null), r#"{"fields":[]}"#);
    }
}
