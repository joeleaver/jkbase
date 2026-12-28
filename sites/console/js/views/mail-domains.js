import { h } from "../dom.js";
import {
  addDomain, checkDomain, loadDomains, removeDomain, rotateDomain,
} from "../mail-api.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { dnsField } from "./domains.js";
import { asking, badge, busy, button, card, choice, form, part, said } from "./mail-common.js";

// Mail domains and the DNS records each needs. Whether a record is there is known only after
// "Check records"; the MX and DMARC records are never looked up.

var RESULTS = { ok: ["found", "active"], missing: ["not found", "pending"], lookup_failed: ["couldn't look", "pending"] };

function record(r, checks) {
  var found = checks && RESULTS[checks[r.type + " " + r.name]];
  return h("div", { className: "mail-record" },
    h("div", { className: "mail-row" },
      badge(r.type),
      h("span", { className: "domain-hint mail-inline" },
        (r.required ? "Needed: " : "Optional: ") + r.purpose),
      found ? badge(found[0], found[1]) : null
    ),
    dnsField("Name", r.name, true),
    dnsField("Value", r.value, true)
  );
}

function domain(project, d) {
  var m = state.mail;
  var shown = m.records[d.domain] != null ? m.records[d.domain] : d.status === "pending";
  var mx = d.records.some(function(r) { return r.type === "MX"; });
  return h("div", { className: "domain-item" },
    h("div", { className: "domain-head" },
      h("span", { className: "domain-host plain mail-wrap" }, d.domain),
      badge(d.status, d.status === "verified" ? "active" : "pending")
    ),
    d.status === "inactive"
      ? h("div", { className: "domain-hint" }, "It isn't an active custom domain of this project any more.")
      : null,
    d.dkim && d.dkim.pending
      ? h("div", { className: "domain-hint" }, "A new signing key waits for DNS to show it.")
      : null,
    h("div", { className: "mail-row" },
      button(shown ? "Hide records" : "Show DNS records", function() {
        m.records[d.domain] = !shown;
        render();
      }),
      button("Check records", function() { checkDomain(project.id, d.domain); },
        { key: "check " + d.domain }),
      d.status === "verified"
        ? asking("rotate " + d.domain, "New signing key",
            "Make a new signing key? The old one keeps working for a week after the new one takes over.",
            "Make it", function() { rotateDomain(project.id, d.domain); })
        : null,
      asking("remove " + d.domain, "Remove",
        "Remove " + d.domain + " from mail? Its signing keys are destroyed, its mailboxes get no " +
        "more mail there, and adding it again needs new DNS records.",
        "Remove", function() { removeDomain(project.id, d.domain); })
    ),
    shown ? [
      mx ? h("div", { className: "mail-warn" },
        "Change the MX record last. Until the mailboxes exist, moving it bounces your mail.") : null,
      d.records.map(function(r) { return record(r, m.checks[d.domain]); }),
    ] : null
  );
}

function addForm(project, domains) {
  var have = domains.map(function(d) { return d.domain; });
  var free = state.domains.filter(function(d) {
    return d.kind === "custom" && d.status === "active" && have.indexOf(d.host) < 0;
  }).map(function(d) { return d.host; });
  if (!free.length) {
    return h("div", { className: "domain-hint" },
      "To add a mail domain, first add and verify it on the Domains tab.");
  }
  return form(function() { addDomain(project.id, state.mail.drafts.domain); },
    choice("domain", "Domain to add", free),
    h("button", { type: "submit", className: "btn btn-primary btn-sm", disabled: busy() }, "Add for mail"));
}

export function renderMailDomains(project) {
  return card("Domains", "The domains your mail is sent from and received at.",
    said("domains"),
    part(state.mail.domains, function() { loadDomains(project.id); render(); }, function(domains) {
      domains = domains || [];
      return [
        domains.length
          ? domains.map(function(d) { return domain(project, d); })
          : h("div", { className: "domain-hint" }, "No mail domain yet."),
        addForm(project, domains),
      ];
    })
  );
}
