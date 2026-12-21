import { api } from "./api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Domains ---

export function loadDomains(projectId, silent) {
  if (!silent) {
    state.domainsLoading = true;
    render();
  }
  api("GET", "/projects/" + projectId + "/domains").then(function(domains) {
    state.domains = domains || [];
    state.domainsLoading = false;
    render();
  }).catch(function(e) {
    state.domainsLoading = false;
    if (!silent) { state.error = e.message; }
    render();
  });
}

// Poll quietly while any custom domain's cert is still provisioning so the
// HTTPS indicator flips to active without a manual refresh.
export function startDomainPollLoop() {
  setInterval(function() {
    if (state.view === "console" &&
        state.projectTab === "domains" &&
        state.currentProject &&
        state.domains.some(function(d) { return d.tls === "provisioning"; })) {
      loadDomains(state.currentProject.id, true);
    }
  }, 8000);
}

export function addDomain(projectId, domain, site) {
  state.error = null;
  var body = { domain: domain };
  if (site) body.site = site;
  api("POST", "/projects/" + projectId + "/domains", body).then(function(d) {
    state.showAddDomain = false;
    // 202: another account holds an unverified claim. Nothing was saved for us, so the
    // list won't show it — surface our records here; proving DNS first wins it.
    if (d && d.note && d.verification) {
      var msg = d.note + " TXT " + d.verification.record + " = " + d.verification.value;
      if (d.acme_challenge) {
        msg += "; CNAME " + d.acme_challenge.record + " -> " + d.acme_challenge.cname;
      }
      state.error = msg + ". Then run: jkbase domain verify '" + d.host + "'";
    }
    loadDomains(projectId);
  }).catch(function(e) {
    state.error = e.message;
    render();
  });
}

export function verifyDomain(projectId, host) {
  state.domainBusy = host;
  state.domainError = null;
  render();
  api("POST", "/projects/" + projectId + "/domains/" + encodeURIComponent(host) + "/verify")
    .then(function() {
      state.domainBusy = null;
      loadDomains(projectId);
    })
    .catch(function(e) {
      state.domainBusy = null;
      state.domainError = { host: host, message: e.message };
      render();
    });
}

export function removeDomain(projectId, host) {
  state.error = null;
  state.domainBusy = host;
  render();
  api("DELETE", "/projects/" + projectId + "/domains/" + encodeURIComponent(host)).then(function() {
    state.domainBusy = null;
    loadDomains(projectId);
  }).catch(function(e) {
    state.domainBusy = null;
    state.error = e.message;
    render();
  });
}
