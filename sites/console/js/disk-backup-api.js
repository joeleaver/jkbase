import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Disk backups (Storage tab) ---
// GET /projects/{id}/backup on the CONTROL API has `disk` only if the server offers disk backups,
// or has them on from when it did; POST /projects/{id}/backup/disk turns them on or off.

var asked = 0;

function still(projectId) {
  return state.currentProject && state.currentProject.id === projectId;
}

// A failed load leaves what there is: with nothing known, nothing about disk backups is shown.
export function loadDiskBackup(projectId) {
  var mine = ++asked;
  return api("GET", "/projects/" + projectId + "/backup").then(function(s) {
    // A late answer, or one for a project since left, is dropped.
    if (mine !== asked || !still(projectId)) return;
    state.diskBackup = s;
    render();
  }).catch(function() {});
}

// `confirm` is what the owner was shown and agreed to: `{ enable, shown }`, `shown` being the
// `disk` of that moment. The price sent is the one in it, never a newer one.
export function setDiskBackup(projectId, confirm) {
  var price = confirm.shown.pricing.micro_usd_per_gb_month;
  var body = confirm.enable ? { enabled: true, micro_usd_per_gb_month: price } : { enabled: false };
  state.diskBackupBusy = true;
  state.diskBackupError = null;
  render();
  api("POST", "/projects/" + projectId + "/backup/disk", body).then(function(disk) {
    // Since left: nothing here is this project's, and a load now would drop the open one's.
    if (!still(projectId)) return;
    // The change is made: shown from the server's own answer, whether or not the reload works.
    if (state.diskBackup) state.diskBackup.disk = disk;
    return loadDiskBackup(projectId).then(function() { done(projectId, null, null); });
  }).catch(function(e) {
    if (!still(projectId)) return;
    return loadDiskBackup(projectId).then(function() {
      var now = state.diskBackup && state.diskBackup.disk;
      var repriced = confirm.enable && e.status === 409 && now &&
        now.pricing.micro_usd_per_gb_month !== price;
      if (repriced) {
        done(projectId, { enable: true, shown: now },
          "The price has changed. Look at it again before turning backups on.");
      } else {
        done(projectId, null, e.message);
      }
    });
  });
}

function done(projectId, confirm, error) {
  if (!still(projectId)) return;
  state.diskBackupBusy = false;
  state.diskBackupConfirm = confirm;
  state.diskBackupError = error;
  render();
}
