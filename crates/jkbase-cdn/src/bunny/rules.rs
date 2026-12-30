//! The edge rules jkbase puts on a zone. Each is known by its description, as Bunny gives a rule's
//! id only when the zone is read again.

use super::Rules;
use super::model::whole;
use crate::Wanted;
use jkbase_common::cdn::ORIGIN_SECRET_HEADER;
use serde_json::{Value, json};

const BLOCK_ALL: &str = "jkbase: block everything";
const ONLY_READS: &str = "jkbase: only GET and HEAD";
const TO_ORIGIN: &str = "jkbase: requests to origin";

// Bunny's numbers.
const BLOCK_REQUEST: u64 = 4;
const SET_REQUEST_HEADER: u64 = 6;
const STRIP_COOKIES_TO_ORIGIN: u64 = 37;
const URL: u64 = 0;
const METHOD: u64 = 9;
const ANY: u64 = 0;
const NONE: u64 = 2;

fn every_request() -> Value {
    json!([{ "Type": URL, "PatternMatches": ["*"], "PatternMatchingType": ANY }])
}

/// Bunny has no call that disables a zone. This rule is what "disabled" means.
pub(super) fn block(on: bool) -> Value {
    json!({
        "Description": BLOCK_ALL,
        "Enabled": on,
        "ActionType": BLOCK_REQUEST,
        "Triggers": every_request(),
        "TriggerMatchingType": ANY,
    })
}

/// The rules that stay on whether the zone is blocked or not.
pub(super) fn standing(wanted: &Wanted) -> [Value; 2] {
    [
        // Measured: without it PUT and DELETE reach origin.
        json!({
            "Description": ONLY_READS,
            "Enabled": true,
            "ActionType": BLOCK_REQUEST,
            "Triggers": [
                { "Type": METHOD, "PatternMatches": ["GET", "HEAD"], "PatternMatchingType": NONE }
            ],
            "TriggerMatchingType": ANY,
        }),
        // A visitor's cookies and login would otherwise be forwarded, and origin needs neither.
        json!({
            "Description": TO_ORIGIN,
            "Enabled": true,
            "ActionType": SET_REQUEST_HEADER,
            "ActionParameter1": ORIGIN_SECRET_HEADER,
            "ActionParameter2": wanted.origin_secret.expose(),
            "Triggers": every_request(),
            "TriggerMatchingType": ANY,
            "ExtraActions": [
                { "ActionType": STRIP_COOKIES_TO_ORIGIN },
                { "ActionType": SET_REQUEST_HEADER, "ActionParameter1": "Authorization",
                  "ActionParameter2": "" },
            ],
        }),
    ]
}

fn description(rule: &Value) -> &str {
    rule["Description"].as_str().unwrap_or_default()
}

/// A rule's id, if it can go into an address.
fn guid(rule: &Value) -> Option<&str> {
    let g = rule["Guid"].as_str()?;
    let ok = !g.is_empty() && g.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    ok.then_some(g)
}

/// The rules on the zone with `want`'s description, by id.
pub(super) fn ours<'a>(
    rules: &'a Rules,
    want: &Value,
) -> impl Iterator<Item = (&'a str, &'a Value)> {
    let name = description(want).to_string();
    rules
        .iter()
        .filter(move |r| description(r) == name)
        .filter_map(|r| Some((guid(r)?, r)))
}

pub(super) fn foreign(rules: &Rules) -> impl Iterator<Item = &str> {
    rules
        .iter()
        .filter(|r| ![BLOCK_ALL, ONLY_READS, TO_ORIGIN].contains(&description(r)))
        .filter_map(guid)
}

/// Whether `have`, as read, does exactly what `want` says.
pub(super) fn same(have: &Value, want: &Value) -> bool {
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let list = |v: &Value, k: &str| v[k].as_array().cloned().unwrap_or_default();
    let action = |v: &Value| {
        (
            whole(&v["ActionType"]),
            text(v, "ActionParameter1"),
            text(v, "ActionParameter2"),
            text(v, "ActionParameter3"),
        )
    };
    let trigger = |v: &Value| {
        (
            whole(&v["Type"]),
            whole(&v["PatternMatchingType"]),
            list(v, "PatternMatches"),
            text(v, "Parameter1"),
        )
    };
    have["Enabled"].as_bool() == want["Enabled"].as_bool()
        && whole(&have["TriggerMatchingType"]) == whole(&want["TriggerMatchingType"])
        && action(have) == action(want)
        && list(have, "ExtraActions")
            .iter()
            .map(action)
            .eq(list(want, "ExtraActions").iter().map(action))
        && list(have, "Triggers")
            .iter()
            .map(trigger)
            .eq(list(want, "Triggers").iter().map(trigger))
}

pub(super) fn is_blocked(rules: &Rules) -> bool {
    rules.iter().any(|r| same(r, &block(true)))
}

/// What of ours is missing or otherwise, and whether there is anything of anyone else's.
pub(super) fn differences(rules: &Rules, wanted: &Wanted) -> Vec<String> {
    let mut out: Vec<String> = standing(wanted)
        .iter()
        .filter(|w| {
            let mut have = rules.iter().filter(|r| description(r) == description(w));
            !(have.next().is_some_and(|r| same(r, w)) && have.next().is_none())
        })
        .map(|w| format!("rule {:?}", description(w)))
        .collect();
    if is_blocked(rules) != wanted.blocked {
        out.push(format!("rule {BLOCK_ALL:?}"));
    }
    let ours = [BLOCK_ALL, ONLY_READS, TO_ORIGIN];
    if rules.iter().any(|r| !ours.contains(&description(r))) {
        out.push("a rule that isn't ours".into());
    }
    out
}
