import { h } from "../dom.js";
import { fmtBytes, formatDateTimeMs } from "../format.js";
import { loadHeldMail, settleHeldMail } from "../held-mail-api.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Mail tab: letters that couldn't be delivered to the project's mailboxes yet. Sender and
// recipients are a stranger's text: they go in as text nodes only, never as a link.

function reason(l) {
  if (l.why === "no_room") return "The mailbox is full.";
  if (l.why === "refused") return "The mail server doesn't know this mailbox yet.";
  if (!l.why) return "Not tried yet.";
  return "The last try failed.";
}

function fate(l) {
  if (state.mailboxesOff) return "We keep it, and don't try to deliver it now.";
  if (!l.set_aside) return "We keep trying.";
  if (l.deleted_in_secs == null) return "Set aside: we no longer try.";
  var days = Math.max(1, Math.ceil(l.deleted_in_secs / 86400));
  return "Set aside: we no longer try, and delete it in " + days + (days === 1 ? " day" : " days") + " or later.";
}

function actions(project, l) {
  var busy = state.heldBusy || state.heldLoading ? "disabled" : null;
  if (state.heldDeleteConfirm === l.id) {
    return h("div", { className: "domain-actions" },
      h("button", {
        className: "btn btn-secondary btn-sm",
        disabled: busy,
        onClick: function() { state.heldDeleteConfirm = null; render(); },
      }, "Cancel"),
      h("button", {
        className: "btn btn-danger btn-sm",
        disabled: busy,
        onClick: function() { settleHeldMail(project.id, l.id, "delete"); },
      }, state.heldBusy === l.id ? "Deleting..." : "Delete for good")
    );
  }
  return h("div", { className: "domain-actions" },
    state.mailboxesOff ? null : h("button", {
      className: "btn btn-secondary btn-sm",
      disabled: busy,
      onClick: function() { settleHeldMail(project.id, l.id, "deliver"); },
    }, state.heldBusy === l.id ? "Asking..." : "Deliver again"),
    h("button", {
      className: "btn btn-ghost btn-sm",
      disabled: busy,
      onClick: function() { state.heldDeleteConfirm = l.id; render(); },
    }, "Delete")
  );
}

function letter(project, l) {
  return h("div", { className: "domain-item" },
    h("div", { className: "domain-head" },
      h("span", { className: "domain-host" }, l.mailbox || "Unknown mailbox"),
      h("span", { className: "badge " + (l.set_aside ? "badge-pending" : "badge-accent") },
        l.set_aside ? "set aside" : "waiting"),
      h("span", { className: "domain-spacer" }),
      actions(project, l)
    ),
    h("div", { className: "domain-hint", style: "overflow-wrap: anywhere" },
      "From " + (l.from || "(no sender)") + " to " + l.to.join(", ") + " · " +
      formatDateTimeMs(l.received_unix * 1000) + " · " + fmtBytes(l.size)),
    h("div", { className: "domain-hint" }, reason(l) + " " + fate(l))
  );
}

export function renderHeldMailView(project) {
  var letters = state.heldMail;
  var body;
  if (!letters) {
    body = state.heldError ? null
      : h("div", { className: "domain-hint" }, "Loading mail...");
  } else if (!letters.length) {
    body = h("div", { className: "empty-state" },
      h("div", { className: "empty-state-title" }, "No mail is waiting"),
      state.mailboxesOff ? null
        : h("div", { className: "empty-state-desc" }, "Letters show here when we can't deliver them at once.")
    );
  } else {
    body = letters.map(function(l) { return letter(project, l); });
  }
  var again = state.heldError || (letters && state.heldNext);
  var more = state.heldError ? state.heldMore : true;
  var label = !state.heldError ? "Show more" : letters && !more ? "Reload" : "Try again";
  return h("div", { className: "feature-content-inner" },
    state.heldError ? h("div", { className: "error-banner" }, state.heldError) : null,
    state.heldNote ? h("div", { className: "success-banner" }, state.heldNote) : null,
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 6px" }, "Mail that is waiting"),
        h("div", { className: "section-desc", style: "margin-bottom: 10px" },
          state.mailboxesOff
            ? "Mailboxes are switched off on this platform. New mail isn't accepted, and the letters " +
              "here aren't delivered. We keep them until mailboxes are on again; you can delete them."
            : "Letters we accepted for your mailboxes and couldn't deliver yet. After 14 days we set a " +
              "letter aside, and at least 30 days later we delete it. We write to you before each step."),
        body,
        again ? h("button", {
          className: "btn btn-secondary btn-sm",
          disabled: state.heldLoading ? "disabled" : null,
          onClick: function() { loadHeldMail(project.id, more); },
        }, state.heldLoading ? "Loading..." : label) : null
      )
    )
  );
}
