import { api } from "./api.js";
import { loadStatus } from "./project.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Deployments ---

export function loadDeployments(projectId) {
  state.deploymentsLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/deployments").then(function(deployments) {
    state.deployments = deployments || [];
    state.deploymentsLoading = false;
    render();
  }).catch(function(e) {
    state.deploymentsLoading = false;
    state.error = e.message;
    render();
  });
}

export function loadUsage(projectId) {
  state.usageLoading = true;
  render();
  Promise.all([
    api("GET", "/projects/" + projectId + "/usage"),
    api("GET", "/projects/" + projectId + "/quota"),
  ]).then(function(res) {
    state.usage = res[0] || null;
    state.quota = res[1] || null;
    state.usageLoading = false;
    render();
  }).catch(function(e) {
    state.usageLoading = false;
    state.error = e.message;
    render();
  });
}

export function rollbackTo(projectId, version) {
  state.rollbackBusy = true;
  state.error = null;
  render();
  api("POST", "/projects/" + projectId + "/rollback", { version: version }).then(function() {
    state.rollbackBusy = false;
    state.rollbackConfirm = null;
    loadDeployments(projectId);
    loadStatus(projectId);
  }).catch(function(e) {
    state.rollbackBusy = false;
    state.error = e.message;
    render();
  });
}

// Relaunch the running server with current secrets re-injected, WITHOUT a
// rebuild — the lightweight way to apply a changed secret (a full deploy
// rebuilds from source; rollback changes the live version).
export function restartServer(projectId) {
  state.restartBusy = true;
  state.error = null;
  render();
  api("POST", "/projects/" + projectId + "/restart", {}).then(function() {
    state.restartBusy = false;
    state.restartConfirm = false;
    loadStatus(projectId);
  }).catch(function(e) {
    state.restartBusy = false;
    state.restartConfirm = false;
    state.error = e.message;
    render();
  });
}
