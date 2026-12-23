import { createDbBackup, createDbKey, dbHost, restoreDbBackup, revokeDbKey } from "../db-api.js";
import { h } from "../dom.js";
import { fmtBytes, formatDate, formatDateTimeMs } from "../format.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { renderDbQueryPanel, renderDbSchemaPanel, renderDbTablesPanel } from "./db-studio.js";

// Database (managed RhypeDB) — reach-plane keys + backups. Endpoints are on the CONTROL
// API (api(), not objApi()); DB errors render in the tab-local dbError banner.
export function renderDatabaseView(project) {
  var host = dbHost(project);
  var proxyCmd = "jkbase db proxy --project " + project.id;

  // --- DB access-key list ---
  var keyItems = [];
  if (state.dbKeysLoading && state.dbKeys.length === 0) {
    keyItems.push(h("div", { className: "section-desc" }, "Loading keys..."));
  } else if (state.dbKeys.length > 0) {
    keyItems.push(
      h("table", { className: "secret-table" },
        h("tbody", null,
          state.dbKeys.map(function(key) {
            return h("tr", null,
              h("td", { className: "secret-key", style: "font-family: var(--mono); font-size: 12px" }, key.access_key_id),
              h("td", { style: "color: var(--text-dim); font-size: 12px" }, key.label || "(no label)"),
              h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, formatDate(key.created_unix)),
              h("td", { className: "secret-actions" },
                h("button", {
                  className: "btn btn-danger btn-sm",
                  disabled: state.dbKeyBusy ? "disabled" : null,
                  onClick: function() {
                    state.dbNote = null;
                    state.revokeDbKeyConfirm = key.access_key_id;
                    render();
                  },
                }, "Revoke")
              )
            );
          })
        )
      )
    );
  } else if (!state.dbKeysLoading) {
    keyItems.push(h("div", { className: "section-desc" }, "No database keys yet. Create one to connect to your managed database from outside the VM."));
  }

  if (state.revokeDbKeyConfirm) {
    keyItems.push(
      h("div", { className: "secret-delete-confirm" },
        h("div", { className: "secret-delete-confirm-text" },
          "Revoke ",
          h("span", { className: "highlight" }, state.revokeDbKeyConfirm),
          "? Any client or sidecar using this key will immediately lose access."
        ),
        h("div", { className: "secret-delete-confirm-actions" },
          h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
            state.revokeDbKeyConfirm = null;
            render();
          }}, "Cancel"),
          h("button", { className: "btn btn-danger btn-sm", onClick: function() {
            revokeDbKey(project.id, state.revokeDbKeyConfirm);
          }}, "Revoke")
        )
      )
    );
  }

  if (state.showCreateDbKey) {
    keyItems.push(
      h("form", { className: "secret-add-form", onSubmit: function(e) {
        e.preventDefault();
        var input = e.target.querySelector("input");
        var label = input ? input.value.trim() : "";
        createDbKey(project.id, label);
      }},
        h("input", {
          className: "input",
          type: "text",
          placeholder: "label (optional, e.g. ci)",
          autocomplete: "off",
          maxlength: "64",
        }),
        h("button", {
          className: "btn btn-primary btn-sm",
          type: "submit",
          disabled: state.dbKeyBusy ? "disabled" : null,
        }, state.dbKeyBusy ? "Creating..." : "Create"),
        h("button", {
          className: "btn btn-secondary btn-sm",
          type: "button",
          onClick: function() {
            state.showCreateDbKey = false;
            render();
          },
        }, "Cancel")
      )
    );
  }

  // --- One-time secret reveal (shown right after creation) ---
  var revealCard = null;
  if (state.revealedDbKey) {
    var rk = state.revealedDbKey;
    var connectCmd =
      "export JKBASE_DB_ACCESS_KEY_ID=" + rk.access_key_id + "\n" +
      "export JKBASE_DB_SECRET=<SECRET>\n" +
      "jkbase db proxy --project " + project.id + "\n" +
      "# then point @rhypedb/client at 127.0.0.1:4200";
    revealCard = h("div", { className: "token-reveal-card", style: "border-color: var(--warning)" },
      h("div", { className: "token-label", style: "color: var(--warning)" }, "Database secret"),
      h("code", { className: "token-value" }, rk.secret),
      h("button", { className: "copy-btn", onClick: function() {
        navigator.clipboard.writeText(rk.secret);
        this.textContent = "Copied";
        var btn = this;
        setTimeout(function() { btn.textContent = "Copy"; }, 2000);
      }}, "Copy"),
      h("div", { className: "token-warning", style: "color: var(--warning); font-weight: 600" },
        "Copy this now — the secret is not shown again."
      ),
      h("div", { style: "margin-top: 14px" },
        h("div", { className: "token-label" }, "Access key ID"),
        h("code", { className: "code-block", style: "margin-top: 0" }, rk.access_key_id)
      ),
      h("div", { style: "margin-top: 12px" },
        h("div", { className: "token-label" }, "Connect with the sidecar"),
        h("div", { className: "code-block-row" },
          h("code", { className: "code-block", style: "white-space: pre" }, connectCmd),
          h("button", { className: "copy-btn", onClick: function() {
            navigator.clipboard.writeText(connectCmd);
            this.textContent = "Copied";
            var btn = this;
            setTimeout(function() { btn.textContent = "Copy"; }, 2000);
          }}, "Copy")
        )
      ),
      h("button", {
        className: "btn btn-secondary btn-sm",
        style: "margin-top: 14px",
        onClick: function() {
          state.revealedDbKey = null;
          render();
        },
      }, "Done")
    );
  }

  // --- Backups list ---
  var backupItems = [];
  if (state.dbBackupsLoading && state.dbBackups.length === 0) {
    backupItems.push(h("div", { className: "section-desc" }, "Loading backups..."));
  } else if (state.dbBackups.length > 0) {
    backupItems.push(
      h("table", { className: "secret-table" },
        h("tbody", null,
          state.dbBackups.map(function(b) {
            var dot = b.status === "complete" ? "green" : (b.status === "failed" || b.status === "damaged" ? "red" : "yellow");
            return h("tr", null,
              h("td", { className: "secret-key", style: "font-family: var(--mono); font-size: 12px" }, b.backup_id),
              h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, formatDateTimeMs(b.created_at_ms)),
              h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, b.status === "complete" ? fmtBytes(b.size_bytes) : "—"),
              h("td", { style: "font-size: 12px; white-space: nowrap" },
                h("span", { className: "status-dot " + dot, style: "margin-right: 6px" }),
                b.status === "complete" && b.unchecked ? "complete (unchecked)" : b.status
              ),
              h("td", { className: "secret-actions" },
                b.status === "complete"
                  ? h("button", {
                      className: "btn btn-secondary btn-sm",
                      disabled: state.dbBackupBusy ? "disabled" : null,
                      onClick: function() {
                        state.dbNote = null;
                        state.restoreConfirm = b.backup_id;
                        render();
                      },
                    }, "Restore")
                  : null
              )
            );
          })
        )
      )
    );
  } else if (!state.dbBackupsLoading) {
    backupItems.push(h("div", { className: "section-desc" }, "No backups yet. When a managed database is enabled, create one on demand or wait for the nightly backup."));
  }

  if (state.restoreConfirm) {
    backupItems.push(
      h("form", { className: "secret-delete-confirm", style: "flex-direction: column; align-items: stretch", onSubmit: function(e) {
        e.preventDefault();
        var input = e.target.querySelector("input");
        var typed = input ? input.value.trim() : "";
        if (typed !== project.id) {
          state.dbError = "confirmation did not match; restore aborted";
          state.dbNote = null;
          render();
          return;
        }
        restoreDbBackup(project.id, state.restoreConfirm);
      }},
        h("div", { className: "secret-delete-confirm-text" },
          "Restore ",
          h("span", { className: "highlight" }, state.restoreConfirm),
          "? This OVERWRITES the current database and briefly restarts it — it cannot be undone. Type the project id ",
          h("span", { className: "highlight" }, project.id),
          " to confirm."
        ),
        h("input", {
          className: "input input-sm",
          type: "text",
          placeholder: project.id,
          autocomplete: "off",
          style: "margin: 8px 0",
        }),
        h("div", { className: "secret-delete-confirm-actions", style: "justify-content: flex-end" },
          h("button", { className: "btn btn-secondary btn-sm", type: "button", onClick: function() {
            state.restoreConfirm = null;
            render();
          }}, "Cancel"),
          h("button", {
            className: "btn btn-danger btn-sm",
            type: "submit",
            disabled: state.dbBackupBusy ? "disabled" : null,
          }, state.dbBackupBusy ? "Restoring..." : "Restore")
        )
      )
    );
  }

  // --- Studio sub-nav + panel dispatch ---
  var subtabs = [
    { key: "tables",  label: "Tables" },
    { key: "query",   label: "Query" },
    { key: "schema",  label: "Schema" },
    { key: "connect", label: "Connect" },
    { key: "backups", label: "Backups" },
  ];
  var nav = h("div", { className: "db-subnav" },
    subtabs.map(function(t) {
      return h("button", {
        className: "db-subnav-btn" + (state.dbSubTab === t.key ? " active" : ""),
        onClick: function() {
          if (state.dbSubTab === t.key) return;
          state.dbSubTab = t.key;
          state.dbError = null; state.dbNote = null;
          state.dbQueryError = null; state.dbBrowseError = null;
          render();
        },
      }, t.label);
    })
  );

  var body;
  if (state.dbSubTab === "query") {
    body = renderDbQueryPanel(project);
  } else if (state.dbSubTab === "schema") {
    body = renderDbSchemaPanel(project);
  } else if (state.dbSubTab === "tables") {
    body = renderDbTablesPanel(project);
  } else if (state.dbSubTab === "backups") {
    body = h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px" },
          h("div", { className: "card-title", style: "margin-bottom: 0" }, "Backups"),
          h("button", {
            className: "btn btn-secondary btn-sm",
            disabled: state.dbBackupBusy ? "disabled" : null,
            onClick: function() { createDbBackup(project.id); },
          }, state.dbBackupBusy ? "Working..." : "Create backup")
        ),
        h("div", { className: "section-desc", style: "margin-bottom: 10px" },
          "On-demand and nightly snapshots of your managed database, stored off your storage quota. The newest 14 are kept. Restoring overwrites the current database."
        ),
        h("div", null, backupItems)
      )
    );
  } else {
    // connect: reach-plane host + sidecar + keys (the original DB tab content)
    body = h("div", null,
      h("div", { className: "card" },
        h("div", { className: "card-static" },
          h("div", { className: "card-title", style: "margin-bottom: 8px" }, "Managed database"),
          h("div", { className: "section-desc", style: "margin-bottom: 10px" },
            "This project can run a managed RhypeDB co-located with your app. Your app reaches it over loopback automatically; to connect from your own machine or CI, create a database key below and run the reach-plane sidecar. If you haven't enabled a database yet, add a [database] section to jkbase.toml and redeploy."
          ),
          h("div", { className: "token-label" }, "Reach-plane host"),
          h("div", { className: "code-block-row" },
            h("code", { className: "code-block", style: "margin-top: 0" }, host),
            h("button", { className: "copy-btn", onClick: function() {
              navigator.clipboard.writeText(host);
              this.textContent = "Copied";
              var btn = this;
              setTimeout(function() { btn.textContent = "Copy"; }, 2000);
            }}, "Copy")
          ),
          h("div", { className: "token-label", style: "margin-top: 12px" }, "Connect with the sidecar"),
          h("div", { className: "code-block-row" },
            h("code", { className: "code-block", style: "margin-top: 0" }, proxyCmd),
            h("button", { className: "copy-btn", onClick: function() {
              navigator.clipboard.writeText(proxyCmd);
              this.textContent = "Copied";
              var btn = this;
              setTimeout(function() { btn.textContent = "Copy"; }, 2000);
            }}, "Copy")
          )
        )
      ),
      revealCard,
      h("div", { className: "card" },
        h("div", { className: "card-static" },
          h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px" },
            h("div", { className: "card-title", style: "margin-bottom: 0" }, "Database keys"),
            h("button", {
              className: "btn btn-secondary btn-sm",
              disabled: state.showCreateDbKey ? "disabled" : null,
              onClick: function() {
                state.dbNote = null;
                state.showCreateDbKey = true;
                render();
              },
            }, "Create DB key")
          ),
          h("div", null, keyItems)
        )
      )
    );
  }

  return h("div", { className: "feature-content-inner" },
    h("div", { className: "feature-title", style: "margin-bottom: 14px" }, "Database"),
    nav,
    state.dbError ? h("div", { className: "error-banner" }, state.dbError) : null,
    state.dbNote ? h("div", { className: "success-banner" }, state.dbNote) : null,
    body
  );
}

// Empty state when no managed database is deployed (the schema fetch failed with "no managed
// database…"), distinguished from a real transport error.
export function renderDbNoSchema() {
  var msg = state.dbSchemaError || "";
  var noDb = /no managed database/i.test(msg);
  return h("div", { className: "card" },
    h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 8px" }, noDb ? "No managed database" : "Database unavailable"),
      h("div", { className: "section-desc" },
        noDb
          ? "This project has no managed database yet. Add a [database] section to your jkbase.toml (pointing at a schema .rhype file) and redeploy — then the query tools, schema editor, and data browser light up here."
          : ("Couldn't reach the database: " + msg)
      )
    )
  );
}
