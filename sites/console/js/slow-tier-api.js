import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Slow storage tier (Storage tab) ---
// GET /projects/{id}/slow-tier on the CONTROL API: stored bytes (moved vs not yet moved), budget,
// read cap, reads, early-delete ledger and the month's estimate. The server prices every figure
// from its one price list and sends the price too; nothing here knows the price.
export function loadSlowTier(projectId) {
  state.slowTierLoading = true;
  api("GET", "/projects/" + projectId + "/slow-tier").then(function(s) {
    // A late answer for a project the user has since left is dropped.
    if (!state.currentProject || state.currentProject.id !== projectId) return;
    state.slowTier = s;
    state.slowTierError = null;
    state.slowTierLoading = false;
    render();
  }).catch(function(e) {
    if (!state.currentProject || state.currentProject.id !== projectId) return;
    state.slowTier = null;
    state.slowTierError = e.message;
    state.slowTierLoading = false;
    render();
  });
}
