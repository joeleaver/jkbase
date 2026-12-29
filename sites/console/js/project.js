import { api } from "./api.js";
import { loadDbBackups, loadDbKeys, loadDbSchema } from "./db-api.js";
import { loadDeployments, loadUsage } from "./deployments-api.js";
import { loadDiskBackup } from "./disk-backup-api.js";
import { loadDomains } from "./domains-api.js";
import { resetHeldMail } from "./held-mail-api.js";
import { loadLogs } from "./logs.js";
import { loadMail, resetMail } from "./mail-api.js";
import { loadBuckets } from "./objects-api.js";
import { loadCdn } from "./cdn-api.js";
import { loadSlowTier } from "./slow-tier-api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Project Detail ---

export function openProject(project) {
  state.currentProject = project;
  state.view = "console";
  state.projectTab = "overview";
  state.projectStatus = null;
  state.statusLoading = false;
  state.secrets = [];
  state.logs = [];
  state.logsFollow = false;
  state.logsCursor = 0;
  state.domains = [];
  state.domainBusy = null;
  state.domainError = null;
  state.deployments = [];
  state.rollbackConfirm = null;
  state.rollbackBusy = false;
  state.restartConfirm = false;
  state.restartBusy = false;
  state.error = null;
  state.success = null;
  state.showAddSecret = false;
  state.showAddDomain = false;
  state.deleteSecretConfirm = null;
  state.deleteConfirm = false;
  state.deleteMail = null;
  state.dropdownOpen = false;
  state.sidebarOpen = false;
  // Reset the object browser to the bucket list for the newly-opened project.
  state.currentBucket = null;
  state.currentPrefix = "";
  state.objects = [];
  state.prefixes = [];
  state.objToken = null;
  state.objError = null;
  state.showCreateBucket = false;
  state.deleteBucketConfirm = null;
  state.deleteObjectConfirm = null;
  // Reset the Database tab sub-state for the newly-opened project.
  state.showCreateDbKey = false;
  state.revealedDbKey = null;
  state.revokeDbKeyConfirm = null;
  state.restoreConfirm = null;
  state.dbError = null;
  state.dbNote = null;
  // Never show the previous project's slow tier while this one's loads.
  state.slowTier = null;
  state.slowTierError = null;
  state.cdn = null;
  state.cdnError = null;
  state.diskBackup = null;
  state.diskBackupConfirm = null;
  state.diskBackupBusy = false;
  state.diskBackupError = null;
  resetHeldMail();
  resetMail();
  render();
  // Fetch all data in parallel
  loadStatus(project.id);
  loadSecrets(project.id);
  loadDomains(project.id);
  loadDeployments(project.id);
  loadAccessKeys(project.id);
  loadBuckets(project.id);
  loadSlowTier(project.id);
  loadCdn(project.id);
  loadDiskBackup(project.id);
  loadDbKeys(project.id);
  loadDbBackups(project.id);
  loadUsage(project.id);
  loadLogs(project.id);
}

export function setProjectTab(tab) {
  state.projectTab = tab;
  state.error = null;
  state.success = null;
  state.sidebarOpen = false;
  // The one-time secret reveal and inline confirms are tab-local; clear them
  // so a freshly-created secret is never re-surfaced after navigating away.
  state.revealedAccessKey = null;
  state.showCreateAccessKey = false;
  state.revokeKeyConfirm = null;
  // The Database tab's one-time key reveal + inline confirms are tab-local too.
  state.revealedDbKey = null;
  state.showCreateDbKey = false;
  state.revokeDbKeyConfirm = null;
  state.restoreConfirm = null;
  state.dbError = null;
  state.dbNote = null;
  state.diskBackupConfirm = null;
  state.diskBackupError = null;
  resetHeldMail();
  // Drops any secret shown there, and any answer still on its way to the tab left.
  resetMail();
  // Reset the object browser to a fresh bucket list on every tab change so a stale
  // folder view (or a since-deleted bucket) can't linger when returning to Storage.
  state.showCreateBucket = false;
  state.deleteBucketConfirm = null;
  state.deleteObjectConfirm = null;
  state.objError = null;
  state.currentBucket = null;
  state.currentPrefix = "";
  state.objects = [];
  state.prefixes = [];
  state.objToken = null;
  render();
  // Re-fetch the bucket list when entering Storage so it reflects current state.
  if (tab === "storage" && state.currentProject) {
    loadBuckets(state.currentProject.id);
    loadSlowTier(state.currentProject.id);
    loadCdn(state.currentProject.id);
    loadDiskBackup(state.currentProject.id);
  }
  if (tab === "mail" && state.currentProject) {
    loadMail(state.currentProject.id);
    // Export goes into one of them.
    loadBuckets(state.currentProject.id);
  }
  // Re-fetch DB keys + backups + schema when entering the Database tab.
  if (tab === "database" && state.currentProject) {
    loadDbKeys(state.currentProject.id);
    loadDbBackups(state.currentProject.id);
    loadDbSchema(state.currentProject.id);
  }
}

export function loadStatus(projectId) {
  state.statusLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/status").then(function(status) {
    state.projectStatus = status;
    state.statusLoading = false;
    render();
  }).catch(function(e) {
    state.projectStatus = null;
    state.statusLoading = false;
    render();
  });
}

export function loadSecrets(projectId) {
  state.secretsLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/secrets").then(function(secrets) {
    state.secrets = secrets;
    state.secretsLoading = false;
    render();
  }).catch(function(e) {
    state.secretsLoading = false;
    state.error = e.message;
    render();
  });
}

export function addSecret(projectId, key, value) {
  state.error = null;
  state.secretsLoading = true;
  render();
  api("POST", "/projects/" + projectId + "/secrets", { key: key, value: value }).then(function() {
    state.showAddSecret = false;
    state.secretsLoading = false;
    render();
    loadSecrets(projectId);
  }).catch(function(e) {
    state.secretsLoading = false;
    state.error = e.message;
    render();
  });
}

export function deleteSecret(projectId, key) {
  state.error = null;
  state.deleteSecretConfirm = null;
  state.secretsLoading = true;
  render();
  api("DELETE", "/projects/" + projectId + "/secrets/" + encodeURIComponent(key)).then(function() {
    state.secretsLoading = false;
    render();
    loadSecrets(projectId);
  }).catch(function(e) {
    state.secretsLoading = false;
    state.error = e.message;
    render();
  });
}

// --- Object-store access keys (Storage tab) ---

export function loadAccessKeys(projectId) {
  state.accessKeysLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/access-keys").then(function(keys) {
    state.accessKeys = Array.isArray(keys) ? keys : [];
    state.accessKeysLoading = false;
    render();
  }).catch(function(e) {
    state.accessKeysLoading = false;
    state.error = e.message;
    render();
  });
}

export function createAccessKey(projectId, label) {
  state.error = null;
  state.accessKeyBusy = true;
  render();
  api("POST", "/projects/" + projectId + "/access-keys", { label: label }).then(function(key) {
    // The secret is returned exactly once; hold it in state to reveal it.
    state.revealedAccessKey = key;
    state.showCreateAccessKey = false;
    state.accessKeyBusy = false;
    render();
    loadAccessKeys(projectId);
  }).catch(function(e) {
    state.accessKeyBusy = false;
    state.error = e.message;
    render();
  });
}

export function revokeAccessKey(projectId, accessKeyId) {
  state.error = null;
  state.revokeKeyConfirm = null;
  state.accessKeyBusy = true;
  render();
  api("DELETE", "/projects/" + projectId + "/access-keys/" + encodeURIComponent(accessKeyId)).then(function() {
    state.accessKeyBusy = false;
    // If the revealed key was the one just revoked, stop showing its secret.
    if (state.revealedAccessKey && state.revealedAccessKey.access_key_id === accessKeyId) {
      state.revealedAccessKey = null;
    }
    render();
    loadAccessKeys(projectId);
  }).catch(function(e) {
    state.accessKeyBusy = false;
    state.error = e.message;
    render();
  });
}
