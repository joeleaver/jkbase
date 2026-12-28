import { h } from "../dom.js";
import { loadApproval, requestApproval } from "../mail-api.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { renderHeldMail } from "./held-mail.js";
import { renderClientSettings, renderMailboxes } from "./mail-boxes.js";
import { busy, card, date, field, form, part, said } from "./mail-common.js";
import { renderMailDomains } from "./mail-domains.js";
import { renderKeys, renderSending, renderSuppressions } from "./mail-sending.js";

// Mail tab, in the design's order (docs/managed-mailboxes-design.md §8.3). A project that isn't
// approved sees the approval alone, and what waits in mailboxes it had before it was stopped.

// `note`: what was asked before, so that sending the form as it stands keeps it.
function askForm(project, label, note) {
  return form(function() {
    var typed = state.mail.drafts.approval;
    requestApproval(project.id, typed != null ? typed : note || "");
  },
    field("approval", { placeholder: "what you would use mail for", "aria-label": "What you would use mail for", maxlength: "500" }, note),
    h("button", { type: "submit", className: "btn btn-primary btn-sm", disabled: busy() }, label));
}

function approval(project, a) {
  if (!a) {
    return [
      h("div", { className: "domain-hint" },
        "Mail isn't on for this project. A jkbase operator approves each project first."),
      askForm(project, "Ask for approval"),
    ];
  }
  if (a.state === "approved") return h("div", { className: "domain-hint" }, "Mail is approved for this project.");
  if (a.state === "requested") {
    return [
      h("div", { className: "mail-warn" },
        "Asked on " + date(a.requested_unix) + ". Waiting for a jkbase operator."),
      a.request_note ? h("div", { className: "domain-hint mail-wrap" }, "You wrote: " + a.request_note) : null,
      askForm(project, "Change the note", a.request_note),
    ];
  }
  if (a.state === "revoked") {
    return h("div", { className: "mail-warn" },
      "A jkbase operator stopped mail for this project on " + date(a.revoked_unix) + ". No mail is " +
      "sent or received. Nothing was deleted.");
  }
  return h("div", { className: "mail-warn" }, "The state of the approval can't be read here.");
}

export function renderMailView(project) {
  var a = state.mail.approval;
  var data = a && a.data;
  var approved = !!data && data.state === "approved";
  var plane = state.mail.plane && state.mail.plane.data;
  return h("div", { className: "feature-content-inner" },
    card("Approval", null,
      said("approval"),
      part(a, function() { loadApproval(project.id); render(); }, function(d) { return approval(project, d); })),
    approved ? [
      renderMailDomains(project),
      renderMailboxes(project),
      renderSending(project),
      plane ? renderClientSettings(project) : null,
    ] : null,
    plane ? renderHeldMail(project, data.state === "revoked") : null,
    approved ? [renderKeys(project), renderSuppressions(project)] : null
  );
}
