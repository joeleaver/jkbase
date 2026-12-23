import { api } from "./api.js";
import { render } from "./render.js";
import { API, state } from "./state.js";

// --- Managed-DB reach-plane keys + backups (Database tab) ---
//
// All of these hit the CONTROL API (api.<domain>) via api() — NOT the object store.
// Feedback is tab-local: errors in `dbError`, success notes in `dbNote` (never the global
// banner), so nothing bleeds onto other tabs or lingers past its context. The two are
// mutually exclusive — every mutator clears both up front, then sets at most one.

export function loadDbKeys(projectId) {
  state.dbKeysLoading = true;
  render();
  api("GET", "/projects/" + projectId + "/db-keys").then(function(keys) {
    state.dbKeys = Array.isArray(keys) ? keys : [];
    state.dbKeysLoading = false;
    render();
  }).catch(function(e) {
    state.dbKeysLoading = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

export function createDbKey(projectId, label) {
  // Mirror the server rule (issue_db_key): label <= 64 chars, no control characters —
  // validated here for a fast local error instead of a round-trip 400.
  if (label && (label.length > 64 || /[\x00-\x1f\x7f]/.test(label))) {
    state.dbError = "label must be <= 64 chars and contain no control characters";
    state.dbNote = null;
    render();
    return;
  }
  state.dbError = null;
  state.dbNote = null;
  state.dbKeyBusy = true;
  render();
  api("POST", "/projects/" + projectId + "/db-keys", { label: label }).then(function(key) {
    // The secret is returned exactly once; hold it in state to reveal it.
    state.revealedDbKey = key;
    state.showCreateDbKey = false;
    state.dbKeyBusy = false;
    render();
    loadDbKeys(projectId);
  }).catch(function(e) {
    state.dbKeyBusy = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

export function revokeDbKey(projectId, accessKeyId) {
  state.dbError = null;
  state.dbNote = null;
  state.revokeDbKeyConfirm = null;
  state.dbKeyBusy = true;
  render();
  api("DELETE", "/projects/" + projectId + "/db-keys/" + encodeURIComponent(accessKeyId)).then(function() {
    state.dbKeyBusy = false;
    // If the revealed key was the one just revoked, stop showing its secret.
    if (state.revealedDbKey && state.revealedDbKey.access_key_id === accessKeyId) {
      state.revealedDbKey = null;
    }
    render();
    loadDbKeys(projectId);
  }).catch(function(e) {
    state.dbKeyBusy = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

// `silent` skips the leading re-render (used by the poll loop so a background refresh
// never rebuilds the DOM out from under a focused input).
export function loadDbBackups(projectId, silent) {
  state.dbBackupsLoading = true;
  if (!silent) render();
  api("GET", "/projects/" + projectId + "/db/backups").then(function(backups) {
    state.dbBackups = Array.isArray(backups) ? backups : [];
    state.dbBackupsLoading = false;
    render();
  }).catch(function(e) {
    state.dbBackupsLoading = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

export function createDbBackup(projectId) {
  state.dbError = null;
  state.dbNote = null;
  state.dbBackupBusy = true;
  render();
  // Fire-and-forget: the POST returns a `pending` row immediately and the backup runs
  // server-side. Reload the list; the poll loop then advances it to complete/failed.
  api("POST", "/projects/" + projectId + "/db/backups").then(function() {
    state.dbBackupBusy = false;
    render();
    loadDbBackups(projectId);
  }).catch(function(e) {
    state.dbBackupBusy = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

export function restoreDbBackup(projectId, backupId) {
  state.dbError = null;
  state.dbNote = null;
  state.restoreConfirm = null;
  state.dbBackupBusy = true;
  render();
  // Destructive + async: the server pushes the snapshot into the guest and the DB
  // restarts. The 202 only means the restore was dispatched, not that it's back.
  api("POST", "/projects/" + projectId + "/db/restore", { backup_id: backupId }).then(function() {
    state.dbBackupBusy = false;
    state.dbNote = "Restore of " + backupId + " started — the database will briefly restart. `jkbase db backups` says how it ended.";
    render();
    loadDbBackups(projectId);
  }).catch(function(e) {
    state.dbBackupBusy = false;
    state.dbError = e.message;
    state.dbNote = null;
    render();
  });
}

// Poll quietly while a backup is still `pending` so its row flips to complete/failed
// without a manual refresh (mirrors startDomainPollLoop). Skips the reload while a
// create/restore form is open, since render() rebuilds the whole DOM and would wipe the
// user's in-progress typing (notably the destructive restore's type-to-confirm field).
export function startDbBackupPollLoop() {
  setInterval(function() {
    if (state.view === "console" &&
        state.projectTab === "database" &&
        state.currentProject &&
        !state.showCreateDbKey &&
        !state.restoreConfirm &&
        state.dbBackups.some(function(b) { return b.status === "pending"; })) {
      loadDbBackups(state.currentProject.id, true);
    }
  }, 8000);
}

// The managed-DB reach-plane host for a project: <project>.db.<domain>, derived from the
// API host the same way storageEndpoint() derives storage.<domain>. This is what the
// `jkbase db proxy` sidecar (and a TLS-capable client) connects to on :443.
export function dbHost(project) {
  try {
    var host = new URL(API).host.replace(/^api\./, "");
    return project.id + ".db." + host;
  } catch (e) {
    return project.id + ".db.jkbase.app";
  }
}

// --- Studio: query / schema / data browser / schema editor (CONTROL API DB proxy) ---

// GET /db/schema -> introspection {types, sdl}. A "no managed database" error is EXPECTED for
// a project without [database]; we keep it in dbSchemaError (drives the empty state) rather
// than the global banner.
export function loadDbSchema(projectId) {
  state.dbSchemaLoading = true;
  state.dbSchemaError = null;
  render();
  api("GET", "/projects/" + projectId + "/db/schema").then(function(schema) {
    state.dbSchema = schema;
    state.dbSchemaLoading = false;
    render();
  }).catch(function(e) {
    state.dbSchema = null;
    state.dbSchemaError = e.message;
    state.dbSchemaLoading = false;
    render();
  });
}

// POST /db/query {query} -> engine result. A 4xx (parse / governor) rides back as e.message.
export function runDbQuery(projectId, query) {
  if (!query || !query.trim()) return;
  state.dbQueryRunning = true;
  state.dbQueryError = null;
  render();
  api("POST", "/projects/" + projectId + "/db/query", { query: query }).then(function(result) {
    state.dbQueryResult = result;
    state.dbQueryError = null;
    state.dbQueryRunning = false;
    render();
  }).catch(function(e) {
    state.dbQueryResult = null;
    state.dbQueryError = e.message;
    state.dbQueryRunning = false;
    render();
  });
}

export var DB_BROWSE_PAGE = 50;
// Data browser: page a type via `Type.offset(N).limit(P)`. A large UNINDEXED type is refused
// fail-closed by the engine governor — surfaced in dbBrowseError with guidance (filter on an
// @indexed field in the Query tab).
export function loadDbBrowse(projectId, typeName, offset) {
  state.dbBrowseType = typeName;
  state.dbBrowseOffset = offset;
  state.dbBrowseLoading = true;
  state.dbBrowseError = null;
  render();
  var q = typeName + ".offset(" + offset + ").limit(" + DB_BROWSE_PAGE + ")";
  api("POST", "/projects/" + projectId + "/db/query", { query: q }).then(function(result) {
    state.dbBrowseRows = (result && result.objects) || [];
    state.dbBrowseLoading = false;
    render();
  }).catch(function(e) {
    state.dbBrowseRows = null;
    state.dbBrowseError = e.message;
    state.dbBrowseLoading = false;
    render();
  });
}

// POST /db/schema {sdl} -> schema-only redeploy. The DB briefly restarts; on success we
// re-introspect after a short delay so the view reflects the new schema.
export function saveDbSchema(projectId, sdl) {
  state.dbSchemaSaving = true;
  state.dbError = null;
  state.dbNote = null;
  render();
  api("POST", "/projects/" + projectId + "/db/schema", { sdl: sdl }).then(function() {
    state.dbSchemaSaving = false;
    state.dbSchemaEdit = null;
    state.dbNote = "Schema update deploying — the database will briefly restart.";
    render();
    setTimeout(function() {
      if (state.currentProject && state.currentProject.id === projectId) loadDbSchema(projectId);
    }, 4000);
  }).catch(function(e) {
    state.dbSchemaSaving = false;
    state.dbError = e.message;
    render();
  });
}

// Render a JSON field value compactly for a table cell.
export function dbCellText(v) {
  if (v == null) return "";
  if (typeof v === "string") return v;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  try { return JSON.stringify(v); } catch (e) { return String(v); }
}
