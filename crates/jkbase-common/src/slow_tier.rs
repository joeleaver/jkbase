//! The slow storage tier's customer-facing contract: its price, the cost arithmetic, and the
//! `GET /projects/{id}/slow-tier` summary the control API serves and the CLI and console show.
//!
//! **The price lives in [`PRICING`] and nowhere else.** The server computes every dollar figure
//! from it and sends the price itself alongside, so the CLI and console never carry a copy that
//! could drift. Decided 2026-12-18 (`docs/cold-storage-tier-design.md`): $12 per TB-month
//! stored, $10 per TB read, the provider's 30-day minimum per object passed through.
//!
//! **A TB is [`TB`] = 10^12 bytes (decimal), never 2^40.** Every byte → TB conversion here and
//! every decimal display ([`fmt_decimal_bytes`]) uses it; binary units would under-bill 9% and
//! show customers figures that don't match the price list.
//!
//! Money is integer micro-dollars on the wire and in the arithmetic (`u128` in between), so no
//! float rounding reaches a figure and a pinned test can compare exactly.

use serde::{Deserialize, Serialize};

/// One terabyte, decimal: what the price is per.
pub const TB: u64 = 1_000_000_000_000;

/// One US dollar in the unit every money field is in.
pub const MICRO_USD: u64 = 1_000_000;

const DAY: u64 = 86_400;

/// The slow tier's price list. Sent verbatim in every summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowPricing {
    /// Dollars per TB ([`TB`]) stored for a calendar month, prorated by the second.
    pub stored_usd_per_tb_month: u64,
    /// Dollars per TB fetched from the provider (whole sealed chunks, not bytes delivered).
    pub read_usd_per_tb: u64,
    /// Every slow object is billed at least this long from its write, deleted or not.
    pub min_billed_days: u64,
    /// Bytes per TB in the two prices above: always [`TB`]. Sent so a client never assumes 2^40.
    pub tb_bytes: u64,
}

/// THE price. Change it here and every estimate, CLI line and console panel follows.
pub const PRICING: SlowPricing = SlowPricing {
    stored_usd_per_tb_month: 12,
    read_usd_per_tb: 10,
    min_billed_days: 30,
    tb_bytes: TB,
};

/// The 30-day minimum in seconds: how long an early-deleted object keeps counting against the
/// owner's slow cap and bill (the control store's ledger expires rows on it).
pub const MIN_BILLED_SECS: u64 = PRICING.min_billed_days * DAY;

/// `n / div`, rounded up: a fraction of a micro-dollar is charged, never dropped, so an
/// estimate errs against the tenant like the meters do.
fn ceil_div(n: u128, div: u128) -> u64 {
    if div == 0 {
        return 0;
    }
    u64::try_from(n.div_ceil(div)).unwrap_or(u64::MAX)
}

/// The storage charge for `byte_secs` (bytes × seconds held) in a month `month_secs` long.
pub fn storage_micro_usd(byte_secs: u128, month_secs: u64) -> u64 {
    let per_tb_month = u128::from(PRICING.stored_usd_per_tb_month) * u128::from(MICRO_USD);
    ceil_div(
        byte_secs.saturating_mul(per_tb_month),
        u128::from(TB) * u128::from(month_secs),
    )
}

/// The read charge for `bytes` fetched from the provider.
pub fn read_micro_usd(bytes: u64) -> u64 {
    let per_tb = u128::from(PRICING.read_usd_per_tb) * u128::from(MICRO_USD);
    ceil_div(u128::from(bytes) * per_tb, u128::from(TB))
}

/// One early-delete ledger row, as the estimate needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EarlyDeleteRow {
    pub bytes: u64,
    /// The (latest) write of the merged objects: billing starts here.
    pub written_at: u64,
    /// `written_at` + [`MIN_BILLED_SECS`]: billing stops here, deleted or not.
    pub expires_at: u64,
}

/// What a project's estimate is made of.
#[derive(Debug, Clone, Copy)]
pub struct EstimateInputs<'a> {
    /// Live slow bytes now, moved and not yet moved; `None` when the object-store figures are
    /// unavailable. There is then no estimate at all: a total without its storage reads low.
    pub live_bytes: Option<u64>,
    /// Provider bytes fetched this month.
    pub read_bytes: u64,
    /// The project's early-delete ledger rows (expired ones are fine: they add nothing).
    pub early_deletes: &'a [EarlyDeleteRow],
    pub now: u64,
    /// The UTC calendar month containing `now`: `[month_start, month_end)`.
    pub month_start: u64,
    pub month_end: u64,
}

/// The month's estimated bill, in micro-dollars.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowCostEstimate {
    /// Live slow bytes held for the whole month at today's level (a projection: what is stored
    /// now, kept to the month's end).
    pub storage_micro_usd: u64,
    /// Early-deleted objects for the part of their 30-day minimum inside this month (their
    /// stored time before the delete included, since they are no longer live).
    pub early_delete_micro_usd: u64,
    /// Reads so far this month (actual, not projected).
    pub reads_micro_usd: u64,
    pub total_micro_usd: u64,
}

/// The project's early-delete ledger now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowEarlyDelete {
    /// Early-deleted bytes whose minimum hasn't run out: still counted against the owner's cap.
    pub bytes_in_force: u64,
    /// What those bytes will still be charged from now until each one's minimum runs out, at
    /// this month's length (rows spanning into next month are priced at it too).
    pub remaining_micro_usd: u64,
}

/// `[a0, a1) ∩ [b0, b1)` in seconds.
fn overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> u64 {
    a1.min(b1).saturating_sub(a0.max(b0))
}

/// The month's estimate (`None` without the live bytes: never a partial total) and the
/// ledger's remaining charge (the ledger alone decides it, so it is always known).
pub fn estimate(i: &EstimateInputs<'_>) -> (Option<SlowCostEstimate>, SlowEarlyDelete) {
    let month_secs = i.month_end.saturating_sub(i.month_start);
    let mut month_byte_secs = 0u128;
    let mut remaining_byte_secs = 0u128;
    let mut in_force = 0u64;
    for r in i.early_deletes {
        let b = u128::from(r.bytes);
        let inside = overlap(r.written_at, r.expires_at, i.month_start, i.month_end);
        month_byte_secs = month_byte_secs.saturating_add(b * u128::from(inside));
        if r.expires_at > i.now {
            in_force = in_force.saturating_add(r.bytes);
            remaining_byte_secs =
                remaining_byte_secs.saturating_add(b * u128::from(r.expires_at - i.now));
        }
    }
    let early = storage_micro_usd(month_byte_secs, month_secs);
    let reads = read_micro_usd(i.read_bytes);
    let estimate = i.live_bytes.map(|live| {
        let storage = storage_micro_usd(u128::from(live) * u128::from(month_secs), month_secs);
        SlowCostEstimate {
            storage_micro_usd: storage,
            early_delete_micro_usd: early,
            reads_micro_usd: reads,
            total_micro_usd: storage.saturating_add(early).saturating_add(reads),
        }
    });
    (
        estimate,
        SlowEarlyDelete {
            bytes_in_force: in_force,
            remaining_micro_usd: storage_micro_usd(remaining_byte_secs, month_secs),
        },
    )
}

/// Slow bytes stored now, from this host's object-store service.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowStored {
    /// Live slow objects' bytes at the provider.
    pub moved_bytes: u64,
    /// Live slow objects' bytes still on local disk, waiting for the mover: already billed and
    /// budgeted as slow.
    pub pending_bytes: u64,
    /// Live slow objects, moved or not.
    pub objects: u64,
    /// Of `objects`, those not yet moved.
    pub pending_objects: u64,
    /// The waiting window: moved objects' local copies, still on this host's disk until every
    /// remote copy reads back whole and the next confirmed index backup (nightly) covers the move. Billed BOTH ways meanwhile (Joe, 2026-12-21):
    /// as slow, inside `moved_bytes`, and as standard storage, since the disk really is used. Not
    /// in `estimate`, which is the slow bill only. Absent (0) from servers that predate it.
    #[serde(default)]
    pub awaiting_release_bytes: u64,
    /// The owner's slow bytes in force across all its projects (live plus early-delete tail):
    /// what a slow upload is refused against.
    pub owner_in_force_bytes: u64,
    /// The owner's slow cap: the sum of its live projects' budgets.
    pub owner_cap_bytes: u64,
}

/// `GET /projects/{id}/slow-tier`: one project's slow tier, for its owner or the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowTierSummary {
    pub project_id: String,
    /// The tier is on for this project: the operator granted it a budget.
    pub enabled: bool,
    /// The project's `slow_storage_bytes_max`; `0` = off (admin-enabled only).
    pub budget_bytes: u64,
    /// The project's `slow_read_bytes_per_month`; `0` = no slow reads.
    pub read_cap_bytes_per_month: u64,
    /// Provider bytes fetched this month (what the read cap counts).
    pub read_bytes_month: u64,
    /// `null` when the object-store figures are unavailable (no service in this process, or it
    /// failed to answer): unknown, never zeros.
    #[serde(default)]
    pub stored: Option<SlowStored>,
    pub early_delete: SlowEarlyDelete,
    /// `null` exactly when `stored` is: the estimate needs the live bytes, and a total missing
    /// its storage would read low.
    #[serde(default)]
    pub estimate: Option<SlowCostEstimate>,
    pub pricing: SlowPricing,
    /// The UTC month the figures are for: `[month_start, month_end)`, unix seconds.
    pub month_start: u64,
    pub month_end: u64,
}

/// Bytes in decimal units (kB, MB, GB, TB = 10^3..10^12), the units the price is in.
pub fn fmt_decimal_bytes(b: u64) -> String {
    const U: [(u64, &str); 4] = [
        (TB, "TB"),
        (1_000_000_000, "GB"),
        (1_000_000, "MB"),
        (1_000, "kB"),
    ];
    for (size, unit) in U {
        if b >= size {
            return format!("{:.2} {unit}", b as f64 / size as f64);
        }
    }
    format!("{b} B")
}

/// Micro-dollars as dollars and cents, rounded up; a charge under a cent shows as `<$0.01`,
/// never `$0.00`.
pub fn fmt_usd(micro: u64) -> String {
    if micro > 0 && micro < MICRO_USD / 100 {
        return "<$0.01".into();
    }
    let cents = micro.div_ceil(MICRO_USD / 100);
    format!("${}.{:02}", cents / 100, cents % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The price list and the unit are pinned: a TB is 10^12 bytes, and a TB-month costs $12
    /// and a TB read $10 exactly. A 2^40 TB (or a changed price) fails here first.
    #[test]
    fn a_tb_is_decimal_and_the_price_is_pinned() {
        assert_eq!(TB, 10u64.pow(12));
        assert_ne!(TB, 1u64 << 40);
        assert_eq!(PRICING.tb_bytes, TB);
        assert_eq!(PRICING.stored_usd_per_tb_month, 12);
        assert_eq!(PRICING.read_usd_per_tb, 10);
        assert_eq!(MIN_BILLED_SECS, 30 * 86_400);
        let month = 31 * DAY;
        assert_eq!(
            storage_micro_usd(u128::from(TB) * u128::from(month), month),
            12 * MICRO_USD
        );
        assert_eq!(read_micro_usd(TB), 10 * MICRO_USD);
        // 2^40 bytes is 1.0995 TB: charged as more than one TB, not as one.
        assert_eq!(read_micro_usd(1 << 40), 10_995_117);
        assert_eq!(fmt_decimal_bytes(TB), "1.00 TB");
        assert_eq!(fmt_decimal_bytes(1 << 40), "1.10 TB");
        assert_eq!(fmt_decimal_bytes(1_500_000_000), "1.50 GB");
        assert_eq!(fmt_decimal_bytes(999), "999 B");
    }

    #[test]
    fn fractions_round_up_and_cents_show_honestly() {
        assert_eq!(read_micro_usd(0), 0);
        assert_eq!(read_micro_usd(1), 1, "one byte is charged, not dropped");
        assert_eq!(fmt_usd(0), "$0.00");
        assert_eq!(fmt_usd(1), "<$0.01");
        assert_eq!(fmt_usd(12 * MICRO_USD), "$12.00");
        assert_eq!(fmt_usd(1_234_567), "$1.24");
        assert_eq!(storage_micro_usd(5, 0), 0, "an empty month charges nothing");
    }

    /// Live bytes are projected for the whole month; an early-deleted object is charged for its
    /// minimum's overlap with this month, and its remainder from now is what's left to charge.
    #[test]
    fn the_estimate_splits_live_early_deleted_and_reads() {
        let month_start = 1_000 * DAY;
        let month_end = month_start + 30 * DAY;
        // 1 TB written 10 days before the month, deleted: 20 days of its minimum fall inside.
        let before = EarlyDeleteRow {
            bytes: TB,
            written_at: month_start - 10 * DAY,
            expires_at: month_start + 20 * DAY,
        };
        // Expired last month: nothing.
        let gone = EarlyDeleteRow {
            bytes: TB,
            written_at: month_start - 40 * DAY,
            expires_at: month_start - 10 * DAY,
        };
        let rows = [before, gone];
        let (e, l) = estimate(&EstimateInputs {
            live_bytes: Some(2 * TB),
            read_bytes: TB / 2,
            early_deletes: &rows,
            now: month_start + 5 * DAY,
            month_start,
            month_end,
        });
        let e = e.expect("live bytes known");
        assert_eq!(e.storage_micro_usd, 24 * MICRO_USD);
        assert_eq!(
            e.early_delete_micro_usd,
            8 * MICRO_USD,
            "20 of 30 days of $12"
        );
        assert_eq!(e.reads_micro_usd, 5 * MICRO_USD);
        assert_eq!(e.total_micro_usd, 37 * MICRO_USD);
        assert_eq!(l.bytes_in_force, TB);
        assert_eq!(
            l.remaining_micro_usd,
            6 * MICRO_USD,
            "15 days left of $12/30 days"
        );
    }

    #[test]
    fn an_empty_project_costs_nothing() {
        let (e, l) = estimate(&EstimateInputs {
            live_bytes: Some(0),
            read_bytes: 0,
            early_deletes: &[],
            now: 10,
            month_start: 0,
            month_end: 30 * DAY,
        });
        assert_eq!(e, Some(SlowCostEstimate::default()));
        assert_eq!(l, SlowEarlyDelete::default());
    }

    /// A summary from a server that predates the waiting window still parses, as 0 awaiting.
    #[test]
    fn stored_without_awaiting_release_parses_as_zero() {
        let st: SlowStored = serde_json::from_str(
            r#"{"moved_bytes":1,"pending_bytes":2,"objects":3,"pending_objects":1,
                "owner_in_force_bytes":3,"owner_cap_bytes":9}"#,
        )
        .unwrap();
        assert_eq!(st.awaiting_release_bytes, 0);
        assert_eq!(st.moved_bytes, 1);
    }

    /// Unknown live bytes: no estimate (not one with $0 storage), while the ledger figures, which
    /// don't depend on them, are still given.
    #[test]
    fn unknown_live_bytes_give_no_estimate_but_keep_the_ledger() {
        let month_start = 1_000 * DAY;
        let rows = [EarlyDeleteRow {
            bytes: TB,
            written_at: month_start,
            expires_at: month_start + 30 * DAY,
        }];
        let (e, l) = estimate(&EstimateInputs {
            live_bytes: None,
            read_bytes: TB,
            early_deletes: &rows,
            now: month_start + 15 * DAY,
            month_start,
            month_end: month_start + 30 * DAY,
        });
        assert_eq!(e, None);
        assert_eq!(l.bytes_in_force, TB);
        assert_eq!(l.remaining_micro_usd, 6 * MICRO_USD);
    }
}
