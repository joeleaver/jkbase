//! The CDN's customer-facing contract (docs/static-edge-cdn-design.md, "Paying for CDN traffic"):
//! list prices by region, the cost arithmetic, and the `GET /projects/{id}/cdn` summary the
//! control API serves and the CLI and console show.
//!
//! **Prices live in [`PRICING`] and nowhere else**, as the slow tier's do: the server computes
//! every dollar figure and sends the price list alongside. Bytes are `u64` and a GB is 10^9, the
//! provider's own unit: one install of a real game is about 2 GB, so a project's month runs to TBs.

use crate::slow_tier::MICRO_USD;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The request header by which a zone proves itself to origin. The provider sets it on every
/// fetch, over whatever a visitor sent under that name.
pub const ORIGIN_SECRET_HEADER: &str = "x-jkbase-cdn-origin";

/// The one spelling under which the CDN may cache an object, and a purge finds it there: the path of
/// its files address, with everything percent-encoded that a browser or the provider may not leave
/// as it is. A file can be asked for in many spellings, and each would be cached apart.
pub fn file_path(bucket: &str, key: &str) -> String {
    let mut path = String::with_capacity(bucket.len() + key.len() + 2);
    for part in ["/", bucket, "/", key] {
        for b in part.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => path.push(b.into()),
                _ if b"/-._~!$&'()+,;=:@".contains(&b) => path.push(b.into()),
                _ => path.push_str(&format!("%{b:02X}")),
            }
        }
    }
    path
}

/// One gigabyte, decimal: what the prices are per.
pub const GB: u64 = 1_000_000_000;

/// Shares of the budget, in percent, at which the owner is told. The last is the cut-off itself.
pub const THRESHOLDS: [u8; 4] = [50, 80, 95, 100];

/// Where a byte was delivered, as prices tell regions apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    EuropeNorthAmerica,
    AsiaOceania,
    SouthAmerica,
    MiddleEastAfrica,
    /// Bytes the provider counted but didn't place, or placed under a name we don't know. Priced
    /// as the dearest region, so an estimate never reads low.
    Unknown,
}

/// The provider's list prices, micro-dollars per GB. Sent verbatim in every summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnPricing {
    pub europe_north_america: u64,
    pub asia_oceania: u64,
    pub south_america: u64,
    pub middle_east_africa: u64,
    /// Bytes per GB in the prices above: always [`GB`].
    pub gb_bytes: u64,
}

/// Read on the provider's own page, 2026-12-17.
pub const PRICING: CdnPricing = CdnPricing {
    europe_north_america: 10_000,
    asia_oceania: 30_000,
    south_america: 45_000,
    middle_east_africa: 60_000,
    gb_bytes: GB,
};

impl CdnPricing {
    pub fn per_gb(&self, region: Region) -> u64 {
        match region {
            Region::EuropeNorthAmerica => self.europe_north_america,
            Region::AsiaOceania => self.asia_oceania,
            Region::SouthAmerica => self.south_america,
            Region::MiddleEastAfrica | Region::Unknown => self.middle_east_africa,
        }
    }
}

pub type ByRegion = BTreeMap<Region, u64>;

/// What `by_region` costs at list price, in micro-dollars, each region rounded up.
pub fn cost_micro_usd(by_region: &ByRegion) -> u64 {
    by_region
        .iter()
        .map(|(r, bytes)| {
            let exact = u128::from(*bytes) * u128::from(PRICING.per_gb(*r));
            u64::try_from(exact.div_ceil(u128::from(GB))).unwrap_or(u64::MAX)
        })
        .fold(0, u64::saturating_add)
}

/// `$` figure for a micro-dollar amount, to the cent, rounded up.
pub fn fmt_usd(micro: u64) -> String {
    let cents = micro.div_ceil(MICRO_USD / 100);
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// Whether `spend` has reached `percent` of `budget`. A zero budget is always spent.
pub fn reached(spend: u64, budget: u64, percent: u8) -> bool {
    u128::from(spend) * 100 >= u128::from(budget) * u128::from(percent)
}

/// Hours left at the present speed at which the owner is told, too: in a launch the shares above
/// can go by within minutes.
pub const HOURS_LEFT: [u64; 3] = [24, 6, 1];

/// Said wherever a budget is. **It is no hard limit**, and no number of minutes is promised.
pub const LATE: &str = "The figures run behind the traffic, so the CDN can stop some time after the \
                        budget is reached; what is sent until then is billed too.";

/// How fast the budget is being used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CdnPace {
    /// The provider's figures haven't moved for a while, or not often enough yet to tell a speed.
    /// **It doesn't mean there is no traffic.** `since_unix`: when they last moved.
    NoFreshFigures {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_unix: Option<u64>,
    },
    Measured {
        bytes_per_hour: u64,
        /// When the figures behind it last moved.
        as_of_unix: u64,
        /// When the budget ends at this speed. None: not within the month.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_unix: Option<u64>,
    },
}

/// One warning to the owner. Kept in the project's record: jkbase has no way to mail an owner yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnNotice {
    pub at_unix: u64,
    /// The UTC month it is about, `YYYY-MM`.
    pub month: String,
    /// One of [`THRESHOLDS`]; with `hours_left`, the share used, whatever it is.
    pub percent: u8,
    pub used_bytes: u64,
    pub budget_bytes: u64,
    /// Told for its speed: one of [`HOURS_LEFT`], within which the budget ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours_left: Option<u64>,
    /// When `used_bytes` was read from the provider. None: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub figures_unix: Option<u64>,
}

impl CdnNotice {
    pub fn text(&self) -> String {
        let (used, budget) = (fmt_bytes(self.used_bytes), fmt_bytes(self.budget_bytes));
        let month = &self.month;
        let what = if let Some(h) = self.hours_left {
            let h = if h == 1 {
                "an hour".into()
            } else {
                format!("{h} hours")
            };
            format!(
                "At the latest speed the CDN budget for {month} ends within {h} ({used} of {budget} used). Then files on the CDN stop being served."
            )
        } else if self.percent >= 100 {
            format!(
                "The CDN budget for {month} is used up ({used} of {budget}). Files on the CDN are not served until it is raised or the month ends."
            )
        } else {
            format!(
                "{}% of the CDN budget for {month} is used ({used} of {budget}). At 100% files on the CDN stop being served.",
                self.percent
            )
        };
        let age = match self.figures_unix {
            Some(t) if self.at_unix.saturating_sub(t) < 120 => "just before".to_string(),
            Some(t) => format!("{} minutes before", self.at_unix.saturating_sub(t) / 60),
            None => return format!("{what} The provider's figures couldn't be read yet."),
        };
        format!("{what} Figures read {age}; the provider's own run behind.")
    }
}

/// What a project's CDN is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CdnState {
    Off,
    /// A zone is taken and being set up. Files still come from jkbase, but where the CDN is being
    /// set up again: then DNS may still lead there.
    SettingUp,
    On,
    /// The month's budget is used up: the CDN refuses every request.
    OverBudget,
    /// The provider stopped it, and not for this budget: the platform operator has to act.
    Stopped,
    SwitchingOff,
}

/// One month's traffic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnMonth {
    /// `YYYY-MM`, UTC.
    pub month: String,
    /// Sent to visitors by the CDN.
    pub delivered_bytes: u64,
    /// Fetched by the CDN from jkbase. Counts against the budget too.
    pub origin_bytes: u64,
    pub by_region: ByRegion,
    /// `delivered_bytes` at list price.
    pub cost_micro_usd: u64,
    /// A record of it can't be read: the figures are the least it can have been.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}

impl CdnMonth {
    pub fn used_bytes(&self) -> u64 {
        self.delivered_bytes.saturating_add(self.origin_bytes)
    }
}

/// `GET /projects/{id}/cdn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnSummary {
    pub project_id: String,
    /// This server has a CDN at all.
    pub offered: bool,
    pub state: CdnState,
    /// What setting up or switching off is waiting for or failed on, in plain words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// A month's bytes, delivered and fetched together. 0: the CDN can't be switched on.
    pub budget_bytes: u64,
    pub this_month: CdnMonth,
    /// When the provider's figures were last read. They run behind the traffic itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_read_unix: Option<u64>,
    /// None unless the CDN serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<CdnPace>,
    /// [`LATE`].
    pub late: String,
    /// Past months, newest first.
    pub earlier: Vec<CdnMonth>,
    /// Newest first.
    pub notices: Vec<CdnNotice>,
    pub pricing: CdnPricing,
}

/// `PUT /projects/{id}/cdn/budget`, platform admin only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetCdnBudget {
    pub bytes_per_month: u64,
}

/// What became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnBudgetSet {
    pub budget_bytes: u64,
    pub used_bytes: u64,
    /// The provider has the new limit now, read back, or the project has no zone. For a stop, no
    /// zone nobody is on record for serves either. If `false`, `problem` says what failed or
    /// can't be told, and it is tried again until it holds.
    pub in_force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A zone as the operator sees it: `GET /cdn/zones`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnZoneInfo {
    pub zone_id: u64,
    /// `free`, `assigned`, `retiring` or `parked`; `damaged` if its row can't be read.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnPool {
    pub offered: bool,
    pub free: usize,
    /// Since when it is held after a restore, until `POST /cdn/resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since_unix: Option<u64>,
    /// Why the mark that shows a restore can't be written. Nothing new is given out meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_problem: Option<String>,
    pub zones: Vec<CdnZoneInfo>,
}

/// `POST /cdn/zones`: the ids the operator script printed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddCdnZones {
    pub zone_ids: Vec<u64>,
}

/// `PUT /projects/{id}/cdn/switch`, platform admin only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchCdn {
    pub on: bool,
}

const UNITS: [(&str, u64); 4] = [
    ("TB", 1000 * GB),
    ("GB", GB),
    ("MB", 1_000_000),
    ("KB", 1000),
];

/// Decimal units, as the provider's prices and caps are.
pub fn fmt_bytes(n: u64) -> String {
    for (unit, size) in UNITS {
        if n >= size {
            let hundredths = u128::from(n) * 100 / u128::from(size);
            return format!("{}.{:02} {unit}", hundredths / 100, hundredths % 100);
        }
    }
    format!("{n} B")
}

/// `2TB`, `500 GB`, `1.5tb` or `0`. A bare number other than 0 is refused: nobody can tell
/// whether GB or bytes was meant, and the two differ by a cut-off.
pub fn parse_bytes(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s == "0" {
        return Ok(0);
    }
    let bad = || format!("{s:?} isn't a size: write it like 500GB or 2TB, or 0");
    let upper = s.to_ascii_uppercase();
    let (num, size) = UNITS
        .iter()
        .find_map(|(u, size)| upper.strip_suffix(u).map(|n| (n.trim_end(), *size)))
        .ok_or_else(bad)?;
    let (whole, frac) = num.split_once('.').unwrap_or((num, "0"));
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(frac) || frac.len() > 3 {
        return Err(bad());
    }
    let thousandths = whole
        .parse::<u128>()
        .ok()
        .and_then(|w| w.checked_mul(1000))
        .zip(format!("{frac:0<3}").parse::<u128>().ok())
        .and_then(|(w, f)| (w + f).checked_mul(u128::from(size)))
        .ok_or_else(bad)?;
    u64::try_from(thousandths / 1000).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_month_costs_its_regions_at_list_price() {
        let m = ByRegion::from([
            (Region::EuropeNorthAmerica, 1000 * GB),
            (Region::SouthAmerica, 100 * GB),
        ]);
        assert_eq!(cost_micro_usd(&m), 10 * MICRO_USD + 4_500_000);
        assert_eq!(cost_micro_usd(&ByRegion::new()), 0);
        // Unplaced bytes read high, a part of a micro-dollar is one, and nothing wraps.
        let one = ByRegion::from([(Region::Unknown, 1)]);
        assert_eq!(cost_micro_usd(&one), 1);
        let gb = ByRegion::from([(Region::Unknown, GB)]);
        assert_eq!(cost_micro_usd(&gb), 60_000);
        let all = ByRegion::from([(Region::Unknown, u64::MAX), (Region::AsiaOceania, u64::MAX)]);
        assert!(cost_micro_usd(&all) > MICRO_USD);
        assert_eq!(fmt_usd(14_300_001), "$14.31");
        assert_eq!(fmt_usd(0), "$0.00");
    }

    #[test]
    fn thresholds_are_exact_at_tb_sizes() {
        let tb = 1000 * GB;
        assert!(!reached(tb - 1, 2 * tb, 50));
        assert!(reached(tb, 2 * tb, 50));
        assert!(reached(0, 0, 50));
        assert!(!reached(u64::MAX - 1, u64::MAX, 100));
    }

    #[test]
    fn sizes_read_and_print() {
        for (s, n) in [
            ("0", 0),
            ("2TB", 2000 * GB),
            ("500 GB", 500 * GB),
            ("1.5tb", 1500 * GB),
            ("2.125GB", 2_125_000_000),
        ] {
            assert_eq!(parse_bytes(s), Ok(n), "{s}");
        }
        for s in [
            "",
            "5",
            "GB",
            "-1GB",
            "1.GB",
            ".5GB",
            "1.2345GB",
            "1e3GB",
            "99999999999TB",
            "2TiB",
        ] {
            assert!(parse_bytes(s).is_err(), "{s}");
        }
        assert_eq!(fmt_bytes(2_100_000_000), "2.10 GB");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_bytes(3000 * GB), "3.00 TB");
    }
}
