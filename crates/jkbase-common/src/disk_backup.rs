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

/// THE price, for whoever turns them on now. Backups that are on keep the one agreed to.
pub const PRICING: DiskPricing = DiskPricing {
    micro_usd_per_gb_month: 300_000,
    gb_bytes: GB,
};

/// The first price there was, for backups that don't say what their owner agreed to: an older
/// server dropped it. **It never goes up**; if [`PRICING`] ever goes below it, so must this.
pub const FIRST_MICRO_USD_PER_GB_MONTH: u64 = 300_000;
const _: () = assert!(FIRST_MICRO_USD_PER_GB_MONTH <= PRICING.micro_usd_per_gb_month);

impl DiskPricing {
    /// The price agreed to, if it isn't today's.
    pub const fn at(micro_usd_per_gb_month: u64) -> Self {
        Self {
            micro_usd_per_gb_month,
            gb_bytes: GB,
        }
    }

    /// What `bytes` cost for a whole month.
    pub fn full_month_micro_usd(&self, bytes: u64) -> u64 {
        cost(
            u128::from(bytes) * u128::from(self.micro_usd_per_gb_month),
            1,
        )
    }
}

/// `priced` (bytes × seconds × price) in a month `month_secs` long, in micro-dollars, rounded up.
fn cost(priced: u128, month_secs: u64) -> u64 {
    let div = u128::from(GB) * u128::from(month_secs.max(1));
    u64::try_from(priced.div_ceil(div)).unwrap_or(u64::MAX)
}

/// `bytes` backed up for `[from, until)`, the figure its nightly copy was billed on, at the price
/// its owner agreed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BilledSpan {
    pub bytes: u64,
    pub micro_usd_per_gb_month: u64,
    pub from: u64,
    pub until: u64,
}

/// What `spans` cost in the month `[month_start, month_end)`, and with `rest`, what is expected of
/// the rest of it, on top.
pub fn estimate(
    spans: &[BilledSpan],
    rest: Option<BilledSpan>,
    (month_start, month_end): (u64, u64),
) -> DiskCost {
    let month_secs = month_end.saturating_sub(month_start);
    let priced = |s: &BilledSpan| {
        let until = s.until.min(month_end);
        let secs = until.saturating_sub(s.from.max(month_start));
        (u128::from(s.bytes) * u128::from(secs))
            .saturating_mul(u128::from(s.micro_usd_per_gb_month))
    };
    let so_far = spans
        .iter()
        .fold(0u128, |sum, s| sum.saturating_add(priced(s)));
    let rest = rest.as_ref().map_or(0, priced);
    DiskCost {
        so_far_micro_usd: cost(so_far, month_secs),
        month_micro_usd: cost(so_far.saturating_add(rest), month_secs),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskCost {
    /// This month until now, each copy at the price agreed to. Nothing before the first copy, nor
    /// for nights without one. **It can go down:** a copy found bad or gone isn't billed any more.
    pub so_far_micro_usd: u64,
    /// The whole month, if the disk stays as it is and is copied every night from now on.
    pub month_micro_usd: u64,
}

/// Why a copy wasn't made: these words and no others, as an error may name what isn't the owner's
/// to see. A reason a client doesn't know is [`Self::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskCopyFailure {
    NoRoom,
    TooBig,
    TooSlow,
    InUse,
    Unreadable,
    Unsent,
    /// Its guest hung after the move that a copy begins with.
    NoAnswer,
    /// Its guest took too long to say that its disk works, before that move or after it.
    SlowAnswer,
    #[serde(other)]
    Other,
}

impl DiskCopyFailure {
    /// The console has the same texts.
    pub fn text(self) -> &'static str {
        match self {
            Self::NoRoom => "the server had no room to copy it",
            Self::TooBig => "the disk holds more than can be copied",
            Self::TooSlow => "it couldn't be read in time",
            Self::InUse => "the disk was in use",
            Self::Unreadable => "the disk couldn't be read",
            Self::Unsent => "the copy couldn't be sent",
            Self::NoAnswer => "the app didn't answer after its disk was moved",
            Self::SlowAnswer => "the disk took too long to answer",
            Self::Other => "the server couldn't make the copy",
        }
    }
}

/// The last time a copy of the disk was tried. One that was called off, or found nothing to do,
/// is no try.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskAttempt {
    /// When it ended.
    pub at_unix: u64,
    /// `None`: it worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<DiskCopyFailure>,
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
    /// While on, the price agreed to; while off, today's, which turning them on must name.
    pub pricing: DiskPricing,
    /// [`KEPT_AFTER_OFF_DAYS`].
    pub kept_after_off_days: u64,
    /// While on; `None` before the first try, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<DiskAttempt>,
}

/// `POST /projects/{id}/backup/disk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDiskBackup {
    pub enabled: bool,
    /// To turn them on, also if they are: the price the owner was shown ([`DiskBackup::pricing`]).
    /// Another is refused, so nobody agrees to one they didn't see.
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
            let month = (0, days * DAY);
            let c = estimate(&[span(10, 0, days)], None, month);
            assert_eq!(c.so_far_micro_usd, 3_000_000);
        }
        assert_eq!(PRICING.full_month_micro_usd(10 * GB), 3_000_000);
        assert_eq!(PRICING.full_month_micro_usd(1), 1, "rounded up");
        assert_eq!(
            DiskPricing::at(1_000_000).full_month_micro_usd(GB),
            1_000_000
        );
        assert_eq!(cost(0, 0), 0);
        assert_eq!(cost(u128::MAX, 1), u64::MAX);
        assert_eq!(FIRST_MICRO_USD_PER_GB_MONTH, 300_000, "it never goes up");
    }

    fn span(gb: u64, from: u64, until: u64) -> BilledSpan {
        BilledSpan {
            bytes: gb * GB,
            micro_usd_per_gb_month: 300_000,
            from: from * DAY,
            until: until * DAY,
        }
    }

    /// Older servers send no attempt, and older clients read past one; a reason yet to come is
    /// still a reason.
    #[test]
    fn an_attempt_reads_across_versions() {
        let old = r#"{"offered":true,"enabled":true,"since_unix":1,"has_disk":true,
            "bytes_in_use":1,"full_month_micro_usd":1,"cost":null,
            "pricing":{"micro_usd_per_gb_month":1,"gb_bytes":1},"kept_after_off_days":30}"#;
        let mut d: DiskBackup = serde_json::from_str(old).unwrap();
        assert_eq!(d.last_attempt, None);
        assert!(!serde_json::to_string(&d).unwrap().contains("last_attempt"));
        d.last_attempt = Some(DiskAttempt {
            at_unix: 5,
            failed: Some(DiskCopyFailure::NoRoom),
        });
        let sent = serde_json::to_string(&d).unwrap();
        assert!(sent.contains(r#""failed":"no-room""#), "{sent}");
        assert_eq!(serde_json::from_str::<DiskBackup>(&sent).unwrap(), d);
        let new = sent.replace("no-room", "not-yet-thought-of");
        let read: DiskBackup = serde_json::from_str(&new).unwrap();
        let failed = read.last_attempt.unwrap().failed;
        assert_eq!(failed, Some(DiskCopyFailure::Other));
    }

    /// The console and other clients go by these words.
    #[test]
    fn how_the_guest_was_is_told_in_words_of_its_own() {
        use DiskCopyFailure::{NoAnswer, Other, SlowAnswer};
        for (why, word) in [
            (NoAnswer, r#""no-answer""#),
            (SlowAnswer, r#""slow-answer""#),
        ] {
            assert_eq!(serde_json::to_string(&why).unwrap(), word);
            assert_ne!(why.text(), Other.text());
        }
    }

    /// Only the part inside the month counts, each span at its own bytes and price; the rest of the
    /// month is a projection.
    #[test]
    fn the_estimate_averages_over_the_month() {
        let month = (100 * DAY, 130 * DAY);
        let mut spans = [span(30, 90, 101), span(60, 101, 103), span(9, 131, 140)];
        // (30 GB × 1 day + 60 GB × 2 days) / 30 days = 5 GB, then 10 GB for 27 days = 9 GB.
        let rest = Some(span(10, 103, 130));
        let c = estimate(&spans, rest, month);
        assert_eq!(c.so_far_micro_usd, 1_500_000);
        assert_eq!(c.month_micro_usd, 4_200_000);
        spans[1].micro_usd_per_gb_month = 600_000;
        let c = estimate(&spans, rest, month);
        assert_eq!(
            (c.so_far_micro_usd, c.month_micro_usd),
            (2_700_000, 5_400_000)
        );
        assert_eq!(estimate(&[], None, month), DiskCost::default());
    }
}
