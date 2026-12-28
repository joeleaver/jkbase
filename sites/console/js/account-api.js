import { api } from "./api.js";
import { render } from "./render.js";
import { API, TOKEN_KEY, state } from "./state.js";

// --- Account ---

// A new token in place of the one this browser is signed in with. The server ends the old one when
// the new one is first used, so the new one is stored first: a closed tab or a lost answer leaves a
// token that works.
export function replaceToken() {
  startTokenRequest();
  var old = state.token;
  api("POST", "/me/token/replace").then(function(data) {
    localStorage.setItem(TOKEN_KEY, data.token);
    state.token = data.token;
    state.revealedToken = data.token;
    state.revealedTokenReplaced = true;
    return useToken(data.token).then(function(works) {
      if (works) return;
      // The old one was being replaced elsewhere too, and that one came last.
      if (state.token === data.token) state.token = old;
      if (localStorage.getItem(TOKEN_KEY) === data.token) localStorage.setItem(TOKEN_KEY, old);
      state.revealedToken = null;
      throw new Error("Your token was being replaced elsewhere at the same time. Please try again.");
    });
  }).then(endTokenRequest, failTokenRequest);
}

// One more token, for another device or CI. This browser keeps its own.
export function newToken() {
  startTokenRequest();
  api("POST", "/me/token", {}).then(function(data) {
    state.revealedToken = data.token;
    state.revealedTokenReplaced = false;
  }).then(endTokenRequest, failTokenRequest);
}

// The first use of `token`. False if the server doesn't take it; an answer that didn't come or
// says something else is no reason to doubt it.
function useToken(token) {
  return fetch(API + "/me", { headers: { "Authorization": "Bearer " + token } }).then(function(res) {
    return res.status !== 401;
  }, function() {
    return true;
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
