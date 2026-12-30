import { api } from "./api.js";
import { loadHeldMail } from "./held-mail-api.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Mail (Mail tab) ---
// Everything here lives on `state.mail`, which `resetMail` replaces whole: an answer that comes
// after the project or tab changed belongs to an object nobody reads any more.
// A part is `null` before it is asked for, then `{loading, data, error}`; `data` null means the
// server has none (404), and `none` is what it said to that. A secret (app password, setup link, sending key) is in `mail.secret`
// alone, only until it is dismissed or the page changes.

export var GIB = 1024 * 1024 * 1024;

export function resetMail() {
  state.mail = {
    approval: null,
    plane: null,
    domains: null,
    boxes: null,
    client: null,
    outbound: null,
    failures: null,
    keys: null,
    suppressions: null,
    box: null,          // the open mailbox: {address, passwords, link, exported}
    records: {},        // domain -> shown (true/false); unset: shown while pending
    checks: {},         // domain -> {name+type: result} of the last check
    drafts: {},         // what is typed, kept across renders
    errors: {},         // section -> what the last action there failed with
    notes: {},          // section -> what the last action there did
    secret: null,
    confirm: null,      // key of the action waiting for a yes
    busy: null,         // key of the request in flight: one at a time
  };
}

resetMail();

function base(projectId) {
  return "/projects/" + encodeURIComponent(projectId) + "/mail";
}

function box(projectId, address) {
  return base(projectId) + "/mailboxes/" + encodeURIComponent(address);
}

// Fill `holder[part]` from a GET. A 404 is "there is none".
function fetchPart(mail, holder, part, path, then) {
  var was = holder[part];
  holder[part] = { loading: true, data: was ? was.data : undefined };
  var stale = function() { return state.mail !== mail; };
  return api("GET", path).then(function(data) {
    if (stale()) return;
    holder[part] = { data: data };
    if (then) then(data);
    render();
  }, function(e) {
    if (stale()) return;
    if (e.status === 404) {
      holder[part] = { data: null, none: e.data };
      if (then) then(null);
    } else {
      holder[part] = { error: e.message };
    }
    render();
  });
}

// --- Loading ---

// The approval first: a project that isn't approved is asked nothing else, but for what waits in
// its mailboxes if it was stopped after having some.
export function loadMail(projectId) {
  resetMail();
  loadApproval(projectId);
  render();
}

export function loadApproval(projectId) {
  var mail = state.mail;
  fetchPart(mail, mail, "approval", base(projectId) + "/approval", function(a) {
    loadForApproval(projectId, a);
  });
}

// What an approval in this state lets the page read.
function loadForApproval(projectId, a) {
  if (!a || (a.state !== "approved" && a.state !== "revoked")) return;
  loadPlane(projectId);
  if (a.state !== "approved") return;
  loadDomains(projectId);
  loadOutbound(projectId);
  loadFailures(projectId);
  loadKeys(projectId);
  loadSuppressions(projectId);
}

export function loadPlane(projectId) {
  var mail = state.mail;
  fetchPart(mail, mail, "plane", base(projectId) + "/plane", function(plane) {
    if (!plane) return;
    state.mailboxesOff = plane.available === false;
    loadHeldMail(projectId, false);
    if (mail.approval.data.state !== "approved") return;
    loadBoxes(projectId);
    loadClientSettings(projectId);
  });
}

export function loadDomains(projectId) {
  fetchPart(state.mail, state.mail, "domains", base(projectId) + "/domains");
}

export function loadBoxes(projectId) {
  fetchPart(state.mail, state.mail, "boxes", base(projectId) + "/mailboxes");
}

export function loadClientSettings(projectId) {
  fetchPart(state.mail, state.mail, "client", base(projectId) + "/client-settings");
}

export function loadOutbound(projectId) {
  fetchPart(state.mail, state.mail, "outbound", base(projectId) + "/outbound");
}

export function loadFailures(projectId) {
  fetchPart(state.mail, state.mail, "failures", base(projectId) + "/log?failed=true&limit=20");
}

export function loadKeys(projectId) {
  fetchPart(state.mail, state.mail, "keys", base(projectId) + "/keys");
}

export function loadSuppressions(projectId) {
  fetchPart(state.mail, state.mail, "suppressions", base(projectId) + "/suppressions");
}

export function toggleBox(projectId, address) {
  var mail = state.mail;
  mail.confirm = null;
  mail.errors.boxes = mail.notes.boxes = null;
  if (mail.secret && mail.secret.kind !== "key") mail.secret = null;
  if (mail.box && mail.box.address === address) {
    mail.box = null;
  } else {
    mail.box = { address: address, passwords: null, link: null, exported: null };
    ["quota", "alias", "device", "bucket"].forEach(function(k) { delete mail.drafts[k]; });
    loadBox(projectId);
  }
  render();
}

export function loadBox(projectId) {
  var mail = state.mail, open = mail.box;
  if (!open) return;
  var at = box(projectId, open.address);
  fetchPart(mail, open, "passwords", at + "/passwords");
  fetchPart(mail, open, "link", at + "/setup-link");
  fetchPart(mail, open, "exported", at + "/export");
}

export function loadExport(projectId) {
  var mail = state.mail, open = mail.box;
  if (open) fetchPart(mail, open, "exported", box(projectId, open.address) + "/export");
  render();
}

// --- Changing ---

// One request at a time. `section` is where its failure shows; `failed` reads again what a refusal
// says the page has wrong.
function act(section, key, method, path, body, done, failed) {
  var mail = state.mail;
  if (mail.busy) return;
  mail.busy = key;
  mail.errors[section] = mail.notes[section] = null;
  render();
  api(method, path, body).then(function(answer) {
    if (state.mail !== mail) return;
    mail.busy = mail.confirm = null;
    done(answer, mail);
    // Left for another page while this was on its way: a secret isn't kept for it.
    if (state.view !== "console") mail.secret = null;
    render();
  }, function(e) {
    if (state.mail !== mail) return;
    mail.busy = mail.confirm = null;
    mail.errors[section] = e.message;
    if (failed) failed();
    render();
  });
}

export function requestApproval(projectId, note) {
  act("approval", "approval", "POST", base(projectId) + "/approval", { note: note }, function(a, mail) {
    // An operator may have answered since the page was read: only the note changes then.
    mail.approval = { data: a };
    if (a.state === "requested") mail.notes.approval = "Asked. A jkbase operator has to approve it.";
    loadForApproval(projectId, a);
  });
}

export function enablePlane(projectId) {
  act("boxes", "enable", "POST", base(projectId) + "/plane", null, function() {
    loadPlane(projectId);
  });
}

export function disablePlane(projectId) {
  act("boxes", "disable", "POST", base(projectId) + "/plane/disable", null, function(p, mail) {
    mail.notes.boxes = "Mailboxes are off. Nothing was deleted.";
    mail.box = mail.secret = null;
    loadPlane(projectId);
  }, function() { loadPlane(projectId); });
}

export function deleteMail(projectId) {
  act("boxes", "delete-mail", "DELETE", base(projectId) + "/plane", { confirm: projectId }, function(r, mail) {
    delete mail.drafts.sure;
    mail.notes.boxes = "The mailboxes and their mail are deleted.";
    mail.box = mail.secret = mail.boxes = mail.client = null;
    loadPlane(projectId);
  }, function() { loadPlane(projectId); });
}

export function addDomain(projectId, domain) {
  act("domains", "add-domain", "POST", base(projectId) + "/domains", { domain: domain }, function(d, mail) {
    delete mail.drafts.domain;
    delete mail.checks[d.domain];
    mail.records[d.domain] = true;
    loadDomains(projectId);
  });
}

export function checkDomain(projectId, domain) {
  var path = base(projectId) + "/domains/" + encodeURIComponent(domain) + "/verify";
  act("domains", "check " + domain, "POST", path, null, function(r, mail) {
    var checks = {};
    r.checks.forEach(function(c) { checks[c.type + " " + c.name] = c.result; });
    mail.checks[domain] = checks;
    mail.records[domain] = true;
    loadDomains(projectId);
  }, function() { loadDomains(projectId); });
}

export function removeDomain(projectId, domain) {
  var path = base(projectId) + "/domains/" + encodeURIComponent(domain);
  var again = function() { loadDomains(projectId); };
  act("domains", "remove " + domain, "DELETE", path, null, function(r, mail) {
    // Added again it has the same record names with new values.
    delete mail.checks[domain];
    delete mail.records[domain];
    again();
  }, again);
}

export function rotateDomain(projectId, domain) {
  var path = base(projectId) + "/domains/" + encodeURIComponent(domain) + "/rotate";
  act("domains", "rotate " + domain, "POST", path, null, function(d, mail) {
    mail.notes.domains = "A new signing key was made. It takes over by itself once DNS shows it.";
    loadDomains(projectId);
  }, function() { loadDomains(projectId); });
}

export function addMailbox(projectId, address, gib) {
  var body = { address: address };
  if (gib) body.quota_bytes = Math.round(gib * GIB);
  act("boxes", "add", "POST", base(projectId) + "/mailboxes", body, function(m, mail) {
    delete mail.drafts.address;
    delete mail.drafts.size;
    mail.notes.boxes = m.address + " was added. Give it an app password or a setup link.";
    loadBoxes(projectId);
  });
}

function reloadBoxes(projectId) {
  return function() { loadBoxes(projectId); loadBox(projectId); };
}

// A secret shown for a mailbox, once what it opens is gone.
function dropSecret(mail, address, kind) {
  var s = mail.secret;
  if (s && s.address === address && (!kind || s.kind === kind)) mail.secret = null;
}

export function changeMailbox(projectId, address, change, key) {
  act("boxes", key, "PATCH", box(projectId, address), change, function(m, mail) {
    delete mail.drafts.quota;
    delete mail.drafts.alias;
    // Suspending ends the setup link.
    if (change.suspended) dropSecret(mail, address, "link");
    reloadBoxes(projectId)();
  }, reloadBoxes(projectId));
}

export function deleteMailbox(projectId, address) {
  act("boxes", "delete", "DELETE", box(projectId, address), null, function(m, mail) {
    mail.notes.boxes = address + " was deleted. It can be brought back until its mail is destroyed.";
    dropSecret(mail, address);
    mail.box = null;
    loadBoxes(projectId);
  }, reloadBoxes(projectId));
}

export function restoreMailbox(projectId, address) {
  act("boxes", "restore " + address, "POST", box(projectId, address) + "/restore", null, function(m, mail) {
    mail.notes.boxes = address + " is back.";
    loadBoxes(projectId);
  }, function() { loadBoxes(projectId); });
}

export function addPassword(projectId, address, name) {
  act("boxes", "password", "POST", box(projectId, address) + "/passwords", { name: name }, function(p, mail) {
    delete mail.drafts.device;
    mail.secret = { kind: "password", address: address, name: p.name, tag: p.tag, value: p.password, settings: p.settings };
    loadBox(projectId);
  }, reloadBoxes(projectId));
}

export function revokePassword(projectId, address, tag) {
  var path = box(projectId, address) + "/passwords/" + encodeURIComponent(tag);
  var again = function() { loadBox(projectId); };
  act("boxes", "revoke " + tag, "DELETE", path, null, function(r, mail) {
    if (mail.secret && mail.secret.kind === "password" && mail.secret.tag === tag) mail.secret = null;
    again();
  }, again);
}

export function makeSetupLink(projectId, address) {
  act("boxes", "link", "POST", box(projectId, address) + "/setup-link", null, function(l, mail) {
    mail.secret = { kind: "link", address: address, value: l.url, expires: l.expires_unix };
    loadBox(projectId);
  }, reloadBoxes(projectId));
}

export function cancelSetupLink(projectId, address) {
  act("boxes", "cancel-link", "DELETE", box(projectId, address) + "/setup-link", null, function(r, mail) {
    dropSecret(mail, address, "link");
    loadBox(projectId);
  }, function() { loadBox(projectId); });
}

export function startExport(projectId, address, bucket) {
  act("boxes", "export", "POST", box(projectId, address) + "/export", { bucket: bucket }, function(e, mail) {
    if (mail.box && mail.box.address === address) mail.box.exported = { data: e };
  }, function() { loadExport(projectId); });
}

export function requestSending(projectId, note) {
  act("sending", "sending", "POST", base(projectId) + "/outbound", { note: note }, function(o, mail) {
    mail.outbound = { data: o };
    delete mail.drafts.sending;
  });
}

export function createKey(projectId, label) {
  act("keys", "key", "POST", base(projectId) + "/keys", { label: label }, function(k, mail) {
    delete mail.drafts.key;
    mail.secret = { kind: "key", keyId: k.key_id, name: k.label || k.key_id, value: k.secret };
    loadKeys(projectId);
  });
}

export function revokeKey(projectId, keyId) {
  var path = base(projectId) + "/keys/" + encodeURIComponent(keyId);
  var again = function() { loadKeys(projectId); };
  act("keys", "revoke-key " + keyId, "DELETE", path, null, function(r, mail) {
    if (mail.secret && mail.secret.keyId === keyId) mail.secret = null;
    again();
  }, again);
}

export function liftSuppression(projectId, address) {
  var path = base(projectId) + "/suppressions/" + encodeURIComponent(address);
  var again = function() { loadSuppressions(projectId); };
  act("suppressions", "lift " + address, "DELETE", path, null, again, again);
}
