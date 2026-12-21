import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

export function scrollLogsToBottom() {
  var logEls = document.querySelectorAll(".log-container");
  for (var i = 0; i < logEls.length; i++) {
    logEls[i].scrollTop = logEls[i].scrollHeight;
  }
}

// Full (re)load: replaces the buffer and resets the tail cursor.
export function loadLogs(projectId) {
  state.logsLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/logs?limit=" + state.logsLimit).then(function(logs) {
    state.logs = logs || [];
    state.logsCursor = state.logs.length ? state.logs[state.logs.length - 1].seq : 0;
    state.logsLoading = false;
    render();
    scrollLogsToBottom();
  }).catch(function(e) {
    state.logsLoading = false;
    state.error = e.message;
    render();
  });
}

// Incremental tail: fetch only lines newer than the cursor and append them.
// Driven by the global poll loop while "Follow" is on. Stays quiet on errors
// so a transient blip (e.g. VM waking) doesn't disrupt the view.
export var LOGS_MAX_BUFFER = 2000;
export function tailLogs(projectId) {
  api("GET", "/projects/" + projectId + "/logs?since=" + state.logsCursor).then(function(logs) {
    if (!logs || !logs.length) return;
    state.logs = state.logs.concat(logs);
    if (state.logs.length > LOGS_MAX_BUFFER) {
      state.logs = state.logs.slice(state.logs.length - LOGS_MAX_BUFFER);
    }
    state.logsCursor = logs[logs.length - 1].seq;
    render();
    scrollLogsToBottom();
  }).catch(function() {});
}

export function toggleLogsFollow(projectId) {
  state.logsFollow = !state.logsFollow;
  render();
  if (state.logsFollow) {
    // Reconcile immediately so the user sees fresh lines without waiting a tick.
    tailLogs(projectId);
  }
}

// Single global loop: cheap no-op unless the user is actively following logs on
// the Servers tab. Avoids per-view interval setup/teardown bookkeeping.
export function startLogTailLoop() {
  setInterval(function() {
    if (state.logsFollow &&
        state.view === "console" &&
        state.projectTab === "servers" &&
        state.currentProject) {
      tailLogs(state.currentProject.id);
    }
  }, 2000);
}
