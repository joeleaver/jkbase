//! Marketing-stream helpers shared by `marketing.rs` and `mailto_unsub.rs`: a provisioned
//! marketing stream, a marketing send, and the unsubscribe token it carried.

use axum::http::StatusCode;
use jkbase_common::mail_edge::Stream;
use serde_json::json;

use super::{Edge, Harness, PROJECT, post};

/// jkbase's confirm identity (and mailto unsubscribe domain) under the harness's suffix.
pub const CONFIRM_DOMAIN: &str = "unsub.m.jkbase.test";

/// Provision the harness project's marketing stream, with jkbase's confirm identity on it.
pub fn marketing_ready(h: &Harness) {
    let o = h.store.get_mail_outbound(PROJECT).unwrap().unwrap();
    let mut prov = h.store.get_mail_provisioned(&o.mail_id).unwrap().unwrap();
    prov.streams.push(Stream::Marketing);
    prov.provider_paused.insert(Stream::Marketing, false);
    prov.confirm_identity = Some(CONFIRM_DOMAIN.into());
    h.store.put_mail_provisioned(&prov).unwrap();
}

pub fn marketing_body(to: &str, list: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "from": "Acme <news@acme.example>",
        "to": [to],
        "subject": "December news",
        "text": "Hello.",
        "stream": "marketing",
        "list": list,
    }))
    .unwrap()
}

/// A marketing send; `(status, error code)`.
pub async fn send_marketing(
    edge: &Edge,
    secret: &str,
    to: &str,
    list: &str,
) -> (StatusCode, String) {
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(secret),
        marketing_body(to, list),
    )
    .await;
    (s, v["code"].as_str().unwrap_or_default().to_string())
}

/// The raw last captured message to `rcpt`.
fn raw_to(edge: &Edge, rcpt: &str) -> String {
    let got = edge.capture.captured();
    let m = got
        .iter()
        .rfind(|c| c.recipients.iter().any(|r| r.eq_ignore_ascii_case(rcpt)))
        .expect("a captured message to the recipient");
    String::from_utf8_lossy(&m.raw).to_string()
}

/// The unsubscribe token in the `List-Unsubscribe` of a captured message to `rcpt`.
pub fn token_of(edge: &Edge, rcpt: &str) -> String {
    let raw = raw_to(edge, rcpt);
    let start = raw
        .find("https://mail.jkbase.test/u/")
        .expect("unsubscribe link")
        + 27;
    raw[start..start + 39].to_string()
}

/// The mailto address in the `List-Unsubscribe` of a captured message to `rcpt`, if it names one.
pub fn mailto_of(edge: &Edge, rcpt: &str) -> Option<String> {
    let raw = raw_to(edge, rcpt);
    let start = raw.find("<mailto:")? + 8;
    Some(raw[start..start + raw[start..].find('>').unwrap()].to_string())
}
