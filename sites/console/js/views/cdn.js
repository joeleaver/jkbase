import { h } from "../dom.js";
import { fmtDecimalBytes, fmtUsd, formatDateTimeMs } from "../format.js";
import { state } from "../state.js";
import { usageBar } from "./usage.js";

// CDN card on the Storage tab: the same figures as `jkbase cdn`. Nothing here changes anything:
// the budget is the platform operator's to set.

var STATES = {
  off: "Off",
  setting_up: "Being set up",
  on: "On",
  over_budget: "Stopped: the month's budget is used up",
  stopped: "Stopped by the CDN provider: contact the platform operator",
  switching_off: "Being switched off"
};

function used(m) {
  return m.delivered_bytes + m.origin_bytes;
}

function line(m) {
  return m.month + ": " + fmtDecimalBytes(m.delivered_bytes) + " delivered, " +
    fmtDecimalBytes(m.origin_bytes) + " fetched from jkbase, about " + fmtUsd(m.cost_micro_usd);
}

function speed(p) {
  if (p.state !== "measured") {
    return "Speed: no fresh figures from the provider. That doesn't mean there is no traffic.";
  }
  return "Speed: " + fmtDecimalBytes(p.bytes_per_hour) + " an hour as of " + formatDateTimeMs(p.as_of_unix * 1000) +
    ". At that, the budget " + (p.ends_unix ? "ends " + formatDateTimeMs(p.ends_unix * 1000) : "lasts the month") + ".";
}

function warning(n) {
  var of = fmtDecimalBytes(n.used_bytes) + " of " + fmtDecimalBytes(n.budget_bytes);
  var age = n.figures_unix ? " Figures read " + formatDateTimeMs(n.figures_unix * 1000) + "." : "";
  return warningText(n, of) + age;
}

function warningText(n, of) {
  if (n.hours_left) {
    return n.month + ": at the latest speed the budget ends within " +
      (n.hours_left === 1 ? "an hour" : n.hours_left + " hours") + " (" + of + " used). Then files on the CDN stop being served.";
  }
  return n.percent >= 100
    ? n.month + ": the budget is used up (" + of + "). Files on the CDN are not served until it is raised or the month ends."
    : n.month + ": " + n.percent + "% of the budget is used (" + of + "). At 100% files on the CDN stop being served.";
}

export function renderCdnPanel(project) {
  var s = state.cdn;
  var content;
  if (state.cdnError) {
    content = [h("div", { className: "error-banner" }, state.cdnError)];
  } else if (!s || s.project_id !== project.id || (!s.offered && !s.budget_bytes)) {
    // Nothing to say on a server without a CDN.
    return null;
  } else {
    var now = s.this_month;
    content = [
      h("div", { style: "margin-bottom:12px" }, (STATES[s.state] || s.state) +
        // With an address, DNS may still lead to the CDN.
        (s.state === "setting_up" && !s.hostname ? "; files come from jkbase meanwhile" : "")),
      s.waiting_for ? h("div", { className: "domain-hint" }, s.waiting_for) : null
    ];
    // This month's warnings stand out; older ones are history.
    s.notices.filter(function(n) { return n.month === now.month; }).forEach(function(n) {
      content.push(h("div", { className: "error-banner" }, warning(n)));
    });
    content.push(s.budget_bytes > 0
      ? h("div", { style: "margin-bottom:12px" },
          h("div", { className: "section-desc" }, "Budget for " + now.month + ": " +
            fmtDecimalBytes(used(now)) + " of " + fmtDecimalBytes(s.budget_bytes) + " used"),
          usageBar(used(now), s.budget_bytes))
      : h("div", { className: "domain-hint" },
          "No CDN budget. The platform operator sets one: contact them to request it."));
    if (s.pace) content.push(h("div", { className: "section-desc" }, speed(s.pace)));
    [now].concat(s.earlier.slice(0, 12)).forEach(function(m) {
      content.push(h("div", { className: "section-desc" }, line(m)));
    });
    if (s.state !== "off") {
      content.push(h("div", { className: "domain-hint" },
        (s.usage_read_unix ? "Figures read " + formatDateTimeMs(s.usage_read_unix * 1000) + ". " : "No figures read yet. ") + s.late));
    }
  }
  return h("div", { className: "card" },
    h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 6px" }, "CDN"),
      h("div", { className: "section-desc", style: "margin-bottom: 10px" },
        "Serves this project's files from near the visitor."),
      content
    )
  );
}
