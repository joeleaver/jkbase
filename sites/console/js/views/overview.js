import { h } from "../dom.js";
import { setProjectTab } from "../project.js";
import { state } from "../state.js";

// --- Feature Views ---

// Overview
export function renderOverviewView(project) {
  var deployed = project.current_version != null;
  var status = state.projectStatus;

  var functionsCount = 0;
  var serversCount = 0;
  if (status) {
    functionsCount = (status.functions_loaded || []).length;
    serversCount = (status.servers || []).length;
  }
  var secretsCount = state.secrets.length;
  // Exclude the project's primary subdomain (host === project id) from the count.
  var domainsCount = state.domains.filter(function(d) {
    return d && d.host && d.host !== project.id;
  }).length;

  return h("div", { className: "feature-content-inner" },

    // Quick stats
    h("div", { className: "overview-stats" },
      h("div", { className: "stat-card" },
        h("div", { className: "stat-value" }, String(functionsCount)),
        h("div", { className: "stat-label" }, "Functions")
      ),
      h("div", { className: "stat-card" },
        h("div", { className: "stat-value" }, String(serversCount)),
        h("div", { className: "stat-label" }, "Servers")
      ),
      h("div", { className: "stat-card" },
        h("div", { className: "stat-value" }, String(secretsCount)),
        h("div", { className: "stat-label" }, "Secrets")
      ),
      h("div", { className: "stat-card" },
        h("div", { className: "stat-value" }, String(domainsCount)),
        h("div", { className: "stat-label" }, "Domain Aliases")
      )
    ),

    // Deploy status
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 12px" }, "Deploy Status"),
        h("div", { style: "display: flex; align-items: center; gap: 8px; margin-bottom: 14px" },
          h("span", { className: "status-dot " + (deployed ? "green" : "yellow") }),
          h("span", { style: "font-size: 13px" },
            deployed ? "Deployed v" + project.current_version : "Not deployed"
          )
        ),
        h("div", { className: "section-desc" }, "Deploy or update from your terminal:"),
        h("div", { className: "code-block-row" },
          h("code", { className: "code-block" }, "cd your-project && jkbase deploy"),
          h("button", { className: "copy-btn", onClick: function() {
            navigator.clipboard.writeText("cd your-project && jkbase deploy");
            this.textContent = "Copied";
            var btn = this;
            setTimeout(function() { btn.textContent = "Copy"; }, 2000);
          }}, "Copy")
        )
      )
    ),

    // VM Status
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 12px" },
          "VM Status",
          state.statusLoading
            ? h("span", { style: "font-size: 12px; color: var(--text-dim); font-weight: 400; margin-left: 8px" }, "loading...")
            : null
        ),
        status
          ? h("div", { className: "vm-status-grid" },
              h("div", { className: "vm-status-row" },
                h("span", { className: "vm-status-label" }, "Status"),
                h("span", { className: "vm-status-value", style: "display: flex; align-items: center; gap: 6px" },
                  h("span", { className: "status-dot " + (status.status === "running" ? "green" : status.status === "stopped" ? "red" : "yellow") }),
                  status.status || "unknown"
                )
              ),
              status.pid != null
                ? h("div", { className: "vm-status-row" },
                    h("span", { className: "vm-status-label" }, "PID"),
                    h("span", { className: "vm-status-value" }, String(status.pid))
                  )
                : null,
              status.serve_dir != null
                ? h("div", { className: "vm-status-row" },
                    h("span", { className: "vm-status-label" }, "Serve Dir"),
                    h("span", { className: "vm-status-value" }, status.serve_dir)
                  )
                : null,
              h("div", { className: "vm-status-row" },
                h("span", { className: "vm-status-label" }, "Functions"),
                h("span", { className: "vm-status-value" }, String(functionsCount) + " loaded")
              ),
              h("div", { className: "vm-status-row" },
                h("span", { className: "vm-status-label" }, "Servers"),
                h("span", { className: "vm-status-value" }, String(serversCount) + " running")
              )
            )
          : !state.statusLoading
            ? h("div", { className: "section-desc" }, "Status unavailable. The project may not be deployed yet.")
            : null
      )
    )
  );
}

// Hosting
export function renderHostingView(project) {
  var primaryUrl = project.url
    ? h("div", { className: "hosting-row" },
        h("span", { className: "hosting-label" }, "Primary"),
        h("a", {
          className: "hosting-url",
          href: project.url,
          target: "_blank",
          rel: "noopener",
        }, project.url.replace("https://", ""))
      )
    : h("div", { className: "hosting-row dim" },
        h("span", { className: "hosting-label" }, "Primary"),
        h("span", null, project.id + ".jkbase.app (not deployed)")
      );

  return h("div", { className: "feature-content-inner" },
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 14px" }, "Hosting"),
        primaryUrl,
        h("div", { className: "domain-hint" },
          "Manage subdomains and custom domains in the ",
          h("a", {
            className: "hosting-url",
            href: "#",
            onClick: function(e) { e.preventDefault(); setProjectTab("domains"); },
          }, "Domains"),
          " tab."
        )
      )
    ),

    h("div", { className: "hosting-info" },
      h("div", { className: "hosting-info-title" }, "Multi-site hosting"),
      h("div", { className: "hosting-info-desc" },
        "Serve multiple sites from one project by declaring them in jkbase.toml. " +
        "Bind each site to a subdomain or custom domain (or a path prefix), then attach the domain in the Domains tab."
      ),
      h("code", { className: "code-block", style: "margin-top: 0" },
        "[hosting]\npublic = \"./public\"\n\n[sites.docs]\npublic = \"./docs\"\ndomain = \"docs\"            # docs.jkbase.app\n\n[sites.blog]\npublic = \"./blog\"\ndomain = \"blog.example.com\"  # custom domain"
      )
    )
  );
}
