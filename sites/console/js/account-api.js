import { api } from "./api.js";
import { render } from "./render.js";
import { TOKEN_KEY, state } from "./state.js";

// --- Account ---

export function generateToken() {
  state.accountError = null;
  state.accountSuccess = null;
  state.accountLoading = true;
  state.revealedToken = null;
  render();
  api("POST", "/me/token", {}).then(function(data) {
    state.revealedToken = data.token;
    state.accountLoading = false;
    state.token = data.token;
    localStorage.setItem(TOKEN_KEY, data.token);
    render();
  }).catch(function(e) {
    state.accountLoading = false;
    state.accountError = e.message;
    render();
  });
}

export function changePassword(currentPassword, newPassword) {
  state.accountError = null;
  state.accountSuccess = null;
  state.accountLoading = true;
  render();
  api("POST", "/me/password", { current_password: currentPassword, new_password: newPassword }).then(function() {
    state.accountLoading = false;
    state.accountSuccess = "Password changed successfully.";
    render();
  }).catch(function(e) {
    state.accountLoading = false;
    state.accountError = e.message;
    render();
  });
}
