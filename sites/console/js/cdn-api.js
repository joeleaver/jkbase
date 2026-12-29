import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- CDN (Storage tab) ---
// GET /projects/{id}/cdn on the CONTROL API: state, budget, traffic by month, and the warnings to
// the owner, who has no other way to hear of them yet.
export function loadCdn(projectId) {
  api("GET", "/projects/" + projectId + "/cdn").then(function(s) {
    // A late answer for a project the user has since left is dropped.
    if (!state.currentProject || state.currentProject.id !== projectId) return;
    state.cdn = s;
    state.cdnError = null;
    render();
  }).catch(function(e) {
    if (!state.currentProject || state.currentProject.id !== projectId) return;
    state.cdn = null;
    state.cdnError = e.message;
    render();
  });
}
