import { createProject, doLogin, doRegister, loadProjects } from "../api.js";
import { h } from "../dom.js";
import { render } from "../render.js";
import { state } from "../state.js";

// --- Auth Screens ---

export function renderAuthScreen() {
  return h("div", { className: "auth-screen" },
    h("div", { className: "auth-card" },
      h("div", { className: "auth-brand" },
        h("span", { className: "auth-brand-dot" }),
        h("span", { className: "auth-brand-text" }, "jkbase")
      ),
      h("div", { className: "auth-heading" }, "Create Account"),
      h("div", { className: "auth-subtitle" }, "Get started with your new account"),
      state.error ? h("div", { className: "error-banner" }, state.error) : null,
      h("form", { className: "auth-form", onSubmit: function(e) {
        e.preventDefault();
        var inputs = e.target.querySelectorAll("input");
        var email = inputs[0].value.trim();
        var password = inputs[1].value;
        if (email && password) doRegister(email, password);
      }},
        h("input", {
          className: "input",
          type: "email",
          placeholder: "you@example.com",
          required: "required",
          autocomplete: "email",
          disabled: state.loading ? "disabled" : null,
        }),
        h("input", {
          className: "input",
          type: "password",
          placeholder: "password (8+ characters)",
          required: "required",
          minlength: "8",
          autocomplete: "new-password",
          disabled: state.loading ? "disabled" : null,
        }),
        h("button", {
          className: "btn btn-primary",
          type: "submit",
          disabled: state.loading ? "disabled" : null,
        }, state.loading ? "Creating..." : "Create Account")
      ),
      h("div", { className: "auth-switch" },
        "Already have an account? ",
        h("button", {
          className: "auth-switch-link",
          onClick: function() {
            state.error = null;
            state.view = "auth-signin";
            render();
          },
        }, "Sign In")
      )
    )
  );
}

export function renderSignInScreen() {
  return h("div", { className: "auth-screen" },
    h("div", { className: "auth-card" },
      h("div", { className: "auth-brand" },
        h("span", { className: "auth-brand-dot" }),
        h("span", { className: "auth-brand-text" }, "jkbase")
      ),
      h("div", { className: "auth-heading" }, "Sign In"),
      h("div", { className: "auth-subtitle" }, "Welcome back"),
      state.error ? h("div", { className: "error-banner" }, state.error) : null,
      h("form", { className: "auth-form", onSubmit: function(e) {
        e.preventDefault();
        var inputs = e.target.querySelectorAll("input");
        var email = inputs[0].value.trim();
        var password = inputs[1].value;
        if (email && password) doLogin(email, password);
      }},
        h("input", {
          className: "input",
          type: "email",
          placeholder: "you@example.com",
          required: "required",
          autocomplete: "email",
          disabled: state.loading ? "disabled" : null,
        }),
        h("input", {
          className: "input",
          type: "password",
          placeholder: "password",
          required: "required",
          autocomplete: "current-password",
          disabled: state.loading ? "disabled" : null,
        }),
        h("button", {
          className: "btn btn-primary",
          type: "submit",
          disabled: state.loading ? "disabled" : null,
        }, state.loading ? "Signing in..." : "Sign In")
      ),
      h("div", { className: "auth-switch" },
        "Don't have an account? ",
        h("button", {
          className: "auth-switch-link",
          onClick: function() {
            state.error = null;
            state.view = "auth";
            render();
          },
        }, "Create one")
      )
    )
  );
}

export function renderTokenRevealScreen() {
  return h("div", { className: "auth-screen" },
    h("div", { className: "auth-card" },
      h("div", { className: "auth-brand" },
        h("span", { className: "auth-brand-dot" }),
        h("span", { className: "auth-brand-text" }, "jkbase")
      ),
      h("div", { className: "auth-heading" }, "Account created"),
      h("div", { className: "auth-subtitle" }, "Save your API token for CLI access"),
      h("div", { className: "token-reveal-card" },
        h("div", { className: "token-label" }, "API Token"),
        h("code", { className: "token-value" }, state.revealedToken),
        h("button", { className: "copy-btn", onClick: function() {
          navigator.clipboard.writeText(state.revealedToken);
          this.textContent = "Copied";
          var btn = this;
          setTimeout(function() { btn.textContent = "Copy"; }, 2000);
        }}, "Copy"),
        h("div", { className: "token-warning" },
          "This token provides full API access. Keep it safe. Use it to authenticate the CLI: jkbase login --token YOUR_TOKEN"
        )
      ),
      h("button", {
        className: "btn btn-primary",
        style: "width: 100%; justify-content: center",
        onClick: function() {
          state.revealedToken = null;
          state.view = "console";
          render();
          loadProjects();
        },
      }, "Continue to Console")
    )
  );
}

// --- Onboarding ---

export function renderOnboarding() {
  return h("div", { className: "onboarding" },
    h("div", { className: "onboarding-title" }, "Get started with jkbase"),
    h("div", { className: "onboarding-subtitle" }, "Deploy your first project in a few steps"),
    h("ol", { className: "onboarding-steps" },
      h("li", { className: "onboarding-step" },
        h("div", { className: "onboarding-step-content" },
          h("div", { className: "onboarding-step-label" }, "Install the CLI"),
          h("code", { className: "code-block" }, "curl -fsSL https://jkbase.app/install.sh | sh")
        )
      ),
      h("li", { className: "onboarding-step" },
        h("div", { className: "onboarding-step-content" },
          h("div", { className: "onboarding-step-label" }, "Save your token"),
          h("code", { className: "code-block" }, "jkbase login --token YOUR_TOKEN")
        )
      ),
      h("li", { className: "onboarding-step" },
        h("div", { className: "onboarding-step-content" },
          h("div", { className: "onboarding-step-label" }, "Create a project directory"),
          h("div", { className: "onboarding-step-desc" }, "Add a jkbase.toml to your project root")
        )
      ),
      h("li", { className: "onboarding-step" },
        h("div", { className: "onboarding-step-content" },
          h("div", { className: "onboarding-step-label" }, "Deploy"),
          h("code", { className: "code-block" }, "jkbase deploy")
        )
      )
    ),
    h("button", {
      className: "btn btn-primary btn-sm",
      onClick: function() {
        state.showNewProjectModal = true;
        state.error = null;
        render();
      },
    }, "+ New Project")
  );
}

// --- New Project Modal ---

export function renderNewProjectModal() {
  return h("div", { className: "modal-overlay", onClick: function(e) {
    if (e.target === e.currentTarget) {
      state.showNewProjectModal = false;
      state.error = null;
      render();
    }
  }},
    h("div", { className: "modal" },
      h("div", { className: "modal-title" }, "New Project"),
      state.error ? h("div", { className: "error-banner" }, state.error) : null,
      h("form", { className: "modal-form", onSubmit: function(e) {
        e.preventDefault();
        var name = e.target.querySelector("input").value.trim();
        if (name) createProject(name);
      }},
        h("input", {
          className: "input",
          type: "text",
          placeholder: "project-name",
          required: "required",
          autocomplete: "off",
          pattern: "[a-zA-Z0-9][a-zA-Z0-9-]*",
          title: "Letters, numbers, and hyphens",
        }),
        h("div", { className: "modal-actions" },
          h("button", {
            className: "btn btn-secondary",
            type: "button",
            onClick: function() {
              state.showNewProjectModal = false;
              state.error = null;
              render();
            },
          }, "Cancel"),
          h("button", {
            className: "btn btn-primary",
            type: "submit",
            disabled: state.loading ? "disabled" : null,
          }, state.loading ? "Creating..." : "Create")
        )
      )
    )
  );
}
