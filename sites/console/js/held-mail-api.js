import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Mail that waits for the project's mailboxes (Mail tab) ---
// GET /projects/{id}/mail/plane says whether the project has mailboxes at all: while it doesn't,
// or the platform has none, the tab isn't shown. If the platform has them switched off (`available`
// is false), the tab says so: letters can be seen and deleted, not delivered.
// GET /projects/{id}/mail/held gives envelopes in pages, POST .../held/deliver and .../held/delete
// take letter ids.

function open(projectId) {
  return state.currentProject && state.currentProject.id === projectId;
}

export function resetHeldMail() {
  state.mailboxesOn = false;
  state.mailboxesOff = false;
  state.heldMail = null;
  state.heldNext = null;
  state.heldLoading = false;
  state.heldMore = false;
  state.heldError = null;
  state.heldNote = null;
  state.heldBusy = null;
  state.heldDeleteConfirm = null;
}

export function loadMailboxesOn(projectId) {
  api("GET", "/projects/" + projectId + "/mail/plane").then(function(plane) {
    if (!open(projectId)) return;
    state.mailboxesOn = true;
    state.mailboxesOff = plane.available === false;
    render();
  }).catch(function() {
    // No mailboxes, or it can't be told: no tab.
  });
}

// The first page, or with `more` the one after those shown.
export function loadHeldMail(projectId, more) {
  if (state.heldLoading) return;
  state.heldLoading = true;
  state.heldMore = !!more;
  state.heldError = null;
  render();
  var path = "/projects/" + projectId + "/mail/held?limit=50";
  if (more && state.heldNext) path += "&after=" + encodeURIComponent(state.heldNext);
  api("GET", path).then(function(page) {
    if (!open(projectId)) return;
    state.heldMail = more ? (state.heldMail || []).concat(page.letters) : page.letters;
    state.heldNext = page.next;
    state.heldLoading = false;
    // A page may have nothing on it and others behind it.
    if (!page.letters.length && page.next) return loadHeldMail(projectId, true);
    render();
  }).catch(function(e) {
    if (!open(projectId)) return;
    // What was there before the reload may be gone: not shown as if it were true.
    if (!more) state.heldMail = state.heldNext = null;
    state.heldError = e.message;
    state.heldLoading = false;
    render();
  });
}

// `what`: "deliver" or "delete".
export function settleHeldMail(projectId, letterId, what) {
  if (state.heldBusy) return;
  state.heldBusy = letterId;
  state.heldError = null;
  state.heldNote = null;
  render();
  api("POST", "/projects/" + projectId + "/mail/held/" + what, { ids: [letterId] }).then(function(r) {
    if (!open(projectId)) return;
    state.heldBusy = null;
    state.heldDeleteConfirm = null;
    if (!r.done) {
      state.heldNote = "That letter isn't waiting any more.";
    } else {
      state.heldNote = what === "delete" ? "Letter deleted." : "We'll try to deliver it within 4 hours.";
    }
    loadHeldMail(projectId, false);
  }).catch(function(e) {
    if (!open(projectId)) return;
    state.heldBusy = null;
    state.heldMore = false;
    state.heldError = e.message;
    render();
  });
}
