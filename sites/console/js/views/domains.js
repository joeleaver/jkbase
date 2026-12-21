import { h } from "../dom.js";
import { addDomain, removeDomain, verifyDomain } from "../domains-api.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Domains
export function dnsField(label, value, copyable) {
  return h("div", { className: "dns-field" },
    h("div", { className: "dns-field-label" }, label),
    h("div", { className: "dns-field-value" }, value),
    copyable
      ? h("button", {
          className: "copy-btn",
          type: "button",
          onClick: function() { navigator.clipboard.writeText(value); },
        }, "Copy")
      : null
  );
}

export function renderDomainItem(project, d) {
  var isCustom = d.kind === "custom";
  var isWildcard = d.kind === "wildcard";
  var href = isCustom ? "https://" + d.host : "https://" + d.host + ".jkbase.app";
  var label = (isCustom || isWildcard) ? d.host : d.host + ".jkbase.app";
  var busy = state.domainBusy === d.host;

  var tlsChip = null;
  if (d.tls === "active") {
    tlsChip = h("span", { className: "badge badge-active" }, "HTTPS");
  } else if (d.tls === "provisioning") {
    tlsChip = h("span", { className: "badge badge-pending" }, "HTTPS provisioning");
  } else if (d.tls === "failed" || d.tls === "renewal-failed") {
    tlsChip = h("span", { className: "badge badge-pending" },
      d.tls === "failed" ? "HTTPS failed" : "HTTPS renewal failed");
  }

  var head = h("div", { className: "domain-head" },
    // A wildcard names no single host, so there's nothing to link to.
    isWildcard
      ? h("span", { className: "domain-host plain" }, label)
      : h("a", { className: "domain-host", href: href, target: "_blank", rel: "noopener" }, label),
    h("span", { className: "badge" }, d.kind),
    d.status === "active"
      ? h("span", { className: "badge badge-active" }, "active")
      : h("span", { className: "badge badge-pending" }, d.verification ? "pending verification" : "pending"),
    tlsChip,
    d.site ? h("span", { className: "domain-site" }, "site ", h("code", null, d.site)) : null,
    h("span", { className: "domain-spacer" }),
    h("div", { className: "domain-actions" },
      h("button", {
        className: "btn btn-ghost btn-sm btn-danger-text",
        disabled: busy ? "disabled" : null,
        onClick: function() { removeDomain(project.id, d.host); },
      }, "Remove")
    )
  );

  var challenge = null;
  if (d.status === "pending" && d.verification) {
    var err = state.domainError && state.domainError.host === d.host
      ? h("span", { className: "dns-error" }, state.domainError.message)
      : null;
    challenge = h("div", { className: "dns-challenge" },
      h("div", { className: "dns-challenge-title" }, "Verify domain ownership"),
      h("div", { className: "dns-challenge-desc" },
        "Add this TXT record at your DNS provider, then click Verify."
      ),
      dnsField("Type", "TXT", false),
      dnsField("Name", d.verification.record, true),
      dnsField("Value", d.verification.value, true),
      d.acme_challenge ? renderAcmeDelegation(d) : null,
      h("div", { className: "dns-challenge-actions" },
        h("button", {
          className: "btn btn-primary btn-sm",
          disabled: busy ? "disabled" : null,
          onClick: function() { verifyDomain(project.id, d.host); },
        }, busy ? "Verifying..." : "Verify"),
        err
      )
    );
  } else if ((d.tls === "failed" || d.tls === "renewal-failed") && isWildcard) {
    var ferr = state.domainError && state.domainError.host === d.host
      ? h("span", { className: "dns-error" }, state.domainError.message)
      : null;
    challenge = h("div", { className: "domain-hint" },
      d.tls_error || "Certificate issuance kept failing, so it was paused. Check the _acme-challenge CNAME below, then re-verify to retry.",
      d.acme_challenge ? renderAcmeDelegation(d) : null,
      h("div", { className: "dns-challenge-actions" },
        h("button", {
          className: "btn btn-primary btn-sm",
          disabled: busy ? "disabled" : null,
          onClick: function() { verifyDomain(project.id, d.host); },
        }, busy ? "Verifying..." : "Re-verify"),
        ferr
      )
    );
  } else if (d.tls === "provisioning" && isWildcard) {
    challenge = h("div", { className: "domain-hint" },
      "Verified. Point " + d.host + " (A record) at the platform and keep the _acme-challenge CNAME below — the wildcard HTTPS certificate is issued automatically.",
      d.acme_challenge ? renderAcmeDelegation(d) : null
    );
  } else if (d.tls === "provisioning") {
    challenge = h("div", { className: "domain-hint" },
      "Point this domain's A record at the platform — an HTTPS certificate is issued automatically (usually within a few minutes)."
    );
  }

  return h("div", { className: "domain-item" }, head, challenge);
}

// Wildcards: the CNAME that lets the platform answer ACME DNS-01 for *.<base>.
export function renderAcmeDelegation(d) {
  return h("div", null,
    h("div", { className: "dns-challenge-desc" },
      "Also add this CNAME (keep it — certificate renewals use it). A wildcard covers exactly one label; exact domains take precedence."
    ),
    dnsField("Type", "CNAME", false),
    dnsField("Name", d.acme_challenge.record, true),
    dnsField("Target", d.acme_challenge.cname, true)
  );
}

export function renderAddDomainForm(project) {
  return h("form", {
    className: "domain-add-form",
    style: "flex-wrap: wrap; gap: 8px; margin: 4px 0 14px",
    onSubmit: function(e) {
      e.preventDefault();
      var inputs = e.target.querySelectorAll("input");
      var domain = inputs[0].value.trim().toLowerCase();
      var site = inputs[1].value.trim();
      if (domain) addDomain(project.id, domain, site || null);
    },
  },
    h("input", {
      className: "input input-sm",
      type: "text",
      placeholder: "docs   or   docs.example.com   or   *.sub.example.com",
      required: "required",
      autocomplete: "off",
      style: "min-width: 240px; flex: 1",
    }),
    h("input", {
      className: "input input-sm",
      type: "text",
      placeholder: "site (optional)",
      autocomplete: "off",
      style: "width: 150px",
    }),
    h("button", { className: "btn btn-primary btn-sm", type: "submit" }, "Add"),
    h("button", {
      className: "btn btn-secondary btn-sm",
      type: "button",
      onClick: function() { state.showAddDomain = false; state.error = null; render(); },
    }, "Cancel")
  );
}

export function renderDomainsView(project) {
  var primary = h("div", { className: "domain-item" },
    h("div", { className: "domain-head" },
      project.url
        ? h("a", { className: "domain-host", href: project.url, target: "_blank", rel: "noopener" }, project.id + ".jkbase.app")
        : h("span", { className: "domain-host plain" }, project.id + ".jkbase.app"),
      h("span", { className: "badge badge-accent" }, "primary"),
      project.url
        ? h("span", { className: "badge badge-active" }, "active")
        : h("span", { className: "badge" }, "not deployed"),
      project.url ? h("span", { className: "badge badge-active" }, "HTTPS") : null,
      h("span", { className: "domain-spacer" })
    )
  );

  var rows = state.domains
    .filter(function(d) { return d.host !== project.id; })
    .map(function(d) { return renderDomainItem(project, d); });

  return h("div", { className: "feature-content-inner" },
    state.error ? h("div", { className: "error-banner" }, state.error) : null,

    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 6px" },
          h("div", { className: "card-title" }, "Domains"),
          state.showAddDomain ? null : h("button", {
            className: "btn btn-secondary btn-sm",
            onClick: function() { state.showAddDomain = true; state.error = null; render(); },
          }, "Add domain")
        ),
        h("div", { className: "section-desc", style: "margin-bottom: 4px" },
          "Subdomains on jkbase.app are live immediately. Custom and wildcard (*.sub.example.com) domains need DNS-TXT verification."
        ),
        state.showAddDomain ? renderAddDomainForm(project) : null,
        primary,
        rows,
        (!rows.length && !state.domainsLoading)
          ? h("div", { className: "domain-hint" }, "No additional domains yet.")
          : null,
        state.domainsLoading ? h("div", { className: "domain-hint" }, "Loading domains...") : null
      )
    )
  );
}
