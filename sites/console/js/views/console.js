import { h } from "../dom.js";
import { featureNavItems, renderProfileIcon, renderSidebar } from "../shell.js";
import { state } from "../state.js";
import { renderNewProjectModal, renderOnboarding } from "./auth.js";
import { renderDatabaseView } from "./database.js";
import { renderDeploymentsView, renderFunctionsView, renderServersView } from "./deployments.js";
import { renderDomainsView } from "./domains.js";
import { renderMailView } from "./mail.js";
import { renderHostingView, renderOverviewView } from "./overview.js";
import { renderSecretsView, renderSettingsView } from "./secrets-settings.js";
import { renderStorageView } from "./storage.js";
import { renderUsageView } from "./usage.js";

export function renderFeatureContent(project) {
  switch (state.projectTab) {
    case "overview":    return renderOverviewView(project);
    case "usage":       return renderUsageView(project);
    case "hosting":     return renderHostingView(project);
    case "domains":     return renderDomainsView(project);
    case "functions":   return renderFunctionsView(project);
    case "servers":     return renderServersView(project);
    case "deployments": return renderDeploymentsView(project);
    case "storage":     return renderStorageView(project);
    case "database":    return renderDatabaseView(project);
    case "mail":        return renderMailView(project);
    case "secrets":     return renderSecretsView(project);
    case "settings":    return renderSettingsView(project);
    default:            return renderOverviewView(project);
  }
}

export function getTabLabel() {
  for (var i = 0; i < featureNavItems.length; i++) {
    if (featureNavItems[i].key === state.projectTab) return featureNavItems[i].label;
  }
  return "Overview";
}

// --- Console View (main app view) ---

export function renderConsoleView() {
  var project = state.currentProject;
  var topbarTitle;
  var topbarActions;
  var mainContent;

  if (project) {
    // Project selected: show feature view
    topbarTitle = h("div", { className: "topbar-title" },
      h("span", { style: "color: var(--text-dim); font-weight: 400" }, project.name),
      h("span", { style: "color: var(--text-dim); font-weight: 400; margin: 0 4px" }, "/"),
      getTabLabel()
    );
    topbarActions = h("div", { className: "topbar-actions" },
      project.url
        ? h("a", {
            className: "project-url-link",
            href: project.url,
            target: "_blank",
            rel: "noopener",
            style: "font-size: 12px",
          }, project.url.replace("https://", ""))
        : null,
      renderProfileIcon()
    );
    mainContent = h("div", { className: "feature-content" },
      renderFeatureContent(project)
    );
  } else {
    // No project selected: show onboarding or loading
    topbarTitle = h("div", { className: "topbar-title" }, "Projects");
    topbarActions = h("div", { className: "topbar-actions" },
      renderProfileIcon()
    );
    mainContent = h("div", { className: "content" },
      state.success ? h("div", { className: "success-banner" }, state.success) : null,
      state.error ? h("div", { className: "error-banner" }, state.error) : null,
      state.loading
        ? h("div", { className: "loading" }, "Loading...")
        : renderOnboarding()
    );
  }

  return h("div", { className: "app-layout" },
    renderSidebar(),
    h("div", { className: "main-area" },
      h("div", { className: "topbar" },
        topbarTitle,
        topbarActions
      ),
      mainContent
    ),
    state.showNewProjectModal ? renderNewProjectModal() : null
  );
}
