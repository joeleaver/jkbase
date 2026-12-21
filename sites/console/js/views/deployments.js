import { restartServer, rollbackTo } from "../deployments-api.js";
import { h } from "../dom.js";
import { formatTimestamp, humanAge } from "../format.js";
import { loadLogs, toggleLogsFollow } from "../logs.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Deployments
export function renderDeploymentsView(project) {
  var rows = state.deployments.map(function(d) {
    var actions;
    if (d.active) {
      actions = h("span", { className: "badge badge-active" }, "active");
    } else if (state.rollbackConfirm === d.version) {
      actions = h("div", { className: "domain-actions" },
        h("button", {
          className: "btn btn-secondary btn-sm",
          onClick: function() { state.rollbackConfirm = null; render(); },
        }, "Cancel"),
        h("button", {
          className: "btn btn-primary btn-sm",
          disabled: state.rollbackBusy ? "disabled" : null,
          onClick: function() { rollbackTo(project.id, d.version); },
        }, state.rollbackBusy ? "Rolling back..." : "Confirm rollback")
      );
    } else {
      actions = h("button", {
        className: "btn btn-secondary btn-sm",
        onClick: function() { state.rollbackConfirm = d.version; render(); },
      }, "Roll back");
    }
    return h("div", { className: "deploy-item" },
      h("span", { className: "deploy-version" }, "v" + d.version),
      h("span", { className: "deploy-time" }, humanAge(d.created_at)),
      h("span", { className: "deploy-spacer" }),
      actions
    );
  });

  var body;
  if (state.deploymentsLoading && !state.deployments.length) {
    body = h("div", { className: "domain-hint" }, "Loading deployments...");
  } else if (!rows.length) {
    body = h("div", { className: "empty-state" },
      h("div", { className: "empty-state-title" }, "No deployments yet"),
      h("div", { className: "empty-state-desc" }, "Run jkbase deploy to create your first version.")
    );
  } else {
    body = rows;
  }

  // Restart re-injects current secrets and relaunches the running server WITHOUT
  // a rebuild — the lightweight way to apply a changed secret. Only meaningful
  // once something is live.
  var hasLive = state.deployments.some(function(d) { return d.active; });
  var restartAction;
  if (!hasLive) {
    restartAction = null;
  } else if (state.restartConfirm) {
    restartAction = h("div", { className: "domain-actions" },
      h("button", {
        className: "btn btn-secondary btn-sm",
        onClick: function() { state.restartConfirm = false; render(); },
      }, "Cancel"),
      h("button", {
        className: "btn btn-primary btn-sm",
        disabled: state.restartBusy ? "disabled" : null,
        onClick: function() { restartServer(project.id); },
      }, state.restartBusy ? "Restarting..." : "Confirm restart")
    );
  } else {
    restartAction = h("button", {
      className: "btn btn-secondary btn-sm",
      onClick: function() { state.restartConfirm = true; render(); },
    }, "Restart server");
  }

  return h("div", { className: "feature-content-inner" },
    state.error ? h("div", { className: "error-banner" }, state.error) : null,
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { style: "display: flex; align-items: flex-start; justify-content: space-between; gap: 12px" },
          h("div", null,
            h("div", { className: "card-title", style: "margin-bottom: 6px" }, "Deployment history"),
            h("div", { className: "section-desc", style: "margin-bottom: 6px" },
              "Each deploy is an immutable version. Roll back to instantly repoint the live version, " +
              "or restart to re-inject changed secrets without a rebuild."
            )
          ),
          restartAction
        ),
        body
      )
    )
  );
}

// Functions
export function renderFunctionsView(project) {
  var status = state.projectStatus;
  var functions = status ? (status.functions_loaded || []) : [];

  return h("div", { className: "feature-content-inner" },

    state.statusLoading
      ? h("div", { className: "loading" }, "Loading functions...")
      : functions.length > 0
        ? h("div", null,
            h("div", { className: "section-desc", style: "margin-bottom: 16px" },
              String(functions.length) + " function" + (functions.length !== 1 ? "s" : "") + " loaded. Functions are deployed via the CLI and cannot be managed from the console."
            ),
            functions.map(function(name) {
              return h("div", { className: "function-item" },
                h("span", { className: "function-name" }, name),
                h("span", { className: "function-route" }, "/functions/" + name)
              );
            })
          )
        : h("div", { className: "empty-state" },
            h("div", { className: "empty-state-title" }, "No functions deployed"),
            h("div", { className: "empty-state-desc" },
              "Functions are JavaScript modules that run on the server. Add a functions directory to your project and deploy with the CLI to see them here."
            ),
            h("code", { className: "code-block", style: "max-width: 360px; margin: 16px auto 0; text-align: left" },
              "# functions/hello.js\nexport default function(req) {\n  return { message: \"hello\" };\n}"
            )
          )
  );
}

// Servers
export function renderServersView(project) {
  var status = state.projectStatus;
  var servers = status ? (status.servers || []) : [];

  return h("div", { className: "feature-content-inner" },

    state.statusLoading
      ? h("div", { className: "loading" }, "Loading servers...")
      : servers.length > 0
        ? h("div", null,
            h("div", { className: "section-desc", style: "margin-bottom: 16px" },
              String(servers.length) + " server container" + (servers.length !== 1 ? "s" : "")
            ),
            h("div", { className: "server-logs-toolbar", style: "margin-bottom: 16px" },
              h("button", {
                className: "btn btn-sm " + (state.logsFollow ? "btn-primary" : "btn-secondary"),
                onClick: function() { toggleLogsFollow(project.id); },
              }, state.logsFollow ? "● Following" : "Follow logs"),
              h("button", {
                className: "btn btn-secondary btn-sm",
                disabled: state.logsLoading ? "disabled" : null,
                onClick: function() { loadLogs(project.id); },
              }, state.logsLoading ? "Loading..." : "Refresh"),
              h("label", { className: "server-logs-label", style: "margin-left: 8px" }, "Lines"),
              h("select", {
                className: "btn btn-secondary btn-sm",
                onChange: function(e) {
                  state.logsLimit = parseInt(e.target.value, 10) || 200;
                  loadLogs(project.id);
                },
              },
                [100, 200, 500, 1000].map(function(n) {
                  return h("option",
                    n === state.logsLimit ? { value: String(n), selected: "selected" } : { value: String(n) },
                    String(n));
                })
              ),
              h("button", {
                className: "btn btn-sm " + (state.logsErrorsOnly ? "btn-primary" : "btn-secondary"),
                style: "margin-left: 8px",
                onClick: function() { state.logsErrorsOnly = !state.logsErrorsOnly; render(); },
              }, "Errors only")
            ),
            servers.map(function(server) {
              // Filter logs for this server (and optionally to stderr only)
              var serverLogs = state.logs.filter(function(log) {
                if (log.server !== server.name) return false;
                if (state.logsErrorsOnly && log.stream !== "stderr") return false;
                return true;
              });

              return h("div", { className: "server-card" },
                h("div", { className: "server-card-header" },
                  h("span", { className: "server-name" }, server.name),
                  h("span", { className: "server-port" }, ":" + server.port),
                  h("div", { className: "server-badges" },
                    h("span", { className: "server-badge" },
                      h("span", { className: "status-dot " + (server.running ? "green" : "red") }),
                      server.running ? "running" : "stopped"
                    ),
                    h("span", { className: "server-badge" },
                      h("span", { className: "status-dot " + (server.healthy ? "green" : server.healthy === false ? "red" : "yellow") }),
                      server.healthy ? "healthy" : server.healthy === false ? "unhealthy" : "unknown"
                    )
                  )
                ),
                h("div", { className: "server-logs-area" },
                  h("div", { className: "server-logs-toolbar" },
                    h("span", { className: "server-logs-label" }, "Logs")
                  ),
                  serverLogs.length > 0
                    ? h("div", { className: "log-container" },
                        serverLogs.map(function(entry) {
                          var streamClass = entry.stream === "stderr" ? "log-stream-stderr" : "log-stream-stdout";
                          return h("div", { className: "log-line" },
                            h("span", { className: "log-ts" }, "[" + formatTimestamp(entry.timestamp) + "] "),
                            h("span", { className: streamClass }, entry.line)
                          );
                        })
                      )
                    : h("div", { className: "log-empty" }, "No logs for this server.")
                )
              );
            })
          )
        : h("div", { className: "empty-state" },
            h("div", { className: "empty-state-title" }, "No server containers"),
            h("div", { className: "empty-state-desc" },
              "Servers are long-running processes defined in your jkbase.toml. They get their own port, health checks, and log streams. Deploy with the CLI to see them here."
            ),
            h("code", { className: "code-block", style: "max-width: 360px; margin: 16px auto 0; text-align: left" },
              "[[servers]]\nname = \"api\"\ncommand = \"node server.js\"\nport = 3000"
            )
          )
  );
}
