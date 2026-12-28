import { h } from "../dom.js";
import {
  GIB, addPassword, cancelSetupLink, changeMailbox, deleteMailbox, loadBox, loadExport,
  makeSetupLink, revokePassword, startExport,
} from "../mail-api.js";
import { fmtBytes } from "../format.js";
import { loadBuckets } from "../objects-api.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { dnsField } from "./domains.js";
import {
  asking, badge, busy, button, choice, date, field, form, part,
} from "./mail-common.js";

// One mailbox, opened. `off`: mailboxes are switched off on the platform, so only what takes
// something away is offered.

function submit(label, off) {
  return h("button", {
    type: "submit",
    className: "btn btn-secondary btn-sm",
    disabled: off ? "disabled" : busy(),
  }, label);
}

function heading(text) {
  return h("div", { className: "mail-heading" }, text);
}

// The app password or setup link just made: shown where it was asked for, until dismissed.
function secret(m, kind) {
  var s = state.mail.secret;
  if (!s || s.kind !== kind || s.address !== m.address) return null;
  var server = function(label, at) {
    return dnsField(label, at.host + " " + at.port + (at.security === "tls" ? " (TLS)" : " (STARTTLS)"), false);
  };
  return h("div", { className: "dns-challenge mail-secret" },
    h("div", { className: "dns-challenge-title" },
      s.kind === "link" ? "Setup link for " + s.address : "App password for " + s.name),
    h("div", { className: "dns-challenge-desc" },
      "Copy it now. It is shown only once." +
      (s.kind === "link" ? " It works once, until " + date(s.expires) + "." : "")),
    dnsField(s.kind === "link" ? "Link" : "Password", s.value, true),
    s.settings ? [
      dnsField("User", s.address, true),
      server("IMAP", s.settings.imap),
      server("SMTP", s.settings.smtp),
    ] : null,
    button("Done", function() { state.mail.secret = null; render(); })
  );
}

function quota(project, m, off) {
  var now = String(Math.round(m.quota_bytes / GIB * 100) / 100);
  return [
    heading("Size limit"),
    form(function() {
      var gib = Number(state.mail.drafts.quota);
      if (gib > 0) changeMailbox(project.id, m.address, { quota_bytes: Math.round(gib * GIB) }, "quota");
    },
      field("quota", { className: "input mail-number", type: "number", min: "0.5", max: "50", step: "any", "aria-label": "Size limit in GiB" }, now),
      h("span", { className: "domain-hint mail-inline" }, "GiB"),
      submit("Save size", off)),
  ];
}

function aliases(project, m, off) {
  return [
    heading("Aliases"),
    m.aliases.length ? m.aliases.map(function(a) {
      return h("div", { className: "mail-line" },
        h("span", { className: "mail-wrap" }, a),
        asking("alias " + a, "Remove", "Remove " + a + "? Mail sent to it isn't delivered here any more.",
          "Remove", function() {
            changeMailbox(project.id, m.address, { remove_aliases: [a] }, "alias " + a);
          }, { off: off })
      );
    }) : h("div", { className: "domain-hint" }, "Other addresses that deliver to this mailbox. None yet."),
    form(function() {
      var a = (state.mail.drafts.alias || "").trim();
      if (a) changeMailbox(project.id, m.address, { add_aliases: [a] }, "add-alias");
    },
      field("alias", { placeholder: "sales@your-domain", "aria-label": "New alias" }),
      submit("Add alias", off)),
  ];
}

var PASSWORD_STATES = { revoked: "revoked", lost: "stopped working", unknown: "unknown" };

function devices(project, m, open, off) {
  return [
    heading("Devices"),
    h("div", { className: "domain-hint" },
      "Each device gets its own app password. The mailbox gets a letter whenever one is made."),
    part(open.passwords, function() { loadBox(project.id); render(); }, function(list) {
      return (list || []).map(function(p) {
        return h("div", { className: "mail-line" },
          h("span", { className: "mail-wrap" }, p.name,
            h("span", { className: "domain-hint mail-inline" }, " since " + date(p.created_unix))),
          p.state === "active" ? null : badge(PASSWORD_STATES[p.state] || p.state, "pending"),
          p.state === "revoked" ? null : asking("revoke " + p.tag, "Revoke",
            "Revoke " + p.name + "? It can't be undone. Every mail program of the project has to " +
            "connect again.",
            "Revoke", function() { revokePassword(project.id, m.address, p.tag); })
        );
      });
    }),
    form(function() {
      var name = (state.mail.drafts.device || "").trim();
      if (name) addPassword(project.id, m.address, name);
    },
      field("device", { placeholder: "device name, e.g. Sam's phone", "aria-label": "Device name", maxlength: "64" }),
      submit("Make app password", off || m.state !== "active")),
    secret(m, "password"),
  ];
}

function setupLink(project, m, open, off) {
  var make = function() { makeSetupLink(project.id, m.address); };
  return [
    heading("Setup link"),
    h("div", { className: "domain-hint" },
      "Send it to whoever uses the mailbox: it shows them an app password once, without you seeing it."),
    part(open.link, function() { loadBox(project.id); render(); }, function(link) {
      var off2 = off || m.state !== "active";
      if (!link) {
        return h("div", { className: "mail-row" },
          button("Make a setup link", make, { key: "link", off: off2 }));
      }
      return [
        h("div", { className: "domain-hint" },
          "A link made " + date(link.created_unix) + " is open until " + date(link.expires_unix) + "."),
        h("div", { className: "mail-row" },
          asking("link", "Make a new one", "Make a new link? The one before stops working.",
            "Make it", make, { off: off2 }),
          asking("cancel-link", "Cancel link", "Cancel the link? It can't be used any more.",
            "Cancel link", function() { cancelSetupLink(project.id, m.address); })
        ),
      ];
    }),
    secret(m, "link"),
  ];
}

var EXPORTS = { waiting: "Waiting to start", running: "Running", done: "Done", failed: "Failed" };

function lastExport(e) {
  var counts = e.state !== "done" ? "" :
    " " + e.letters + " letters, " + e.events + " calendar entries, " + e.contacts + " contacts, " +
    fmtBytes(e.archive_bytes) + ".";
  return h("div", { className: "domain-hint mail-wrap" },
    (EXPORTS[e.state] || e.state) + ": asked " + date(e.asked_unix) + ", to " + e.bucket + "/" + e.key + "." +
    counts + (e.why ? " " + e.why : "") +
    (e.noticed === false ? " The mailbox couldn't be told about this export." : ""));
}

function noBuckets(project) {
  if (state.bucketsLoading) return h("div", { className: "domain-hint" }, "Loading buckets...");
  if (!state.objError) {
    return h("div", { className: "domain-hint" }, "Make a bucket on the Storage tab first.");
  }
  return [
    h("div", { className: "error-banner", role: "alert" }, "Your buckets couldn't be read: " + state.objError),
    button("Try again", function() { state.objError = null; loadBuckets(project.id); }),
  ];
}

function exporting(project, m, open, off) {
  var buckets = (state.buckets || []).map(function(b) { return b.name; });
  return [
    heading("Export"),
    h("div", { className: "domain-hint" },
      "Copies the mail, calendars and contacts of this mailbox into one of your buckets."),
    part(open.exported, function() { loadExport(project.id); }, function(e) {
      var going = e && (e.state === "waiting" || e.state === "running");
      return [
        e ? lastExport(e) : null,
        going
          ? h("div", { className: "mail-row" },
              button("Refresh", function() { loadExport(project.id); }))
          : buckets.length
            ? form(function() { startExport(project.id, m.address, state.mail.drafts.bucket); },
                choice("bucket", "Bucket", buckets),
                submit("Export", off))
            : noBuckets(project),
      ];
    }),
  ];
}

export function renderMailbox(project, m, off) {
  var open = state.mail.box;
  var suspended = m.state === "suspended";
  return h("div", { className: "mail-detail" },
    quota(project, m, off),
    aliases(project, m, off),
    devices(project, m, open, off),
    setupLink(project, m, open, off),
    exporting(project, m, open, off),
    heading("Suspend or delete"),
    h("div", { className: "mail-row" },
      suspended
        ? button("Resume", function() {
            changeMailbox(project.id, m.address, { suspended: false }, "resume");
          }, { key: "resume", off: off })
        : asking("suspend", "Suspend",
            "Suspend " + m.address + "? Nobody can sign in or get its mail until you resume it. An open " +
            "setup link stops working.",
            "Suspend", function() {
              changeMailbox(project.id, m.address, { suspended: true }, "suspend");
            }, { off: off }),
      asking("delete", "Delete mailbox",
        "Delete " + m.address + "? It stops at once. After 30 days its mail is destroyed for good.",
        "Delete", function() { deleteMailbox(project.id, m.address); })
    )
  );
}
