import { loadProjects, logout } from "./api.js";
import { h } from "./dom.js";
import { openProject, setProjectTab } from "./project.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Navigation helpers ---

export function navTo(view) {
  state.view = view;
  state.error = null;
  state.success = null;
  state.sidebarOpen = false;
  state.dropdownOpen = false;
  if (view === "console") {
    render();
    if (state.projects.length === 0) {
      loadProjects();
    }
  } else if (view === "account") {
    state.accountError = null;
    state.accountSuccess = null;
    state.revealedToken = null;
    render();
  } else {
    render();
  }
}

export function getUserInitial() {
  if (state.email) {
    return state.email.charAt(0).toUpperCase();
  }
  return "?";
}

// --- Sidebar feature nav items ---

export var featureNavItems = [
  { key: "overview",   label: "Overview",    icon: "#" },
  { key: "hosting",    label: "Hosting",     icon: "@" },
  { key: "domains",    label: "Domains",     icon: "~" },
  { key: "functions",  label: "Functions",   icon: "f" },
  { key: "servers",    label: "Servers",     icon: ">" },
  { key: "deployments",label: "Deployments", icon: "^" },
  { key: "storage",    label: "Storage",     icon: "&" },
  { key: "database",   label: "Database",    icon: ":" },
  { key: "mail",       label: "Mail",        icon: "=", hidden: function() { return !state.mailboxesOn; } },
  { key: "usage",      label: "Usage",       icon: "$" },
  { key: "secrets",    label: "Secrets",     icon: "*" },
  { key: "settings",   label: "Settings",    icon: "%" },
];

// --- Close dropdown on outside click ---

export function handleGlobalClick(e) {
  if (!state.dropdownOpen) return;
  var selector = document.querySelector(".project-selector");
  if (selector && !selector.contains(e.target)) {
    state.dropdownOpen = false;
    render();
  }
}

document.addEventListener("click", handleGlobalClick);

// --- Sidebar ---

export function renderProjectDropdown() {
  var items = state.projects.map(function(project) {
    var isActive = state.currentProject && state.currentProject.id === project.id;
    var deployed = project.current_version != null;
    return h("button", {
      className: "project-dropdown-item" + (isActive ? " active" : ""),
      onClick: function(e) {
        e.stopPropagation();
        openProject(project);
      },
    },
      h("span", { className: "project-dropdown-item-name" }, project.name),
      h("span", {
        className: "project-dropdown-badge" + (deployed ? " deployed" : ""),
      }, deployed ? "v" + project.current_version : "--")
    );
  });

  return h("div", { className: "project-dropdown" },
    items,
    state.projects.length > 0 ? h("div", { className: "project-dropdown-divider" }) : null,
    h("button", {
      className: "project-dropdown-new",
      onClick: function(e) {
        e.stopPropagation();
        state.dropdownOpen = false;
        state.showNewProjectModal = true;
        state.error = null;
        render();
      },
    }, "+ New Project")
  );
}

export function renderSidebar() {
  var projectName = state.currentProject ? state.currentProject.name : null;

  var featureNav = null;
  if (state.currentProject) {
    featureNav = h("nav", { className: "sidebar-nav" },
      featureNavItems.filter(function(item) {
        return !item.hidden || !item.hidden();
      }).map(function(item) {
        return h("button", {
          className: "sidebar-nav-item" + (state.projectTab === item.key ? " active" : ""),
          onClick: function() { setProjectTab(item.key); },
        },
          h("span", { className: "sidebar-nav-icon" }, item.icon),
          item.label
        );
      })
    );
  } else {
    featureNav = h("div", { className: "sidebar-nav" },
      h("div", { className: "sidebar-empty-prompt" },
        state.projects.length > 0
          ? "Select a project to get started."
          : state.loading
            ? "Loading projects..."
            : "No projects yet. Create one to get started."
      )
    );
  }

  return h("div", null,
    h("div", {
      className: "sidebar-overlay" + (state.sidebarOpen ? " open" : ""),
      onClick: function() {
        state.sidebarOpen = false;
        state.dropdownOpen = false;
        render();
      },
    }),
    h("button", {
      className: "hamburger",
      onClick: function() {
        state.sidebarOpen = !state.sidebarOpen;
        render();
      },
      "aria-label": "Toggle menu",
    }, "="),
    h("aside", { className: "sidebar" + (state.sidebarOpen ? " open" : "") },
      h("div", { className: "sidebar-brand" },
        h("span", { className: "sidebar-brand-dot" }),
        h("span", { className: "sidebar-brand-text" }, "jkbase")
      ),

      // Project selector dropdown
      h("div", { className: "project-selector" },
        h("button", {
          className: "project-selector-trigger" + (state.dropdownOpen ? " open" : ""),
          onClick: function(e) {
            e.stopPropagation();
            state.dropdownOpen = !state.dropdownOpen;
            render();
          },
        },
          projectName
            ? h("span", { className: "project-selector-name" }, projectName)
            : h("span", { className: "project-selector-placeholder" }, "Select a project..."),
          h("span", { className: "project-selector-chevron" + (state.dropdownOpen ? " open" : "") }, "v")
        ),
        state.dropdownOpen ? renderProjectDropdown() : null
      ),

      featureNav,

      h("div", { className: "sidebar-bottom" },
        h("div", { className: "sidebar-email" }, state.email || ""),
        h("button", { className: "sidebar-signout", onClick: logout }, "Sign Out")
      )
    )
  );
}

// --- Profile icon ---

export function renderProfileIcon() {
  return h("div", {
    className: "profile-icon",
    onClick: function() { navTo("account"); },
    title: "Account",
  },
    h("span", { className: "profile-icon-letter" }, getUserInitial())
  );
}
