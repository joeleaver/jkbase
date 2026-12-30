// The console's Mail tab (sites/console/js/mail-api.js and views/mail*.js) against made-up answers:
// `node --test tools/console-mail.test.mjs`. Nothing leaves the process. It lives here because
// everything under sites/console is published.
import assert from "node:assert/strict";
import { test } from "node:test";

// --- Just enough of a browser ---

// An element that keeps what is put in it, and refuses what a real one would.
function node(tag, text = "") {
  return {
    tag, text, kids: [], attrs: {}, on: {}, className: "",
    appendChild(k) {
      assert.ok(k && Array.isArray(k.kids), "appendChild of something that isn't a node: " + k);
      this.kids.push(k);
    },
    setAttribute(k, v) { this.attrs[k] = String(v); },
    addEventListener(type, f) { this.on[type] = f; },
    querySelector: () => null,
    set innerHTML(_) { this.kids = []; },
  };
}

const root = node("div");
const stored = {};
const fake = {
  document: {
    getElementById: () => root,
    createElement: (tag) => node(tag),
    createTextNode: (text) => node("#text", String(text)),
    addEventListener() {},
  },
  localStorage: {
    getItem: () => null,
    setItem: (k, v) => { stored[k] = v; },
    removeItem: (k) => { delete stored[k]; },
  },
  window: { addEventListener() {} },
};
for (const [name, value] of Object.entries(fake)) {
  Object.defineProperty(globalThis, name, { value, configurable: true });
}

// --- The made-up server ---

let routes = {};     // "METHOD /path" -> [status, body]; a project's paths without its prefix
let calls = [];      // what the Mail tab asked, in order
let held = null;     // a call to keep waiting: its answer comes when `held.release()` is run

globalThis.fetch = (url, opts) => {
  const at = new URL(url);
  const call = opts.method + " " + at.pathname.replace(/^\/projects\/[^/]+/, "") + at.search;
  const [status, body] = routes[call] || [404, { error: "none" }];
  const res = {
    status, ok: status < 300,
    json: async () => {
      if (body === "not json") throw new SyntaxError("not json");
      return body;
    },
  };
  if (call.includes("/mail")) calls.push({ call, body: opts.body && JSON.parse(opts.body) });
  if (held && held.call === call) {
    return new Promise((resolve) => { held.release = () => resolve(res); });
  }
  return Promise.resolve(res);
};

const js = "../sites/console/js/";
const { state } = await import(js + "state.js");
const { openProject, setProjectTab } = await import(js + "project.js");
const { navTo } = await import(js + "shell.js");
const { logout } = await import(js + "api.js");

const settle = async () => {
  for (let i = 0; i < 20; i++) await new Promise((done) => setImmediate(done));
};

const NOW = 1800000000;
const server = (port, security) => ({ host: "mbx.mail.platform.test", port, security });
const CLIENT = { imap: server(993, "tls"), smtp: server(465, "tls"), smtp_starttls: server(587, "starttls") };
const ALEX = {
  address: "alex@example.test", aliases: ["sales@example.test"], state: "active", pending: false,
  quota_bytes: 2 ** 31, used_bytes: 1000, created_unix: NOW,
};
const BOX = "/mail/mailboxes/alex%40example.test";
const LETTER = {
  id: "h1", mailbox: "alex@example.test", set_aside: false, why: "no_room",
  from: "someone@elsewhere.test", to: ["alex@example.test"], received_unix: NOW, size: 100,
};

const approvalIs = (s) => ({ "GET /mail/approval": [200, { state: s, requested_unix: NOW, revoked_unix: NOW }] });

// An approved project with one of everything.
function normal(more = {}) {
  return {
    ...approvalIs("approved"),
    "GET /mail/plane": [200, { state: "on", available: true, max_mailboxes: 10 }],
    "GET /mail/domains": [200, [{
      domain: "example.test", status: "pending",
      records: [{ name: "x.example.test", type: "MX", value: "10 mx.platform.test", purpose: "inbound", required: false }],
    }]],
    "GET /mail/mailboxes": [200, [ALEX]],
    "GET /mail/client-settings": [200, CLIENT],
    "GET /mail/outbound": [200, { state: "approved", streams: [{
      stream: "transactional", daily_cap: 100, reserved_today: 1, window_days: 7, window_sent: 2,
      window_hard_bounces: 0, window_complaints: 0,
    }] }],
    "GET /mail/log?failed=true&limit=20": [200, [{
      from: "alex@example.test", recipients: ["nobody@elsewhere.test"], state: "failed",
      reason: "refused", created_unix: NOW, unsent: {},
    }]],
    "GET /mail/held?limit=50": [200, { letters: [LETTER], next: null }],
    "GET /mail/keys": [200, [{ key_id: "k1", label: "shop app", created_unix: NOW }]],
    "GET /mail/suppressions": [200, [
      { address: "bounced@elsewhere.test", reason: "hard_bounce", added_unix: NOW },
      { address: "unhappy@elsewhere.test", reason: "complaint", added_unix: NOW },
    ]],
    ["GET " + BOX + "/passwords"]: [200, [{ tag: "t1", name: "phone", state: "active", created_unix: NOW }]],
    ["POST " + BOX + "/passwords"]: [200, {
      address: "alex@example.test", name: "laptop", password: "made-up-secret", settings: CLIENT,
    }],
    ["DELETE " + BOX]: [204, null],
    ...more,
  };
}

// --- Reading and using the page ---

function find(n, ok, out = []) {
  if (ok(n)) out.push(n);
  n.kids.forEach((k) => find(k, ok, out));
  return out;
}
const read = (n) => (n.text + " " + n.kids.map(read).join(" ")).replace(/\s+/g, " ").trim();
const tab = () => find(root, (n) => n.className === "feature-content-inner")[0];
const page = () => read(tab());
const buttons = (label) => find(tab(), (n) => n.tag === "button" && read(n) === label);
const asked = () => calls.map((c) => c.call);

async function click(label) {
  const [button] = buttons(label);
  assert.ok(button, "no button " + label + " in: " + page());
  assert.ok(!button.attrs.disabled, label + " is disabled");
  button.on.click();
  await settle();
}

// The form that has the field with this label, and the field.
function formOf(label) {
  const has = (n) => (n.tag === "input" || n.tag === "select") && n.attrs["aria-label"] === label;
  const form = find(tab(), (n) => n.tag === "form" && n.kids.some(has))[0];
  assert.ok(form, "no form for " + label);
  return { form, field: form.kids.find(has) };
}

async function submit(label) {
  formOf(label).form.on.submit({ preventDefault() {} });
  await settle();
}

// Types into the field with this label and sends its form.
async function send(label, value) {
  formOf(label).field.on.input({ target: { value } });
  await submit(label);
}

async function open(answers, id = "alpha") {
  routes = answers;
  held = null;
  Object.assign(state, { token: "t", view: "console" });
  openProject({ id, name: id });
  await settle();
  calls = [];
  setProjectTab("mail");
  await settle();
}

// --- What each project sees ---

test("a project that isn't approved is asked nothing else", async () => {
  await open({ "POST /mail/approval": [200, { state: "requested", requested_unix: NOW, request_note: "staff" }] });
  assert.deepEqual(asked(), ["GET /mail/approval"]);
  assert.match(page(), /Mail isn't on for this project/);
  assert.doesNotMatch(page(), /Domains|Mailboxes|Sending/);
  await send("What you would use mail for", "staff");
  assert.deepEqual(calls.at(-1), { call: "POST /mail/approval", body: { note: "staff" } });
  assert.match(page(), /Waiting for a jkbase operator\. You wrote: staff/);
});

test("approved with nothing set up offers to set it up, and shows why it can't", async () => {
  await open({
    ...approvalIs("approved"),
    "GET /mail/domains": [200, []],
    "GET /mail/log?failed=true&limit=20": [200, []],
    "GET /mail/keys": [200, []],
    "GET /mail/suppressions": [200, []],
    "POST /mail/plane": [503, { error: "mailboxes aren't available now" }],
  });
  assert.match(page(), /No mail domain yet.*no mailboxes yet.*Nothing failed lately/);
  assert.doesNotMatch(page(), /Mail program settings|Mail that is waiting/);
  await click("Turn on mailboxes");
  assert.match(page(), /mailboxes aren't available now/);
});

test("where mailboxes can't be switched on, the reason stands in the button's place", async () => {
  const why = "mailboxes can't be switched on now";
  await open({
    ...approvalIs("approved"),
    "GET /mail/plane": [404, { error: "none", cannot_enable: why }],
  });
  assert.match(page(), /no mailboxes yet.*Mailboxes can't be switched on now\./);
  assert.equal(buttons("Turn on mailboxes").length, 0);
  await open(normal({
    "GET /mail/plane": [200, { state: "off", available: true, max_mailboxes: 10, cannot_enable: why }],
  }));
  assert.match(page(), /Mailboxes can't be switched on now\./);
  assert.equal(buttons("Switch mailboxes on").length, 0);
});

test("an approved project shows every part", async () => {
  await open(normal());
  await click("Manage");
  const text = page();
  for (const part of [
    "Change the MX record last", "1 of 10 mailboxes", "sales@example.test", "App mail",
    "nobody@elsewhere.test", "Port 587, STARTTLS", "Mail that is waiting", "shop app",
    "only an operator can lift this", "Suspend or delete",
  ]) assert.ok(text.includes(part), part + " is missing from: " + text);
  assert.equal(buttons("Send again").length, 1);
  assert.equal(buttons("Deliver again").length, 1);
});

test("a stopped project reads and deletes what waits, and nothing else", async () => {
  await open({
    ...approvalIs("revoked"),
    "GET /mail/plane": [200, { state: "revoked", available: true, max_mailboxes: 10 }],
    "GET /mail/held?limit=50": [200, { letters: [LETTER], next: null }],
  });
  assert.deepEqual(asked(), ["GET /mail/approval", "GET /mail/plane", "GET /mail/held?limit=50"]);
  assert.match(page(), /operator stopped mail.*Mail that is waiting/);
  assert.equal(buttons("Deliver again").length, 0);
  assert.equal(buttons("Delete").length, 1);
});

test("with mailboxes switched off nothing new is offered", async () => {
  await open(normal({ "GET /mail/plane": [200, { state: "on", available: false, max_mailboxes: 10 }] }));
  await click("Manage");
  assert.match(page(), /Mailboxes are switched off on this platform/);
  for (const label of ["Add mailbox", "Save size", "Add alias", "Make app password", "Suspend"]) {
    const found = buttons(label);
    assert.ok(found.length && found.every((b) => b.attrs.disabled), label + " is offered");
  }
  assert.equal(buttons("Deliver again").length, 0);
});

const planeIs = (s) => ({ "GET /mail/plane": [200, { state: s, available: true, max_mailboxes: 10 }] });

test("mailboxes are switched off after a question, and on again", async () => {
  await open(normal({ "POST /mail/plane/disable": [200, { state: "off" }], "POST /mail/plane": [200, { state: "starting" }] }));
  assert.equal(buttons("Delete all mail").length, 0);
  calls = [];
  await click("Switch mailboxes off");
  assert.deepEqual(asked(), []);
  Object.assign(routes, planeIs("off"));
  await click("Switch off");
  assert.equal(asked()[0], "POST /mail/plane/disable");
  assert.match(page(), /Nothing was deleted\..*switched off for this project/);
  assert.match(page(), /alex@example\.test/);
  assert.equal(buttons("Add mailbox").length, 0);
  calls = [];
  Object.assign(routes, planeIs("starting"));
  await click("Switch mailboxes on");
  assert.equal(asked()[0], "POST /mail/plane");
  assert.match(page(), /mail server is starting/);
});

test("a project approved again can switch its mailboxes on", async () => {
  await open(normal(planeIs("revoked")));
  assert.equal(buttons("Switch mailboxes on").length, 1);
});

test("all mail is deleted only once the project's name is typed", async () => {
  const FIELD = "The project's name, to delete its mail";
  await open(normal({ ...planeIs("off"), "DELETE /mail/plane": [204, null] }));
  calls = [];
  for (const typed of ["", "alph", "ALPHA"]) await send(FIELD, typed);
  assert.deepEqual(asked(), []);
  assert.match(page(), /Nothing was deleted: type alpha to confirm/);
  delete routes["GET /mail/plane"];
  await send(FIELD, "alpha");
  assert.deepEqual(calls[0], { call: "DELETE /mail/plane", body: { confirm: "alpha" } });
  assert.match(page(), /their mail are deleted.*no mailboxes yet/);
  assert.equal(buttons("Manage").length, 0);
  assert.doesNotMatch(page(), /Mail program settings/);
});

test("a project with mailboxes is deleted only after a second question, about them", async () => {
  await open(normal({
    "DELETE ": [409, { error: "it has mail", code: "has_mailboxes", mailboxes: 2 }],
    "DELETE ?delete_mailboxes=true": [204, null],
  }));
  setProjectTab("settings");
  await settle();
  const all = () => read(root);
  const press = async (label) => {
    find(root, (n) => n.tag === "button" && read(n) === label)[0].on.click();
    await settle();
  };
  const remove = async () => { await press("Delete Project"); await press("Confirm Delete"); };
  await remove();
  assert.match(all(), /Nothing was deleted yet\. This project has 2 mailboxes\..*ALL mail/);
  assert.ok(state.currentProject);
  await press("Cancel");
  assert.doesNotMatch(all(), /2 mailboxes/);
  await remove();
  await press("Delete the project and its mail");
  assert.equal(state.currentProject, null);
});

test("an error that isn't JSON says the status, and can be tried again", async () => {
  await open(normal({ "GET /mail/domains": [502, "not json"] }));
  assert.match(page(), /Request failed \(502\) Try again/);
  routes = normal();
  await click("Try again");
  assert.match(page(), /example\.test/);
  assert.doesNotMatch(page(), /Request failed/);
});

test("what hasn't arrived says so, and arriving for a tab left changes nothing", async () => {
  routes = normal();
  openProject({ id: "alpha", name: "alpha" });
  held = { call: "GET /mail/approval" };
  setProjectTab("mail");
  await settle();
  assert.match(page(), /Approval Loading\.\.\./);
  const release = held.release;
  held = null;
  await open({}, "beta");
  release();
  await settle();
  assert.match(page(), /Mail isn't on for this project/);
});

// --- Changes ---

test("what destroys asks first", async () => {
  await open(normal());
  await click("Manage");
  calls = [];
  await click("Delete mailbox");
  assert.deepEqual(asked(), []);
  await click("Cancel");
  assert.deepEqual(asked(), []);
  await click("Delete mailbox");
  await click("Delete");
  assert.equal(asked()[0], "DELETE " + BOX);
});

test("one change at a time", async () => {
  await open(normal({ "POST /mail/keys": [201, { key_id: "k2", secret: "made-up-key", label: "two" }] }));
  held = { call: "POST /mail/keys" };
  await send("Name of the new key", "two");
  await send("Name of the new key", "two");
  assert.equal(asked().filter((c) => c === "POST /mail/keys").length, 1);
  held.release();
  await settle();
  assert.match(page(), /made-up-key/);
});

// --- A secret is shown once ---

async function withPassword() {
  await open(normal());
  await click("Manage");
  await send("Device name", "laptop");
  assert.match(page(), /App password for laptop.*made-up-secret/);
}

const gone = () => {
  assert.equal(state.mail && state.mail.secret, null);
  assert.ok(!JSON.stringify(stored).includes("made-up-secret"));
  assert.ok(!read(root).includes("made-up-secret"));
};

test("a secret is dropped with its dismissal, its mailbox, its tab, the page and the sign-in", async () => {
  await withPassword();
  await click("Done");
  gone();

  await withPassword();
  await click("Close");
  gone();
  await click("Manage");
  gone();

  await withPassword();
  setProjectTab("overview");
  setProjectTab("mail");
  await settle();
  gone();

  await withPassword();
  navTo("account");
  navTo("console");
  await settle();
  gone();

  await withPassword();
  logout();
  assert.equal(state.mail, null);
  assert.ok(!read(root).includes("made-up-secret"));
});

// --- What an answer changes besides what was asked ---

test("asking again after an operator answered loads what the answer allows", async () => {
  for (const [now, shown] of [["approved", /example\.test/], ["revoked", /Mail that is waiting/]]) {
    await open({
      ...normal(approvalIs("requested")),
      "POST /mail/approval": [200, { state: now, revoked_unix: NOW }],
    });
    calls = [];
    await send("What you would use mail for", "staff");
    assert.match(page(), shown);
    assert.doesNotMatch(page(), /Loading\.\.\.|has to approve it/);
    assert.ok(asked().includes("GET /mail/plane"));
  }
});

test("sending the note as it stands keeps it", async () => {
  await open({ "GET /mail/approval": [200, { state: "requested", requested_unix: NOW, request_note: "staff" }] });
  await submit("What you would use mail for");
  assert.deepEqual(calls.at(-1).body, { note: "staff" });
});

test("a removed domain's check results go with it", async () => {
  await open(normal({
    "POST /mail/domains/example.test/verify": [200, { checks: [{ type: "MX", name: "x.example.test", result: "ok" }] }],
    "DELETE /mail/domains/example.test": [204, null],
  }));
  await click("Check records");
  assert.match(page(), /found/);
  await click("Remove");
  await click("Remove");
  assert.ok(asked().includes("DELETE /mail/domains/example.test"));
  assert.doesNotMatch(page(), /found/);
});

test("a secret doesn't outlive what it opens", async () => {
  await withPassword();
  await click("Delete mailbox");
  await click("Delete");
  gone();

  await open(normal({
    "POST /mail/keys": [201, { key_id: "k1", secret: "made-up-secret", label: "shop app" }],
    "DELETE /mail/keys/k1": [204, null],
  }));
  await send("Name of the new key", "shop app");
  assert.match(page(), /made-up-secret/);
  await click("Revoke");
  await click("Revoke");
  gone();
});

test("a secret that arrives on another page isn't kept", async () => {
  await open(normal());
  await click("Manage");
  held = { call: "POST " + BOX + "/passwords" };
  await send("Device name", "laptop");
  navTo("account");
  held.release();
  await settle();
  assert.equal(state.mail.secret, null);
  navTo("console");
});

test("suspending says the setup link ends, and reads it again", async () => {
  await open(normal({
    ["GET " + BOX + "/setup-link"]: [200, { created_unix: NOW, expires_unix: NOW + 600 }],
    ["PATCH " + BOX]: [200, { ...ALEX, state: "suspended" }],
  }));
  await click("Manage");
  await click("Suspend");
  assert.match(page(), /setup link stops working/);
  calls = [];
  await click("Suspend");
  assert.ok(asked().includes("GET " + BOX + "/setup-link"));
});

test("a refusal reads again what the page had wrong", async () => {
  await open(normal({
    ["GET " + BOX + "/setup-link"]: [200, { created_unix: NOW, expires_unix: NOW + 600 }],
    ["DELETE " + BOX + "/setup-link"]: [404, { error: "no setup link is open" }],
  }));
  await click("Manage");
  await click("Cancel link");
  routes["GET " + BOX + "/setup-link"] = [200, null];
  await click("Cancel link");
  assert.match(page(), /no setup link is open/);
  assert.equal(buttons("Cancel link").length, 0);
});

test("an export already running is read, and offered to refresh", async () => {
  await open(normal({
    "GET /_console/projects/alpha/buckets": [200, { buckets: [{ name: "b" }] }],
    ["POST " + BOX + "/export"]: [409, { error: "an export is running already" }],
  }));
  await click("Manage");
  routes["GET " + BOX + "/export"] = [200, { state: "running", asked_unix: NOW, bucket: "b", key: "k" }];
  await submit("Bucket");
  assert.match(page(), /is running already.*Running: asked/);
  assert.equal(buttons("Refresh").length, 1);
});
