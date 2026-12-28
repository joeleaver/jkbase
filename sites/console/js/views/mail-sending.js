import { h } from "../dom.js";
import {
  createKey, liftSuppression, loadFailures, loadKeys, loadOutbound, loadSuppressions,
  requestSending, revokeKey,
} from "../mail-api.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { dnsField } from "./domains.js";
import { asking, badge, busy, button, card, date, field, form, part, said } from "./mail-common.js";
import { usageBar } from "./usage.js";

// Sending: the caps and use of each kind of mail, what failed lately, the app's sending keys and
// the addresses nothing is sent to. Recipients and reasons are strangers' text.

var STREAMS = { transactional: "App mail", marketing: "Newsletters", personal: "Mailboxes" };

function again(load, project) {
  return function() { load(project.id); render(); };
}

function paused(p) {
  return "Paused since " + date(p.at) + (p.note ? ": " + p.note : ".");
}

function stream(s) {
  return h("div", { className: "domain-item" },
    h("div", { className: "domain-head" },
      h("span", { className: "domain-host plain" }, STREAMS[s.stream] || s.stream),
      s.paused ? badge("paused", "pending") : null
    ),
    h("div", { className: "domain-hint" },
      s.reserved_today + " of " + s.daily_cap + " recipients today"),
    usageBar(s.reserved_today, s.daily_cap),
    h("div", { className: "domain-hint mail-wrap" },
      "Last " + s.window_days + " days: " + s.window_sent + " sent, " + s.window_hard_bounces +
      " bounced, " + s.window_complaints + " reported as spam."),
    s.paused ? h("div", { className: "mail-warn" }, paused(s.paused)) : null
  );
}

function outbound(project, o) {
  if (!o) {
    return form(function() { requestSending(project.id, state.mail.drafts.sending || ""); },
      field("sending", { placeholder: "what you send, to whom, how they signed up", "aria-label": "What you will send", maxlength: "500" }),
      h("button", { type: "submit", className: "btn btn-primary btn-sm", disabled: busy() }, "Ask to send"));
  }
  return [
    o.state === "approved" ? null : h("div", { className: "mail-warn" },
      "Asked on " + date(o.requested_unix) + ". A jkbase operator has to approve sending."),
    o.platform_paused ? h("div", { className: "mail-warn" }, "Sending is paused on the whole platform.") : null,
    o.paused ? h("div", { className: "mail-warn" }, paused(o.paused)) : null,
    o.state === "approved" ? o.streams.map(stream) : null,
  ];
}

function why(entry) {
  if (entry.reason) return entry.reason;
  var all = Object.keys(entry.unsent || {}).map(function(k) { return entry.unsent[k]; });
  return all.join("; ");
}

export function renderSending(project) {
  var mail = state.mail;
  return card("Sending", "What may be sent each day, and what didn't go out lately.",
    said("sending"),
    part(mail.outbound, again(loadOutbound, project), function(o) { return outbound(project, o); }),
    h("div", { className: "mail-heading" }, "Recent failures"),
    part(mail.failures, again(loadFailures, project), function(list) {
      if (!list || !list.length) return h("div", { className: "domain-hint" }, "Nothing failed lately.");
      return list.map(function(e) {
        return h("div", { className: "domain-item mail-wrap" },
          h("div", null, "From " + e.from + " to " + e.recipients.join(", ")),
          h("div", { className: "domain-hint" },
            date(e.created_unix) + " · " + (why(e) || "not sent")));
      });
    })
  );
}

export function renderKeys(project) {
  var s = state.mail.secret;
  return card("Sending keys", "Your app sends mail with one of these.",
    said("keys"),
    part(state.mail.keys, again(loadKeys, project), function(keys) {
      return (keys || []).map(function(k) {
        return h("div", { className: "mail-line" },
          h("span", { className: "mail-wrap" }, k.label || k.key_id,
            h("span", { className: "domain-hint mail-inline" }, " since " + date(k.created_unix))),
          asking("revoke-key " + k.key_id, "Revoke",
            "Revoke " + (k.label || k.key_id) + "? Apps using it can't send any more.",
            "Revoke", function() { revokeKey(project.id, k.key_id); }));
      });
    }),
    form(function() { createKey(project.id, (state.mail.drafts.key || "").trim()); },
      field("key", { placeholder: "name of the key", "aria-label": "Name of the new key", maxlength: "64" }),
      h("button", { type: "submit", className: "btn btn-secondary btn-sm", disabled: busy() }, "Make a key")),
    s && s.kind === "key" ? h("div", { className: "dns-challenge mail-secret" },
      h("div", { className: "dns-challenge-title" }, "Key " + s.name),
      h("div", { className: "dns-challenge-desc" }, "Copy it now. It is shown only once."),
      dnsField("Key", s.value, true),
      button("Done", function() { state.mail.secret = null; render(); })
    ) : null
  );
}

export function renderSuppressions(project) {
  return card("Addresses not sent to",
    "An address that bounced or reported your mail as spam gets nothing more.",
    said("suppressions"),
    part(state.mail.suppressions, again(loadSuppressions, project), function(list) {
      if (!list || !list.length) return h("div", { className: "domain-hint" }, "None.");
      return list.map(function(s) {
        var bounce = s.reason === "hard_bounce";
        return h("div", { className: "mail-line" },
          h("span", { className: "mail-wrap" }, s.address,
            h("span", { className: "domain-hint mail-inline" },
              " " + (bounce ? "bounced" : "reported as spam") + " " + date(s.added_unix))),
          bounce
            ? asking("lift " + s.address, "Send again",
                "Send to " + s.address + " again? Another bounce puts it back and counts against you.",
                "Send again", function() { liftSuppression(project.id, s.address); })
            : h("span", { className: "domain-hint mail-inline" }, "only an operator can lift this"));
      });
    })
  );
}
