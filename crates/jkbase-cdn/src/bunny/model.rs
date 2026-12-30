//! Bunny's answers. Read strictly: a figure that is missing is an error, never a 0, since a cap
//! or a usage of 0 would mean "no limit" and "nothing spent".

use super::{Json, Rules, rules, settings};
use crate::{CdnError, Wanted, Zone, ZoneHost, ZoneId, ZoneUsage};
use jkbase_common::cdn::{ByRegion, Region};
use serde_json::Value;

pub(super) struct RawZone {
    pub(super) id: ZoneId,
    zone: Json,
}

fn bad(why: &'static str) -> CdnError {
    CdnError::BadAnswer {
        call: "read zone",
        why,
    }
}

impl RawZone {
    pub(super) fn new(id: ZoneId, v: Value) -> Result<Self, CdnError> {
        let Value::Object(zone) = v else {
            return Err(bad("not a zone"));
        };
        let zone: Json = zone.into_iter().collect();
        if zone.get("Id").and_then(whole) != Some(id.get()) {
            return Err(bad("another zone than was asked for"));
        }
        if !matches!(
            zone.get("EdgeRules"),
            Some(Value::Array(_)) | Some(Value::Null)
        ) {
            return Err(bad("no list of rules"));
        }
        Ok(Self { id, zone })
    }

    pub(super) fn value(&self) -> &Json {
        &self.zone
    }

    pub(super) fn rules(&self) -> &Rules {
        match self.zone.get("EdgeRules") {
            Some(Value::Array(a)) => a,
            _ => &[],
        }
    }

    pub(super) fn token_key(&self) -> Option<&str> {
        self.zone.get("ZoneSecurityKey")?.as_str()
    }

    pub(super) fn zone(&self, wanted: Option<&Wanted>) -> Result<Zone, CdnError> {
        let get = |k: &str| self.zone.get(k).unwrap_or(&Value::Null);
        let flag = |k: &str| get(k).as_bool();
        let (mut hostnames, mut cname) = (Vec::new(), String::new());
        for h in get("Hostnames")
            .as_array()
            .ok_or(bad("no list of hostnames"))?
        {
            let name = h["Value"]
                .as_str()
                .ok_or(bad("a hostname without a name"))?
                .to_string();
            // Bunny's own name for the zone, which others are pointed at.
            if h["IsSystemHostname"].as_bool() == Some(true) {
                cname = name;
                continue;
            }
            hostnames.push(ZoneHost {
                name,
                certificate: h["HasCertificate"].as_bool() == Some(true),
                force_https: h["ForceSSL"].as_bool() == Some(true),
            });
        }
        let (mut differences, mut has_key) = (Vec::new(), false);
        if let Some(w) = wanted {
            differences = settings::differences(&self.zone, w);
            has_key = self.token_key() == Some(w.token_key.expose());
            if !has_key {
                differences.push("ZoneSecurityKey".into());
            }
            differences.extend(rules::differences(self.rules(), w));
        }
        Ok(Zone {
            id: self.id,
            cname,
            live: flag("Enabled").ok_or(bad("no Enabled"))? && flag("Suspended") != Some(true),
            cap: whole(get("MonthlyBandwidthLimit")).ok_or(bad("no monthly cap"))?,
            used_this_month: bytes(get("MonthlyBandwidthUsed")).ok_or(bad("no monthly usage"))?,
            hostnames,
            rules: self.rules().len(),
            blocked: rules::is_blocked(self.rules()),
            has_key,
            differences,
        })
    }
}

/// A whole number, which Bunny may write as `5.0`. Any other fraction is no answer.
pub(super) fn whole(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        (f >= 0.0 && f.fract() == 0.0 && f <= (1u64 << 53) as f64).then_some(f as u64)
    })
}

/// A count of bytes, which may come as a float.
fn bytes(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        (f.is_finite() && f >= 0.0).then_some(f.ceil() as u64)
    })
}

/// Bunny names places as `EU: London, UK`.
fn region(place: &str) -> Region {
    let zone = place.split(':').next().unwrap_or_default().trim();
    match zone.to_ascii_uppercase().as_str() {
        "EU" | "NA" | "US" => Region::EuropeNorthAmerica,
        "ASIA" | "AS" | "OC" => Region::AsiaOceania,
        "SA" => Region::SouthAmerica,
        "AF" | "ME" => Region::MiddleEastAfrica,
        _ => Region::Unknown,
    }
}

pub(super) fn usage(v: &Value) -> Result<ZoneUsage, CdnError> {
    let bad = |why| CdnError::BadAnswer {
        call: "read usage",
        why,
    };
    let total = bytes(&v["TotalBandwidthUsed"]).ok_or(bad("no total"))?;
    let mut by_region = ByRegion::new();
    let mut placed = 0u64;
    match &v["GeoTrafficDistribution"] {
        Value::Null => {}
        Value::Object(places) => {
            for (place, n) in places {
                let n = bytes(n).ok_or(bad("a region without a number"))?;
                placed = placed.saturating_add(n);
                if n > 0 {
                    let sum = by_region.entry(region(place)).or_default();
                    *sum = sum.saturating_add(n);
                }
            }
        }
        _ => return Err(bad("no list of regions")),
    }
    if total > placed {
        let unknown = by_region.entry(Region::Unknown).or_default();
        *unknown = unknown.saturating_add(total - placed);
    }
    Ok(ZoneUsage {
        delivered: total.max(placed),
        by_region,
    })
}
