//! `jkbase slow-tier`: the project's slow storage tier — what is stored (and what the mover
//! hasn't moved yet), the budget, reads against the cap, the month's estimated cost, and moved
//! files' local copies still awaiting release (billed as standard storage too until freed).
//!
//! Every dollar figure and the price itself come from the server (`GET /projects/{id}/slow-tier`),
//! which prices from the one list in `jkbase_common::slow_tier`; this only formats. Bytes show in
//! decimal units because the price is per TB = 10^12 bytes.

use jkbase_common::slow_tier::{SlowTierSummary, fmt_decimal_bytes as b, fmt_usd as usd};

use super::resolve_project_id;

pub(super) async fn run_slow_tier(project: Option<String>, api: String) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let resp = client
        .get(format!("{api}/projects/{project_id}/slow-tier"))
        .send()
        .await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!(
            "project '{project_id}' not found (or the server predates the slow tier: \
             `jkbase upgrade` won't help, the server must be updated)"
        );
    }
    if !resp.status().is_success() {
        anyhow::bail!("failed to fetch the slow tier ({})", resp.status());
    }
    let s: SlowTierSummary = resp.json().await?;
    for line in render(&s) {
        println!("{line}");
    }
    Ok(())
}

/// The lines `jkbase slow-tier` prints. Pure, so the tests pin the wording.
pub(super) fn render(s: &SlowTierSummary) -> Vec<String> {
    let mut out = Vec::new();
    let p = &s.pricing;
    // Unknown stored figures may hide a bill: show what is known rather than "nothing".
    let anything = s
        .stored
        .is_none_or(|st| st.objects > 0 || st.awaiting_release_bytes > 0)
        || s.early_delete.bytes_in_force > 0
        || s.estimate.is_some_and(|e| e.total_micro_usd > 0);
    if !s.enabled {
        out.push(format!("Slow storage tier for '{}': off.", s.project_id));
        out.push(
            "  The slow tier is enabled per project by the platform operator. Contact them to \
             request a budget."
                .into(),
        );
        if !anything {
            return out;
        }
        out.push("  Objects stored while it was on are still billed:".into());
    } else {
        out.push(format!(
            "Slow storage tier for '{}' (this month, estimated):",
            s.project_id
        ));
    }
    match s.stored {
        Some(st) => {
            out.push(format!(
                "  Stored:       {} ({} moved, {} not yet moved)",
                b(st.moved_bytes.saturating_add(st.pending_bytes)),
                b(st.moved_bytes),
                b(st.pending_bytes)
            ));
            out.push(format!(
                "  Files:        {} ({} not yet moved; they are on local disk until the mover runs)",
                st.objects, st.pending_objects
            ));
            out.push(format!(
                "  Budget:       {} for this project; account-wide {} of {} in use",
                b(s.budget_bytes),
                b(st.owner_in_force_bytes),
                b(st.owner_cap_bytes)
            ));
        }
        None => {
            out.push(
                "  Stored:       unavailable (the object store's figures could not be read)".into(),
            );
            out.push(format!(
                "  Budget:       {} for this project",
                b(s.budget_bytes)
            ));
        }
    }
    out.push(if s.read_cap_bytes_per_month == 0 {
        format!(
            "  Reads:        {} this month (read cap is 0: slow reads are refused)",
            b(s.read_bytes_month)
        )
    } else {
        format!(
            "  Reads:        {} of {} this month",
            b(s.read_bytes_month),
            b(s.read_cap_bytes_per_month)
        )
    });
    out.push(format!(
        "  Early delete: {} deleted before {} days, still billed ({} left to charge)",
        b(s.early_delete.bytes_in_force),
        p.min_billed_days,
        usd(s.early_delete.remaining_micro_usd)
    ));
    out.push(match &s.estimate {
        Some(e) => format!(
            "  Est. cost:    {} this month (storage {}, early delete {}, reads {})",
            usd(e.total_micro_usd),
            usd(e.storage_micro_usd),
            usd(e.early_delete_micro_usd),
            usd(e.reads_micro_usd)
        ),
        None => {
            "  Est. cost:    unavailable (it needs the stored figures; no partial total is shown)"
                .into()
        }
    });
    // The waiting window (decided 2026-12-21: bill both): moved files' local copies are on our
    // disk until the next confirmed index backup frees them, so they are standard storage too.
    // No standard price exists in code to put a figure on it: bytes and the note, no `$`.
    if let Some(st) = s.stored.filter(|st| st.awaiting_release_bytes > 0) {
        out.push(format!(
            "  Awaiting release: {} of moved files still on local disk, also billed as standard \
             storage until freed (after the next confirmed index backup, usually nightly); not in \
             the estimate above",
            b(st.awaiting_release_bytes)
        ));
    }
    out.push(format!(
        "  Price:        ${} per TB-month, ${} per TB read, {}-day minimum per object (TB = {} bytes)",
        p.stored_usd_per_tb_month, p.read_usd_per_tb, p.min_billed_days, p.tb_bytes
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::slow_tier::{PRICING, SlowCostEstimate, SlowEarlyDelete, SlowStored, TB};

    fn summary() -> SlowTierSummary {
        SlowTierSummary {
            project_id: "app".into(),
            enabled: true,
            budget_bytes: 5 * TB,
            read_cap_bytes_per_month: TB,
            read_bytes_month: TB / 4,
            stored: Some(SlowStored {
                moved_bytes: 3 * TB,
                pending_bytes: 2_000_000_000,
                objects: 7,
                pending_objects: 2,
                awaiting_release_bytes: 0,
                owner_in_force_bytes: 3 * TB,
                owner_cap_bytes: 5 * TB,
            }),
            early_delete: SlowEarlyDelete {
                bytes_in_force: 500,
                remaining_micro_usd: 1,
            },
            estimate: Some(SlowCostEstimate {
                storage_micro_usd: 36_024_000,
                early_delete_micro_usd: 1,
                reads_micro_usd: 2_500_000,
                total_micro_usd: 38_524_001,
            }),
            pricing: PRICING,
            month_start: 0,
            month_end: 0,
        }
    }

    #[test]
    fn an_enabled_project_shows_stored_unmoved_budget_reads_and_cost() {
        let out = render(&summary()).join("\n");
        assert!(
            out.contains("Stored:       3.00 TB (3.00 TB moved, 2.00 GB not yet moved)"),
            "{out}"
        );
        assert!(out.contains("Files:        7 (2 not yet moved"), "{out}");
        assert!(
            out.contains("5.00 TB for this project; account-wide 3.00 TB of 5.00 TB"),
            "{out}"
        );
        assert!(
            out.contains("Reads:        250.00 GB of 1.00 TB this month"),
            "{out}"
        );
        assert!(
            out.contains("500 B deleted before 30 days, still billed (<$0.01 left"),
            "{out}"
        );
        assert!(
            out.contains(
                "Est. cost:    $38.53 this month (storage $36.03, early delete <$0.01, reads $2.50)"
            ),
            "{out}"
        );
        assert!(out.contains("$12 per TB-month, $10 per TB read, 30-day minimum per object (TB = 1000000000000 bytes)"), "{out}");
        assert!(!out.contains("operator"), "{out}");
        assert!(!out.contains("Awaiting release"), "nothing waits: {out}");
    }

    /// The waiting window gets its own line after the estimate: the bytes, that they are also
    /// billed as standard storage until the nightly backup frees them, and no price for that.
    #[test]
    fn awaiting_release_bytes_show_as_also_billed_as_standard() {
        let mut s = summary();
        if let Some(st) = s.stored.as_mut() {
            st.awaiting_release_bytes = 4_000_000_000;
        }
        let out = render(&s);
        let est = out.iter().position(|l| l.contains("Est. cost:")).unwrap();
        let line = &out[est + 1];
        assert!(
            line.starts_with("  Awaiting release: 4.00 GB of moved files still on local disk"),
            "{line}"
        );
        assert!(
            line.contains("also billed as standard storage until freed"),
            "{line}"
        );
        assert!(line.contains("usually nightly"), "{line}");
        assert!(!line.contains('$'), "no standard price is invented: {line}");
        assert!(
            out[est].contains("$38.53"),
            "the slow estimate is unchanged: {}",
            out[est]
        );
    }

    /// Budget 0: the tier is admin-enabled, so the user is told whom to ask, and nothing else
    /// when nothing is billed.
    #[test]
    fn a_zero_budget_says_to_contact_the_operator() {
        let mut s = summary();
        s.enabled = false;
        s.budget_bytes = 0;
        s.stored = Some(SlowStored::default());
        s.early_delete = SlowEarlyDelete::default();
        s.estimate = Some(SlowCostEstimate::default());
        s.read_bytes_month = 0;
        let out = render(&s);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[0].ends_with("off."));
        assert!(out[1].contains("platform operator") && out[1].contains("Contact them"));
    }

    /// Off with every slow file gone but local copies still awaiting release: those are still
    /// on standard storage, so it doesn't stop at "off".
    #[test]
    fn an_off_project_with_only_awaiting_bytes_still_shows_them() {
        let mut s = summary();
        s.enabled = false;
        s.budget_bytes = 0;
        s.stored = Some(SlowStored {
            awaiting_release_bytes: 1_000,
            ..SlowStored::default()
        });
        s.early_delete = SlowEarlyDelete::default();
        s.estimate = Some(SlowCostEstimate::default());
        let out = render(&s).join("\n");
        assert!(out.contains("Contact them"), "{out}");
        assert!(out.contains("Awaiting release: 1.00 kB"), "{out}");
    }

    /// Turned off with objects still billed: the note, then the figures.
    #[test]
    fn a_zero_budget_with_leftovers_still_shows_the_bill() {
        let mut s = summary();
        s.enabled = false;
        s.budget_bytes = 0;
        s.read_cap_bytes_per_month = 0;
        let out = render(&s).join("\n");
        assert!(out.contains("Contact them"), "{out}");
        assert!(out.contains("still billed:"), "{out}");
        assert!(
            out.contains("read cap is 0: slow reads are refused"),
            "{out}"
        );
        assert!(out.contains("Est. cost:    $38.53"), "{out}");
    }

    /// No object-store figures: stored and cost both say unavailable, never a total or a `$`
    /// figure for the month; the ledger, known on its own, still shows.
    #[test]
    fn unavailable_stored_figures_show_no_estimate() {
        let mut s = summary();
        s.stored = None;
        s.estimate = None;
        let out = render(&s).join("\n");
        assert!(out.contains("Stored:       unavailable"), "{out}");
        assert!(!out.contains("Files:"), "{out}");
        assert!(out.contains("Est. cost:    unavailable"), "{out}");
        assert!(!out.contains("$38") && !out.contains("$0.00"), "{out}");
        assert!(out.contains("(<$0.01 left to charge)"), "{out}");
    }

    /// Off, and the figures unavailable: it may still be billing, so it doesn't stop at "off".
    #[test]
    fn an_off_project_with_unknown_figures_still_says_unavailable() {
        let mut s = summary();
        s.enabled = false;
        s.budget_bytes = 0;
        s.stored = None;
        s.estimate = None;
        s.early_delete = SlowEarlyDelete::default();
        let out = render(&s).join("\n");
        assert!(out.contains("Contact them"), "{out}");
        assert!(out.contains("Est. cost:    unavailable"), "{out}");
    }
}
