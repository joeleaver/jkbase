import { adoptStoredToken, api } from "./api.js";
import { render } from "./render.js";
import { API, TOKEN_KEY, state } from "./state.js";

// --- Account ---

var SIGN_IN_CHANGED = "This browser's sign-in changed meanwhile, so the token was not replaced.";

// A new token in place of the one this browser is signed in with. The server ends the old one when
// the new one is first used, so the new one is stored first: a closed tab or a lost answer leaves a
// token that works.
export function replaceToken() {
  startTokenRequest();
  var email = state.email;
  oneTabAtATime(function() {
    // While this waited, too, someone else may have signed in: their token was not to be replaced.
    if (state.email !== email) throw new Error(SIGN_IN_CHANGED);
    // Another tab may have replaced it while this one waited.
    adoptStoredToken(state.token);
    return api("POST", "/me/token/replace").then(function(data) {
      var old = state.token;
      // The new one was never used, so nothing has changed on the server.
      if (!old || state.email !== email || localStorage.getItem(TOKEN_KEY) !== old) {
        throw new Error(SIGN_IN_CHANGED);
      }
      keepToken(data.token);
      return firstUse(data.token).then(function(answer) {
        // Signed out, or in as someone else, since: this token is not theirs to see.
        if (state.token !== data.token) return;
        if (answer !== "refused") {
          state.revealedToken = data.token;
          state.revealedTokenReplaced = answer === "taken";
          return;
        }
        // The old one was being replaced on another machine too, and that one came last. If that
        // one is in use already, the next request signs this browser out.
        if (localStorage.getItem(TOKEN_KEY) === data.token) keepToken(old);
        throw new Error("Your token was being replaced elsewhere at the same time. Please try again.");
      });
    });
  }).then(endTokenRequest, failTokenRequest);
}

function keepToken(token) {
  localStorage.setItem(TOKEN_KEY, token);
  state.token = token;
}

function oneTabAtATime(work) {
  return navigator.locks ? navigator.locks.request("jkbase_token", work) : work();
}

// One more token, for another device or CI. This browser keeps its own.
export function newToken() {
  startTokenRequest();
  var email = state.email;
  api("POST", "/me/token", {}).then(function(data) {
    if (state.email !== email) return; // Not theirs to see.
    state.revealedToken = data.token;
    state.revealedTokenReplaced = null;
  }).then(endTokenRequest, failTokenRequest);
}

// Whether the server takes `token`: "taken", "refused", or "unknown" if it didn't say.
function firstUse(token) {
  return fetch(API + "/me", { headers: { "Authorization": "Bearer " + token } }).then(function(res) {
    return res.ok ? "taken" : res.status === 401 ? "refused" : "unknown";
  }, function() {
    return "unknown";
  });
}

function startTokenRequest() {
  state.accountError = null;
  state.accountSuccess = null;
  state.accountLoading = true;
  state.revealedToken = null;
  render();
}

function endTokenRequest() {
  state.accountLoading = false;
  render();
}

function failTokenRequest(e) {
  state.accountError = e.message;
  endTokenRequest();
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
