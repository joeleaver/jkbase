import { changePassword, generateToken } from "../account-api.js";
import { h } from "../dom.js";
import { navTo, renderProfileIcon, renderSidebar } from "../shell.js";
import { state } from "../state.js";

// --- Account View ---

export function renderAccountView() {
  return h("div", { className: "app-layout" },
    renderSidebar(),
    h("div", { className: "main-area" },
      h("div", { className: "topbar" },
        h("div", { className: "topbar-title" }, "Account"),
        h("div", { className: "topbar-actions" },
          renderProfileIcon()
        )
      ),
      h("div", { className: "content" },
        h("button", {
          className: "account-back",
          onClick: function() { navTo("console"); },
        }, "<- Back to console"),

        state.accountError ? h("div", { className: "error-banner" }, state.accountError) : null,
        state.accountSuccess ? h("div", { className: "success-banner" }, state.accountSuccess) : null,

        // Profile
        h("div", { className: "card" },
          h("div", { className: "card-static" },
            h("div", { className: "card-title", style: "margin-bottom: 14px" }, "Profile"),
            h("div", { className: "account-field-label" }, "Email"),
            h("div", { className: "account-field-value" }, state.email || "")
          )
        ),

        // API Token
        h("div", { className: "card" },
          h("div", { className: "card-static" },
            h("div", { className: "card-title", style: "margin-bottom: 14px" }, "API Token"),
            h("div", { className: "section-desc", style: "margin-bottom: 14px" },
              "Generate a new API token. This will replace your current token."
            ),
            state.revealedToken
              ? h("div", null,
                  h("div", { className: "token-label" }, "Your new API token"),
                  h("code", { className: "token-value" }, state.revealedToken),
                  h("button", { className: "copy-btn", onClick: function() {
                    navigator.clipboard.writeText(state.revealedToken);
                    this.textContent = "Copied";
                    var btn = this;
                    setTimeout(function() { btn.textContent = "Copy"; }, 2000);
                  }}, "Copy"),
                  h("div", { className: "token-warning" },
                    "This token provides full API access. Keep it safe. Your previous token is no longer valid."
                  )
                )
              : h("button", {
                  className: "btn btn-secondary",
                  disabled: state.accountLoading ? "disabled" : null,
                  onClick: generateToken,
                }, state.accountLoading ? "Generating..." : "Generate New Token")
          )
        ),

        // Change Password
        h("div", { className: "card" },
          h("div", { className: "card-static" },
            h("div", { className: "card-title", style: "margin-bottom: 14px" }, "Change Password"),
            h("form", { className: "account-form", onSubmit: function(e) {
              e.preventDefault();
              var inputs = e.target.querySelectorAll("input");
              var current = inputs[0].value;
              var next = inputs[1].value;
              if (current && next) {
                changePassword(current, next);
                inputs[0].value = "";
                inputs[1].value = "";
              }
            }},
              h("input", {
                className: "input",
                type: "password",
                placeholder: "Current password",
                required: "required",
                autocomplete: "current-password",
                disabled: state.accountLoading ? "disabled" : null,
              }),
              h("input", {
                className: "input",
                type: "password",
                placeholder: "New password (8+ characters)",
                required: "required",
                minlength: "8",
                autocomplete: "new-password",
                disabled: state.accountLoading ? "disabled" : null,
              }),
              h("div", null,
                h("button", {
                  className: "btn btn-primary",
                  type: "submit",
                  disabled: state.accountLoading ? "disabled" : null,
                }, state.accountLoading ? "Updating..." : "Update Password")
              )
            )
          )
        )
      )
    )
  );
}
