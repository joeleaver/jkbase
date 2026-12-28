// The console's disk-backup changes (sites/console/js/disk-backup-api.js) against made-up answers:
// `node --test tools/console-disk-backup.test.mjs`. Nothing leaves the process. It lives here
// because everything under sites/console is published.
import assert from "node:assert/strict";
import { test } from "node:test";

// Just enough of a browser for the modules to load and `render` to run.
const element = () => ({ appendChild() {}, querySelector: () => null, setAttribute() {}, addEventListener() {} });
const fake = {
  document: { getElementById: element, createElement: element, createTextNode: element, addEventListener() {} },
  localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
  window: { addEventListener() {} },
};
for (const [name, value] of Object.entries(fake)) {
  Object.defineProperty(globalThis, name, { value, configurable: true });
}

// Requests about backups wait here until a test answers them; the rest are never answered.
let waiting = [];
globalThis.fetch = (url, opts) => {
  if (!/\/backup(\/disk)?$/.test(url)) return new Promise(() => {});
  return new Promise((resolve, reject) => {
    waiting.push({
      call: opts.method + " " + new URL(url).pathname,
      body: opts.body && JSON.parse(opts.body),
      answer(data, status = 200) {
        resolve({ status, ok: status < 300, json: async () => data });
      },
      fail: () => reject(new Error("offline")),
    });
  });
};

const js = "../sites/console/js/";
const { state } = await import(js + "state.js");
const { loadDiskBackup, setDiskBackup } = await import(js + "disk-backup-api.js");
const { openProject } = await import(js + "project.js");
const { renderDiskBackupPanel } = await import(js + "views/disk-backup.js");

const settle = () => new Promise((done) => setImmediate(done));

// The one request waiting, which must be `call`.
async function request(call) {
  await settle();
  assert.deepEqual(waiting.map((r) => r.call), [call]);
  return waiting.pop();
}

async function nothingAsked() {
  await settle();
  assert.deepEqual(waiting.map((r) => r.call), []);
}

const disk = (enabled, price = 300000) => ({
  enabled,
  pricing: { micro_usd_per_gb_month: price, gb_bytes: 1000000000 },
});
const summary = (id, d) => ({ project_id: id, disk: d });
const GET = (id) => "GET /projects/" + id + "/backup";
const POST = (id) => "POST /projects/" + id + "/backup/disk";

// Opens a project; its backup answer is still to come.
async function opening(id) {
  state.projectTab = "storage";
  openProject({ id, name: id });
  return request(GET(id));
}

// Opens a project whose disk is `d`, with the confirmation of a change showing.
async function confirming(d, id = "alpha") {
  waiting = [];
  (await opening(id)).answer(summary(id, d));
  await settle();
  state.diskBackupConfirm = { enable: !d.enabled, shown: d };
  return state.diskBackupConfirm;
}

test("the price sent is the one shown, not a newer one", async () => {
  const confirm = await confirming(disk(false, 300000));
  state.diskBackup = summary("alpha", disk(false, 400000));
  setDiskBackup("alpha", confirm);
  assert.equal(state.diskBackupBusy, true);
  const post = await request(POST("alpha"));
  assert.deepEqual(post.body, { enabled: true, micro_usd_per_gb_month: 300000 });
  post.answer(disk(true));
  (await request(GET("alpha"))).answer(summary("alpha", disk(true)));
  await settle();
  assert.equal(state.diskBackup.disk.enabled, true);
  assert.equal(state.diskBackupBusy, false);
  assert.equal(state.diskBackupConfirm, null);
});

test("a 409 for a changed price asks again at the new one", async () => {
  setDiskBackup("alpha", await confirming(disk(false)));
  (await request(POST("alpha"))).answer({ error: "the price isn't the one" }, 409);
  (await request(GET("alpha"))).answer(summary("alpha", disk(false, 400000)));
  await settle();
  assert.equal(state.diskBackupConfirm.shown.pricing.micro_usd_per_gb_month, 400000);
  assert.match(state.diskBackupError, /^The price has changed\./);
  assert.equal(state.diskBackupBusy, false);
});

test("a 409 at the same price passes the server's words on", async () => {
  setDiskBackup("alpha", await confirming(disk(false)));
  (await request(POST("alpha"))).answer({ error: "no disk" }, 409);
  (await request(GET("alpha"))).answer(summary("alpha", disk(false)));
  await settle();
  assert.equal(state.diskBackupConfirm, null);
  assert.equal(state.diskBackupError, "no disk");
});

test("an answer overtaken by a later load is dropped", async () => {
  waiting = [];
  const first = await opening("alpha");
  loadDiskBackup("alpha");
  const second = await request(GET("alpha"));
  second.answer(summary("alpha", disk(true)));
  await settle();
  first.answer(summary("alpha", disk(false)));
  await settle();
  assert.equal(state.diskBackup.disk.enabled, true);
});

for (const enable of [true, false]) {
  test(`turned ${enable ? "on" : "off"} is shown so when the reload fails`, async () => {
    setDiskBackup("alpha", await confirming(disk(!enable)));
    (await request(POST("alpha"))).answer(disk(enable));
    (await request(GET("alpha"))).fail();
    await settle();
    assert.equal(state.diskBackup.disk.enabled, enable);
    assert.equal(state.diskBackupError, null);
    assert.equal(state.diskBackupBusy, false);
  });
}

for (const status of [200, 409]) {
  test(`a ${status} for a project since left doesn't drop the open one's card`, async () => {
    setDiskBackup("alpha", await confirming(disk(false)));
    const post = await request(POST("alpha"));
    const beta = await opening("beta");
    post.answer(status === 200 ? disk(true) : { error: "no" }, status);
    await nothingAsked();
    beta.answer(summary("beta", disk(true)));
    await settle();
    assert.equal(state.diskBackup.project_id, "beta");
    assert.equal(state.diskBackupBusy, false);
    assert.equal(state.diskBackupError, null);
  });
}

test("a project left during the reload gets nothing of the change", async () => {
  setDiskBackup("alpha", await confirming(disk(false)));
  (await request(POST("alpha"))).answer(disk(true));
  const reload = await request(GET("alpha"));
  (await opening("beta")).answer(summary("beta", disk(false)));
  await settle();
  state.diskBackupBusy = true;
  reload.answer(summary("alpha", disk(true)));
  await settle();
  assert.equal(state.diskBackup.project_id, "beta");
  assert.equal(state.diskBackupBusy, true);
});

// The panel's words, from elements that keep what is put in them.
function panelText(d, unreadable, on = true) {
  const node = (text) => ({ text, kids: [], appendChild(k) { this.kids.push(k); },
    setAttribute() {}, addEventListener() {} });
  const was = [document.createElement, document.createTextNode];
  [document.createElement, document.createTextNode] = [() => node(""), node];
  try {
    state.diskBackup = { ...summary("alpha", d), unreadable, on };
    const read = (n) => n.text + " " + n.kids.map(read).join(" ");
    const panel = renderDiskBackupPanel({ id: "alpha", name: "alpha" });
    return panel && read(panel).replace(/\s+/g, " ");
  } finally {
    [document.createElement, document.createTextNode] = was;
  }
}

test("the last try is shown with why it failed, in our words only", () => {
  state.diskBackupConfirm = null;
  const at = Math.floor(Date.now() / 1000) - 7200;
  const tried = (failed, enabled = true) =>
    panelText({ ...disk(enabled), last_attempt: { at_unix: at, failed } });
  assert.match(tried(undefined), /Last try 2h ago It worked\./);
  assert.doesNotMatch(tried(undefined), /failed/);
  assert.doesNotMatch(tried("too-big"), /worked/);
  assert.match(tried("too-big"), /Last try 2h ago It failed: the disk holds more than can be copied\./);
  for (const unknown of ["not-yet-thought-of", "toString"]) {
    assert.match(tried(unknown), /It failed: the server couldn't make the copy\./);
  }
  assert.doesNotMatch(tried("too-big", false), /Last try/);
  assert.doesNotMatch(panelText(disk(true)), /Last try/);
});

test("copies the server can't read of aren't said to be missing", () => {
  state.diskBackupConfirm = null;
  assert.match(panelText(disk(true)), /No copy yet/);
  for (const kind of ["disk", "unknown"]) {
    const text = panelText(disk(true), [kind]);
    assert.match(text, /can't be told/);
    assert.doesNotMatch(text, /No copy yet/);
    assert.match(panelText(undefined, [kind]), /can't be told/);
    assert.equal(panelText(undefined, [kind], false), null, "backups aren't offered");
  }
  assert.match(panelText(disk(true), ["files"]), /No copy yet/);
  assert.equal(panelText(undefined, []), null);
});
