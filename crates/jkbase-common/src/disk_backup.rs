//! Disk backups as a project's owner sees them: the price, the cost arithmetic, and the state
//! `GET /projects/{id}/backup` and `POST /projects/{id}/backup/disk` answer with.
//! Design: docs/disk-backups-design.md.
//!
//! **The price lives in [`PRICING`] and nowhere else**, as the slow tier's does: the server sends
//! it and every figure made from it, so no client has a copy that could drift. Money is integer
//! micro-dollars, a GB is 10^9 bytes.

use serde::{Deserialize, Serialize};

/// One gigabyte, decimal: what the price is per.
pub const GB: u64 = 1_000_000_000;

/// About how long copies stay once backups are turned off or the project is deleted.
pub const KEPT_AFTER_OFF_DAYS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskPricing {
    /// Micro-dollars per GB in use for a calendar month, prorated by the second.
    pub micro_usd_per_gb_month: u64,
    /// Bytes per GB in that price, so a client never assumes 2^30.
    pub gb_bytes: u64,
}

/// THE price.
pub const PRICING: DiskPricing = DiskPricing {
    micro_usd_per_gb_month: 300_000,
    gb_bytes: GB,
};

/// `byte_secs` (bytes × seconds backed up) in a month `month_secs` long, rounded up.
pub fn cost_micro_usd(byte_secs: u128, month_secs: u64) -> u64 {
    let div = u128::from(PRICING.gb_bytes) * u128::from(month_secs.max(1));
    let n = byte_secs.saturating_mul(u128::from(PRICING.micro_usd_per_gb_month));
    u64::try_from(n.div_ceil(div)).unwrap_or(u64::MAX)
}

/// `bytes` backed up for `[from, until)`, the figure its nightly copy was billed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BilledSpan {
    pub bytes: u64,
    pub from: u64,
    pub until: u64,
}

/// What `spans` cost in the month `[month_start, month_end)`, and with `bytes` backed up from
/// `now` to its end on top.
pub fn estimate(
    spans: &[BilledSpan],
    bytes: u64,
    now: u64,
    (month_start, month_end): (u64, u64),
) -> DiskCost {
    let month_secs = month_end.saturating_sub(month_start);
    let so_far = spans.iter().fold(0u128, |sum, s| {
        let secs = s
            .until
            .min(month_end)
            .saturating_sub(s.from.max(month_start));
        sum.saturating_add(u128::from(s.bytes) * u128::from(secs))
    });
    let rest = u128::from(bytes) * u128::from(month_end.saturating_sub(now));
    DiskCost {
        so_far_micro_usd: cost_micro_usd(so_far, month_secs),
        month_micro_usd: cost_micro_usd(so_far.saturating_add(rest), month_secs),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskCost {
    /// This month until now. Nothing before the first copy.
    pub so_far_micro_usd: u64,
    /// The whole month, if the disk stays as it is.
    pub month_micro_usd: u64,
}

/// How a project's disk backups stand. A server that doesn't offer them sends none of this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskBackup {
    /// They can be turned on. If not, they are on from when they could, and can be turned off.
    pub offered: bool,
    pub enabled: bool,
    /// Since when they are on.
    pub since_unix: Option<u64>,
    /// The app has a data disk. A dedicated database's own disk is none.
    pub has_disk: bool,
    /// What the disk takes up on the server now; `None` without one, or if it couldn't be read.
    pub bytes_in_use: Option<u64>,
    /// What that costs for a whole month; `None` while not offered, as `cost`.
    pub full_month_micro_usd: Option<u64>,
    /// `None` while off, unless copies were billed this month.
    pub cost: Option<DiskCost>,
    pub pricing: DiskPricing,
    /// [`KEPT_AFTER_OFF_DAYS`].
    pub kept_after_off_days: u64,
}

/// `POST /projects/{id}/backup/disk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDiskBackup {
    pub enabled: bool,
    /// To turn them on: the price the owner was shown. Another than today's is refused, so nobody
    /// agrees to one they didn't see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micro_usd_per_gb_month: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    /// The price is pinned: 10 GB for a whole month cost $3.00, whatever the month's length.
    #[test]
    fn a_gb_month_costs_the_price() {
        for days in [28, 31] {
            let month = days * DAY;
            let held = u128::from(10 * GB) * u128::from(month);
            assert_eq!(cost_micro_usd(held, month), 3_000_000);
        }
        assert_eq!(cost_micro_usd(1, 30 * DAY), 1, "rounded up");
        assert_eq!(cost_micro_usd(0, 0), 0);
        assert_eq!(cost_micro_usd(u128::MAX, 1), u64::MAX);
    }

    /// Only the part inside the month counts, each span at its own bytes; the rest of the month is
    /// a projection.
    #[test]
    fn the_estimate_averages_over_the_month() {
        let month = (100 * DAY, 130 * DAY);
        let span = |gb, from, until| BilledSpan {
            bytes: gb * GB,
            from: from * DAY,
            until: until * DAY,
        };
        let spans = [span(30, 90, 101), span(60, 101, 103), span(9, 131, 140)];
        // (30 GB × 1 day + 60 GB × 2 days) / 30 days = 5 GB, then 10 GB for 27 days = 9 GB.
        let c = estimate(&spans, 10 * GB, 103 * DAY, month);
        assert_eq!(c.so_far_micro_usd, 1_500_000);
        assert_eq!(c.month_micro_usd, 4_200_000);
        let none = estimate(&[], 0, 103 * DAY, month);
        assert_eq!(none, DiskCost::default());
    }
}
