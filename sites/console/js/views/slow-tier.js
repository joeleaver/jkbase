import { h } from "../dom.js";
import { fmtDecimalBytes, fmtUsd } from "../format.js";
import { state } from "../state.js";
import { usageBar } from "./usage.js";

// Slow storage tier card on the Storage tab: the same figures as `jkbase slow-tier`. Every dollar
// figure and the price come from the server (`state.slowTier`); bytes show in decimal units
// because the price is per TB = 10^12 bytes.
//
// Slow objects are NEVER public: there is no public-access control here, and none may be added.
// They are read only with SigV4 or a signed link of at most 1 hour.

function row(label, value, note) {
  return h("div", { style: "margin-bottom:12px" },
    h("div", { className: "section-desc" }, label),
    h("div", {}, value),
    note ? h("div", { style: "font-size:11px;color:var(--text-dim);margin-top:3px" }, note) : null
  );
}

function body(s) {
  var p = s.pricing, e = s.estimate, st = s.stored;
  var b = fmtDecimalBytes;
  // Unknown stored figures (`stored` null) may hide a bill: show what is known, not "nothing".
  var awaiting = st ? (st.awaiting_release_bytes || 0) : 0;
  var anything = !st || st.objects > 0 || awaiting > 0 || s.early_delete.bytes_in_force > 0 ||
    (e && e.total_micro_usd > 0);
  var parts = [];
  if (!s.enabled) {
    parts.push(h("div", { className: "domain-hint", style: "margin-bottom:12px" },
      "The slow tier is off for this project. It is enabled per project by the platform " +
      "operator: contact them to request a budget."));
    if (!anything) return parts;
    parts.push(h("div", { className: "section-desc", style: "margin-bottom:12px" },
      "Objects stored while it was on are still billed:"));
  }
  if (st) {
    var live = st.moved_bytes + st.pending_bytes;
    parts.push(row("Stored", b(live) + " (" + b(st.moved_bytes) + " moved, " +
      b(st.pending_bytes) + " not yet moved)"));
    parts.push(row("Files", st.objects + " (" + st.pending_objects + " not yet moved)",
      "Files not yet moved are on local disk until the mover runs; they are already billed as slow."));
    parts.push(h("div", { style: "margin-bottom:12px" },
      h("div", { className: "section-desc" },
        "Budget — " + b(st.owner_in_force_bytes) + " of " + b(st.owner_cap_bytes) + " in use account-wide"),
      usageBar(st.owner_in_force_bytes, st.owner_cap_bytes),
      h("div", { style: "font-size:11px;color:var(--text-dim);margin-top:3px" },
        b(s.budget_bytes) + " for this project. Uploads past the account's budget are refused.")
    ));
  } else {
    parts.push(row("Stored", "Unavailable", "The object store's figures could not be read."));
    parts.push(row("Budget", b(s.budget_bytes) + " for this project"));
  }
  if (s.read_cap_bytes_per_month > 0) {
    parts.push(h("div", { style: "margin-bottom:12px" },
      h("div", { className: "section-desc" },
        "Reads this month — " + b(s.read_bytes_month) + " of " + b(s.read_cap_bytes_per_month)),
      usageBar(s.read_bytes_month, s.read_cap_bytes_per_month)
    ));
  } else {
    parts.push(row("Reads this month", b(s.read_bytes_month), "Read cap is 0: slow reads are refused."));
  }
  parts.push(row("Early delete",
    b(s.early_delete.bytes_in_force) + " deleted before " + p.min_billed_days + " days, still billed",
    fmtUsd(s.early_delete.remaining_micro_usd) + " left to charge"));
  // `estimate` is null exactly when `stored` is: never show a total missing its storage.
  if (e) {
    parts.push(row("Estimated cost this month", fmtUsd(e.total_micro_usd),
      "Storage " + fmtUsd(e.storage_micro_usd) + " (today's level, kept all month) · early delete " +
      fmtUsd(e.early_delete_micro_usd) + " · reads " + fmtUsd(e.reads_micro_usd)));
  } else {
    parts.push(row("Estimated cost this month", "Unavailable",
      "It needs the stored figures; no partial total is shown."));
  }
  // The waiting window (decided 2026-12-21: bill both). No standard storage price exists in
  // code, so the bytes and the note only, never a `$` figure.
  if (awaiting > 0) {
    parts.push(row("Awaiting release", b(awaiting) + " of moved files still on local disk",
      "Also billed as standard storage until freed, after the next confirmed index backup " +
      "(usually nightly). Not in the estimate above."));
  }
  parts.push(h("div", { style: "font-size:11px;color:var(--text-dim);margin-top:4px" },
    "$" + p.stored_usd_per_tb_month + " per TB-month, $" + p.read_usd_per_tb + " per TB read, " +
    p.min_billed_days + "-day minimum per object (TB = 10^12 bytes). Slow objects are private: " +
    "no public access, and signed links last at most 1 hour. Upload with " +
    "x-amz-storage-class: STANDARD_IA."));
  return parts;
}

export function renderSlowTierPanel(project) {
  var s = state.slowTier;
  var content;
  if (state.slowTierError) {
    content = h("div", { className: "error-banner" }, state.slowTierError);
  } else if (!s || s.project_id !== project.id) {
    content = h("div", { className: "domain-hint" },
      state.slowTierLoading ? "Loading slow tier..." : "No slow-tier data.");
  } else {
    content = h("div", {}, body(s));
  }
  return h("div", { className: "card" },
    h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 6px" }, "Slow storage tier"),
      h("div", { className: "section-desc", style: "margin-bottom: 10px" },
        "Cheap storage for files you rarely read. Usually a fraction of a second slower to the first byte."),
      content
    )
  );
}
