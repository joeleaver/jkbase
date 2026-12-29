import { render } from "./render.js";
import { API, EMAIL_KEY, TOKEN_KEY, state } from "./state.js";

// --- API helpers ---

// `fetch` with this tab's token: every request that carries it goes through here, so that all of
// them treat a refused token alike.
export function signedFetch(url, opts) {
  var token = state.token;
  var email = state.email;
  var headers = Object.assign({}, opts.headers);
  if (token) headers["Authorization"] = "Bearer " + token;
  return fetch(url, Object.assign({}, opts, { headers: headers })).then(function(res) {
    if (res.status !== 401) return res;
    // Not to be repeated as whoever signed in since, nor a reason to sign them out.
    if (state.email && state.email !== email) throw new Error("This browser's sign-in changed meanwhile.");
    if (adoptStoredToken(token)) return signedFetch(url, opts);
    forgetToken(token);
    signOutTab();
    throw new Error("Session expired. Please sign in again.");
  });
}

export function api(method, path, body) {
  var opts = { method: method, headers: { "Content-Type": "application/json" } };
  if (body) {
    opts.body = JSON.stringify(body);
  }
  return signedFetch(API + path, opts).then(function(res) {
    if (res.status === 204) {
      return null;
    }
    // A gateway's or an older server's error page isn't JSON: the status still says what happened.
    var unread = function() {
      var err = new Error("Request failed (" + res.status + ")");
      err.status = res.status;
      throw err;
    };
    return res.json().then(function(data) {
      if (!res.ok) {
        var err = new Error(data.error || data.message || "Request failed (" + res.status + ")");
        err.status = res.status;
        err.data = data;
        throw err;
      }
      return data;
    }, unread);
  });
}

// Another tab replaced the token this one sent: go on with the stored one, if it is the same
// account's. Without this, signing out here would throw the new token away for every tab.
export function adoptStoredToken(sent) {
  var stored = localStorage.getItem(TOKEN_KEY);
  if (!sent || !stored || stored === sent) return false;
  if (localStorage.getItem(EMAIL_KEY) !== state.email) return false;
  state.token = stored;
  return true;
}

// --- Auth ---

export function logout() {
  localStorage.removeItem(TOKEN_KEY);
  localStorage.removeItem(EMAIL_KEY);
  signOutTab();
}

// Take `token`, which is no good, out of the browser. Another one there is another tab's sign-in.
function forgetToken(token) {
  if (localStorage.getItem(TOKEN_KEY) !== token) return;
  localStorage.removeItem(TOKEN_KEY);
  localStorage.removeItem(EMAIL_KEY);
}

function signOutTab() {
  state.token = null;
  state.email = null;
  state.view = "auth";
  state.projects = [];
  state.currentProject = null;
  // Another may sign in on this page: nothing of the mail stays, a secret least of all.
  state.mail = null;
  state.revealedToken = null;
  state.error = null;
  state.success = null;
  state.sidebarOpen = false;
  state.dropdownOpen = false;
  render();
}

export function verifyToken() {
  api("GET", "/me").then(function(me) {
    state.email = me.email;
    localStorage.setItem(EMAIL_KEY, me.email);
    state.view = "console";
    render();
    loadProjects();
  }).catch(function() {
    forgetToken(state.token);
    state.token = null;
    state.view = "auth";
    render();
  });
}

export function doRegister(email, password) {
  state.error = null;
  state.loading = true;
  render();
  api("POST", "/register", { email: email, password: password }).then(function(data) {
    state.token = data.token;
    state.email = email;
    localStorage.setItem(TOKEN_KEY, data.token);
    localStorage.setItem(EMAIL_KEY, email);
    state.loading = false;
    state.view = "token-reveal";
    state.revealedToken = data.token;
    render();
  }).catch(function(e) {
    state.loading = false;
    state.error = e.message;
    render();
  });
}

export function doLogin(email, password) {
  state.error = null;
  state.loading = true;
  render();
  api("POST", "/login", { email: email, password: password }).then(function(data) {
    state.token = data.token;
    state.email = email;
    localStorage.setItem(TOKEN_KEY, data.token);
    localStorage.setItem(EMAIL_KEY, email);
    state.loading = false;
    state.view = "console";
    render();
    loadProjects();
  }).catch(function(e) {
    state.loading = false;
    state.error = e.message;
    render();
  });
}

// --- Projects ---

export function loadProjects() {
  state.loading = true;
  state.error = null;
  render();
  api("GET", "/projects").then(function(projects) {
    state.projects = projects;
    state.loading = false;
    // If we had a current project, update its data from the fresh list
    if (state.currentProject) {
      var updated = projects.filter(function(p) { return p.id === state.currentProject.id; })[0];
      if (updated) {
        state.currentProject = updated;
      } else {
        // Project was deleted
        state.currentProject = null;
        state.projectTab = "overview";
      }
    }
    render();
  }).catch(function(e) {
    state.loading = false;
    state.error = e.message;
    render();
  });
}

export function createProject(name) {
  state.error = null;
  state.loading = true;
  render();
  api("POST", "/projects", { name: name }).then(function() {
    state.showNewProjectModal = false;
    state.loading = false;
    render();
    loadProjects();
  }).catch(function(e) {
    state.loading = false;
    state.error = e.message;
    render();
  });
}

// `mailToo`: its mailboxes go with it. Without that the server refuses a project that has some, and
// the page asks again, about them.
export function deleteProject(id, mailToo) {
  state.error = null;
  state.success = null;
  state.deleteConfirm = false;
  state.deleteMail = null;
  state.loading = true;
  render();
  api("DELETE", "/projects/" + id + (mailToo ? "?delete_mailboxes=true" : "")).then(function(later) {
    state.loading = false;
    // Deleted, and something of it takes longer: what, the server says.
    state.success = later ? later.error : null;
    state.currentProject = null;
    state.projectTab = "overview";
    render();
    loadProjects();
  }).catch(function(e) {
    state.loading = false;
    var asks = e.data && e.data.code === "has_mailboxes";
    // Another project's page by now has nothing to ask.
    if (asks && state.currentProject && state.currentProject.id === id) {
      state.deleteMail = { mailboxes: e.data.mailboxes };
    } else {
      state.error = e.message;
    }
    render();
  });
}
