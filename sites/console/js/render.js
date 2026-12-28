import { h } from "./dom.js";
import { app, state } from "./state.js";
import { renderAccountView } from "./views/account.js";
import { renderAuthScreen, renderSignInScreen, renderTokenRevealScreen } from "./views/auth.js";
import { renderConsoleView } from "./views/console.js";

// --- Main Render ---

export function render() {
  app.innerHTML = "";
  var view;
  switch (state.view) {
    case "loading":
      view = h("div", { className: "auth-screen" },
        h("div", { className: "loading" }, "Loading...")
      );
      break;
    case "auth":
      view = renderAuthScreen();
      break;
    case "auth-signin":
      view = renderSignInScreen();
      break;
    case "token-reveal":
      view = renderTokenRevealScreen();
      break;
    case "console":
      view = renderConsoleView();
      break;
    case "account":
      view = renderAccountView();
      break;
    default:
      view = renderConsoleView();
  }
  app.appendChild(view);

  // Auto-focus first visible input
  var firstInput = app.querySelector("input:not([disabled]):not([data-nofocus])");
  if (firstInput && document.activeElement && !document.activeElement.matches("input")) {
    firstInput.focus();
  }
}
