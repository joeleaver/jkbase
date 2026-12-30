//! Every zone setting that matters, set explicitly: several of Bunny's defaults are unsafe here,
//! and a default can change under us.

use super::Json;
use crate::Wanted;
use serde_json::{Value, json};

/// The settings body. The cap is not in it: it has its own call, from a [`crate::Cap`] only.
pub(super) fn wanted(w: &Wanted) -> Value {
    let groups = [
        origin(w),
        cache_key(),
        caching(),
        visitors(w),
        content(),
        network(),
    ];
    let all = groups.into_iter().flat_map(|g| match g {
        Value::Object(o) => o,
        _ => Default::default(),
    });
    Value::Object(all.collect())
}

fn origin(w: &Wanted) -> Value {
    json!({
        // Origin, over TLS that is really checked (off by default).
        "OriginType": 0,
        "OriginUrl": format!("https://{}", w.origin_host),
        "OriginHostHeader": w.origin_host,
        "AddHostHeader": false,
        "VerifyOriginSSL": true,
        "FollowRedirects": false,
        "AWSSigningEnabled": false,
        "EnableWebSockets": false,
        // A retry fetches the whole file again, and origin's bytes count against the budget.
        "OriginRetries": 0,
        // One location asks origin for all the others. Illinois is the nearer of the two offered.
        "EnableOriginShield": true,
        "OriginShieldZoneCode": "IL",
        "EnableRequestCoalescing": true,
    })
}

fn cache_key() -> Value {
    json!({
        // One cached copy per path, whatever a visitor adds or sends (measured for the query).
        // A hostname or country in the key would also break purging one address.
        "IgnoreQueryStrings": true,
        "QueryStringVaryParameters": [],
        "CacheKeyHeaders": "",
        "EnableHostnameVary": false,
        "EnableWebpVary": false,
        "EnableAvifVary": false,
        "EnableMobileVary": false,
        "EnableCountryCodeVary": false,
        "EnableCountryStateCodeVary": false,
        "EnableCookieVary": false,
        "DisableCookies": true,
    })
}

fn caching() -> Value {
    json!({
        // Origin's Cache-Control decides, and nothing outlives a purge or an origin's refusal.
        "CacheControlMaxAgeOverride": -1,
        "CacheControlPublicMaxAgeOverride": -1,
        "CacheErrorResponses": false,
        "UseStaleWhileUpdating": false,
        "UseStaleWhileOffline": false,
        "UseBackgroundUpdate": false,
        "EnableSmartCache": false,
        "EnableCacheSlice": false,
    })
}

fn visitors(w: &Wanted) -> Value {
    json!({
        // Who may fetch.
        "ZoneSecurityEnabled": w.signed_only,
        "ZoneSecurityIncludeHashRemoteIP": false,
        "BlockPostRequests": true,
        "BlockRootPathAccess": false,
        "BlockNoneReferrer": false,
        "AllowedReferrers": [],
        "BlockedReferrers": [],
        "BlockedIps": [],
        "BlockedCountries": [],
        "BudgetRedirectedCountries": [],
        // No limits a visitor could meet: a school or a mobile carrier is one address to Bunny, and
        // a game is gigabytes (docs/cdn-operations.md, "Past the budget").
        "ConnectionLimitPerIPCount": 0,
        "RequestLimit": 0,
        "LimitRatePerSecond": 0,
        "LimitRateAfter": 0,
    })
}

fn content() -> Value {
    json!({
        // What is served is what origin sent: its headers, its bytes.
        "EnableAccessControlOriginHeader": false,
        "AddCanonicalHeader": false,
        "OptimizerEnabled": false,
        "EnableBunnyImageAi": false,
        "PreloadingScreenEnabled": false,
        "ErrorPageEnableCustomCode": false,
        "ErrorPageEnableStatuspageWidget": false,
        "ErrorPageWhitelabel": true,
        "StickySessionType": 0,
    })
}

fn network() -> Value {
    json!({
        // We bring the certificates.
        "EnableAutoSSL": false,
        "DisableLetsEncrypt": true,
        "EnableTLS1": false,
        "EnableTLS1_1": false,

        // Visitors' addresses go nowhere.
        "EnableLogging": false,
        "LoggingIPAnonymizationEnabled": true,
        "LoggingSaveToStorage": false,
        "LogForwardingEnabled": false,

        // Standard network, everywhere it reaches.
        "Type": 0,
        "EnableGeoZoneUS": true,
        "EnableGeoZoneEU": true,
        "EnableGeoZoneASIA": true,
        "EnableGeoZoneSA": true,
        "EnableGeoZoneAF": true,
    })
}

/// Things a zone could be tied to that would answer in origin's place. We never set them, so
/// their "none" is only recognised.
const TIED_TO: [&str; 8] = [
    "StorageZoneId",
    "EdgeScriptId",
    "MiddlewareScriptId",
    "MagicContainersAppId",
    "LoadBalancerId",
    "PermaCacheStorageZoneId",
    "LoggingStorageZoneId",
    "VideoLibraryId",
];

fn is_none(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n <= 0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// Names of the settings that don't read back as wanted. Never their values.
pub(super) fn differences(zone: &Json, w: &Wanted) -> Vec<String> {
    let mut out = Vec::new();
    for (name, want) in wanted(w).as_object().into_iter().flatten() {
        // The one that is read under another name than it is set by.
        let read_as = match name.as_str() {
            "EnableWebpVary" => "EnableWebPVary",
            n => n,
        };
        let same = match zone.get(read_as) {
            // Missing: we can't say that it is safe.
            None => false,
            Some(have) => is_same(have, want) || (is_empty(have) && is_empty(want)),
        };
        if !same {
            out.push(name.clone());
        }
    }
    for name in TIED_TO {
        if !zone.get(name).is_none_or(is_none) {
            out.push(name.into());
        }
    }
    out
}

/// Bunny returns some numbers as `0.0` that were set as `0`; to `Value` those differ.
fn is_same(have: &Value, want: &Value) -> bool {
    match (have, want) {
        (Value::Number(h), Value::Number(w)) => h.as_f64() == w.as_f64(),
        _ => have == want,
    }
}

/// "Nothing given", which Bunny returns as either.
fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}
