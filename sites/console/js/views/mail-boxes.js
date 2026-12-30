import { h } from "../dom.js";
import {
  addMailbox, deleteMail, disablePlane, enablePlane, loadBoxes, loadClientSettings, loadPlane,
  restoreMailbox, toggleBox,
} from "../mail-api.js";
import { fmtBytes } from "../format.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { dnsField } from "./domains.js";
import {
  asking, badge, busy, button, card, date, field, form, part, said,
} from "./mail-common.js";
import { renderMailbox } from "./mail-mailbox.js";
import { usageBar } from "./usage.js";

var PLANE = {
  off: "Mailboxes are switched off for this project. Nobody can read or send mail, and mail that " +
    "arrives is put off: its senders' servers try again, most of them for some days. Nothing was deleted.",
  // Approved again since, or this page wouldn't show it.
  revoked: "Mailboxes were stopped by a jkbase operator, who has approved mail again since. Nothing " +
    "was deleted. Switch them on to use them again.",
  starting: "Your mail server is starting.",
  upgrading: "Your mail server is being upgraded. Mail programs have to wait for some minutes.",
  failed: "Your mail server has a problem. A jkbase operator has to look at it.",
  unknown: "The state of your mail server can't be read here.",
};

function mailbox(project, m, off) {
  var open = state.mail.box && state.mail.box.address === m.address;
  var gone = m.state === "deleted";
  return h("div", { className: "domain-item" },
    h("div", { className: "domain-head" },
      h("span", { className: "domain-host plain mail-wrap" }, m.address),
      m.state === "active" ? null : badge(m.state, "pending"),
      m.pending && !gone ? badge("being set up", "accent") : null,
      h("span", { className: "domain-spacer" }),
      gone
        ? button("Bring back", function() { restoreMailbox(project.id, m.address); },
            { key: "restore " + m.address, off: off })
        : button(open ? "Close" : "Manage", function() { toggleBox(project.id, m.address); })
    ),
    gone
      ? h("div", { className: "domain-hint" },
          m.purge_unix ? "Its mail is destroyed on " + date(m.purge_unix) + " or later." : "")
      : [
          h("div", { className: "domain-hint mail-wrap" },
            fmtBytes(m.used_bytes) + " of " + fmtBytes(m.quota_bytes) + " used" +
            (m.used_unix ? " (" + date(m.used_unix) + ")" : "") +
            (m.aliases.length ? " · also " + m.aliases.join(", ") : "")),
          usageBar(m.used_bytes, m.quota_bytes),
          open ? renderMailbox(project, m, off) : null,
        ]
  );
}

function addForm(project, off) {
  return form(function() {
    var d = state.mail.drafts;
    var address = (d.address || "").trim();
    if (address) addMailbox(project.id, address, Number(d.size) || 0);
  },
    field("address", { placeholder: "name@your-domain", "aria-label": "New mailbox address" }),
    field("size", { className: "input mail-number", type: "number", min: "0.5", max: "50", step: "any", placeholder: "2", "aria-label": "Size limit in GiB" }),
    h("span", { className: "domain-hint mail-inline" }, "GiB"),
    h("button", { type: "submit", className: "btn btn-primary btn-sm", disabled: off ? "disabled" : busy() },
      "Add mailbox"));
}

// `why`: what the server would refuse it with now. An older server doesn't say, so it is tried.
function enable(project, why) {
  return [
    h("div", { className: "domain-hint" }, "This project has no mailboxes yet."),
    why ? cannot(why) : h("div", { className: "mail-row" },
      button("Turn on mailboxes", function() { enablePlane(project.id); }, { key: "enable", kind: "btn-primary" })),
  ];
}

function cannot(why) {
  return h("div", { className: "mail-warn" }, why.charAt(0).toUpperCase() + why.slice(1) + ".");
}

function switchOn(project, off) {
  return h("div", { className: "mail-row" },
    button("Switch mailboxes on", function() { enablePlane(project.id); },
      { key: "enable", kind: "btn-primary", off: off }));
}

// Off, or deleted for good, which takes the project's name typed.
function waysOut(project, stopped) {
  if (!stopped) {
    return h("div", { className: "mail-row" },
      asking("disable", "Switch mailboxes off",
        "Nobody can read or send mail until you switch them on again, and mail that arrives is put " +
        "off. Nothing is deleted. Switching on again has to wait if the server has no memory free then.",
        "Switch off", function() { disablePlane(project.id); }));
  }
  return form(function() {
    if ((state.mail.drafts.sure || "").trim() === project.id) return deleteMail(project.id);
    state.mail.errors.boxes = "Nothing was deleted: type " + project.id + " to confirm.";
    render();
  },
    h("div", { className: "domain-hint" },
      "Delete all mail of this project for good: its mailboxes with their letters, calendars, contacts " +
      "and passwords, and letters still to be sent. The project, its website and its mail domains stay. To confirm, type " + project.id + "."),
    field("sure", { placeholder: project.id, "aria-label": "The project's name, to delete its mail" }),
    h("button", { type: "submit", className: "btn btn-danger btn-sm", disabled: busy() }, "Delete all mail"));
}

export function renderMailboxes(project) {
  var mail = state.mail;
  return card("Mailboxes", "Mail, calendars and contacts for the mail programs your people use. There is no webmail.",
    said("boxes"),
    part(mail.plane, function() { loadPlane(project.id); render(); }, function(plane) {
      if (!plane) return enable(project, (mail.plane.none || {}).cannot_enable);
      var off = plane.available === false;
      var stopped = plane.state === "off" || plane.state === "revoked";
      return [
        off ? h("div", { className: "mail-warn" },
          "Mailboxes are switched off on this platform. Nothing new can be made and no mail arrives; " +
          "what is here is kept.") : null,
        PLANE[plane.state] ? h("div", { className: "mail-warn" }, PLANE[plane.state]) : null,
        stopped ? (plane.cannot_enable && !off ? cannot(plane.cannot_enable) : switchOn(project, off)) : null,
        part(mail.boxes, function() { loadBoxes(project.id); render(); }, function(list) {
          list = list || [];
          var used = list.filter(function(m) { return m.state !== "deleted"; }).length;
          return [
            h("div", { className: "domain-hint" }, used + " of " + plane.max_mailboxes + " mailboxes"),
            list.map(function(m) { return mailbox(project, m, off); }),
            stopped ? null : addForm(project, off),
          ];
        }),
        waysOut(project, stopped),
      ];
    })
  );
}

export function renderClientSettings(project) {
  var server = function(label, at) {
    return [
      dnsField(label, at.host, true),
      h("div", { className: "domain-hint mail-under" }, "Port " + at.port + ", " +
        (at.security === "tls" ? "TLS" : "STARTTLS")),
    ];
  };
  return card("Mail program settings",
    "The user name is the mailbox's address, the password one of its app passwords. Many programs " +
    "set themselves up once the domain's records are in place.",
    part(state.mail.client, function() { loadClientSettings(project.id); render(); }, function(c) {
      if (!c) return null;
      return [
        server("IMAP", c.imap),
        server("SMTP", c.smtp),
        server("SMTP", c.smtp_starttls),
      ];
    })
  );
}
