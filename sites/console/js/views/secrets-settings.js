import { deleteProject } from "../api.js";
import { h } from "../dom.js";
import { addSecret, deleteSecret } from "../project.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Secrets
export function renderSecretsView(project) {
  var items = [];

  if (state.secretsLoading && state.secrets.length === 0) {
    items.push(h("div", { className: "section-desc" }, "Loading secrets..."));
  } else if (state.secrets.length > 0) {
    items.push(
      h("table", { className: "secret-table" },
        h("tbody", null,
          state.secrets.map(function(secret) {
            return h("tr", null,
              h("td", { className: "secret-key" }, secret.key),
              h("td", { className: "secret-actions" },
                h("button", {
                  className: "btn-icon",
                  title: "Delete secret",
                  disabled: state.secretsLoading ? "disabled" : null,
                  onClick: function() {
                    state.deleteSecretConfirm = secret.key;
                    render();
                  },
                }, "x")
              )
            );
          })
        )
      )
    );
  } else if (!state.secretsLoading) {
    items.push(h("div", { className: "section-desc" }, "No secrets configured."));
  }

  if (state.deleteSecretConfirm) {
    items.push(
      h("div", { className: "secret-delete-confirm" },
        h("div", { className: "secret-delete-confirm-text" },
          "Delete ",
          h("span", { className: "highlight" }, state.deleteSecretConfirm),
          "?"
        ),
        h("div", { className: "secret-delete-confirm-actions" },
          h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
            state.deleteSecretConfirm = null;
            render();
          }}, "Cancel"),
          h("button", { className: "btn btn-danger btn-sm", onClick: function() {
            deleteSecret(project.id, state.deleteSecretConfirm);
          }}, "Delete")
        )
      )
    );
  }

  if (state.showAddSecret) {
    items.push(
      h("form", { className: "secret-add-form", onSubmit: function(e) {
        e.preventDefault();
        var inputs = e.target.querySelectorAll("input");
        var key = inputs[0].value.trim();
        var value = inputs[1].value;
        if (key && value) addSecret(project.id, key, value);
      }},
        h("input", {
          className: "input",
          type: "text",
          placeholder: "KEY_NAME",
          required: "required",
          autocomplete: "off",
        }),
        h("input", {
          className: "input",
          type: "text",
          placeholder: "secret value",
          required: "required",
          autocomplete: "off",
        }),
        h("button", {
          className: "btn btn-primary btn-sm",
          type: "submit",
          disabled: state.secretsLoading ? "disabled" : null,
        }, state.secretsLoading ? "Saving..." : "Save"),
        h("button", {
          className: "btn btn-secondary btn-sm",
          type: "button",
          onClick: function() {
            state.showAddSecret = false;
            render();
          },
        }, "Cancel")
      )
    );
  }

  return h("div", { className: "feature-content-inner" },
    h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 20px" },
      h("div", { className: "feature-title", style: "margin-bottom: 0" }, "Secrets"),
      h("button", {
        className: "btn btn-secondary btn-sm",
        onClick: function() {
          state.showAddSecret = true;
          render();
        },
      }, "Add Secret")
    ),
    state.error ? h("div", { className: "error-banner" }, state.error) : null,

    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", null, items)
      )
    )
  );
}

// Settings
export function renderSettingsView(project) {
  return h("div", { className: "feature-content-inner" },
    state.error ? h("div", { className: "error-banner" }, state.error) : null,

    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "settings-field" },
          h("div", { className: "settings-label" }, "Project ID"),
          h("div", { className: "settings-value" }, project.id)
        ),
        h("div", { className: "settings-field", style: "margin-bottom: 0" },
          h("div", { className: "settings-label" }, "Project Name"),
          h("div", { className: "settings-value" }, project.name)
        )
      )
    ),

    renderDangerZone(project)
  );
}

// The server refused: the project has mailboxes. Its answer to "sure?" wasn't about them.
function mailToo(project) {
  var n = state.deleteMail.mailboxes;
  var has = n == null ? "mailboxes" : n === 1 ? "1 mailbox" : n + " mailboxes";
  return h("div", { className: "danger-zone-confirm", role: "alert" },
    h("div", { className: "danger-zone-confirm-text" },
      "Nothing was deleted yet. This project has " + has + ". Deleting the project deletes ALL mail " +
      "in them too, for good."),
    h("div", { className: "danger-zone-confirm-actions" },
      h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
        state.deleteMail = null;
        render();
      }}, "Cancel"),
      h("button", {
        className: "btn btn-danger-fill btn-sm",
        onClick: function() { deleteProject(project.id, true); },
      }, "Delete the project and its mail")));
}

export function renderDangerZone(project) {
  return h("div", { className: "danger-zone" },
    h("div", { className: "danger-zone-title" }, "Delete this project"),
    h("div", { className: "danger-zone-desc" },
      "Permanently delete ", h("span", { className: "highlight" }, project.name),
      " and all associated deployments, secrets, and logs. This action cannot be undone."
    ),
    state.deleteMail ? mailToo(project) : !state.deleteConfirm
      ? h("button", {
          className: "btn btn-danger",
          onClick: function() {
            state.deleteConfirm = true;
            render();
          },
        }, "Delete Project")
      : h("div", { className: "danger-zone-confirm" },
          h("div", { className: "danger-zone-confirm-text" },
            "Are you sure? This will permanently remove all data for this project."
          ),
          h("div", { className: "danger-zone-confirm-actions" },
            h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
              state.deleteConfirm = false;
              render();
            }}, "Cancel"),
            h("button", {
              className: "btn btn-danger-fill btn-sm",
              disabled: state.loading ? "disabled" : null,
              onClick: function() {
                deleteProject(project.id);
              },
            }, state.loading ? "Deleting..." : "Confirm Delete")
          )
        )
  );
}
