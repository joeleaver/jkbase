import { h } from "../dom.js";
import { fmtBytes } from "../format.js";
import { state } from "../state.js";

// --- Feature content router ---

export function usageBar(used, cap) {
  var pct = cap > 0 ? Math.min(100, (used / cap) * 100) : 0;
  var color = pct >= 100 ? "#d9534f" : (pct >= 80 ? "#e0a800" : "#4737be");
  return h("div", { style: "background:var(--border-hover);border-radius:4px;height:8px;overflow:hidden;margin-top:4px" },
    h("div", { style: "width:" + pct.toFixed(1) + "%;height:100%;background:" + color }));
}

export function renderUsageView(project) {
  var u = state.usage, q = state.quota;
  var body;
  if (state.usageLoading && !u) {
    body = h("div", { className: "domain-hint" }, "Loading usage...");
  } else if (!u || !q) {
    body = h("div", { className: "domain-hint" }, "No usage data yet.");
  } else {
    var storageMax = q.storage_bytes_max || 0;
    // What the quota checks count (disks at full size); older servers lack it → billed figure.
    var storageUsed = u.storage_reserved_bytes != null ? u.storage_reserved_bytes : (u.storage_bytes || 0);
    var bwMax = q.bandwidth_bytes_per_month || 0;
    // What the cap is held against; older servers lack it.
    var bw = u.bandwidth_bytes != null ? u.bandwidth_bytes : (u.rx_bytes || 0) + (u.tx_bytes || 0) + (u.mail_bytes || 0);
    body = h("div", {},
      q.bandwidth_blocked ? h("div", { className: "error-banner" },
        "Project is BLOCKED — " + (q.blocked_reason || "over quota") +
        ". It will resume when the month resets or the cap is raised.") : null,
      h("div", { style: "margin-bottom:14px" },
        h("div", { className: "section-desc" }, "CPU (month-to-date)"),
        h("div", {}, (u.cpu_seconds || 0).toFixed(1) + " cpu-seconds")
      ),
      h("div", { style: "margin-bottom:14px" },
        h("div", { className: "section-desc" },
          "Bandwidth (month-to-date) — " + fmtBytes(bw) + " of " + fmtBytes(bwMax)),
        usageBar(bw, bwMax),
        h("div", { style: "font-size:11px;color:#888;margin-top:3px" },
          "rx " + fmtBytes(u.rx_bytes) + " · tx " + fmtBytes(u.tx_bytes) +
          (u.mail_bytes ? " · mail " + fmtBytes(u.mail_bytes) : "") +
          " · a dedicated database's traffic included"),
        // Older servers lack it.
        u.storage_download_bytes != null ? h("div", { style: "font-size:11px;color:#888;margin-top:3px" },
          "Storage downloads: " + fmtBytes(u.storage_download_bytes) +
          " · shown only, not counted towards the bandwidth limit yet") : null
      ),
      h("div", {},
        h("div", { className: "section-desc" },
          "Storage — " + fmtBytes(storageUsed) + " of " + fmtBytes(storageMax)),
        usageBar(storageUsed, storageMax),
        h("div", { style: "font-size:11px;color:#888;margin-top:3px" },
          "Data disks count at their full size toward the cap · " +
          fmtBytes(u.storage_bytes) + " actually in use (billed)")
      ),
      h("div", { style: "font-size:11px;color:#888;margin-top:12px" },
        "Limits: " + (q.overridden ? "per-project override" : "platform default") +
        ". Set with: jkbase quota --set-storage-gib / --set-bandwidth-gib")
    );
  }
  return h("div", { className: "feature-content-inner" },
    state.error ? h("div", { className: "error-banner" }, state.error) : null,
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 6px" }, "Usage & quotas"),
        h("div", { className: "section-desc", style: "margin-bottom: 10px" },
          "Metered host-side. Bandwidth and storage are capped; exceeding the monthly bandwidth cap hibernates the project, with its database, until the month resets or the cap is raised."),
        body
      )
    )
  );
}
