// The console's token changes (sites/console/js/account-api.js) against a made-up server:
// `node --test tools/console-token.test.mjs`. Nothing leaves the process.
import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

// Just enough of a browser for the modules to load and `render` to run.
const element = () => ({ appendChild() {}, querySelector: () => null, setAttribute() {}, addEventListener() {} });
const stored = new Map();
const fake = {
  document: { getElementById: element, createElement: element, createTextNode: element, addEventListener() {} },
  localStorage: {
    getItem: (k) => stored.get(k) ?? null,
    setItem: (k, v) => stored.set(k, v),
    removeItem: (k) => stored.delete(k),
  },
  window: { addEventListener() {} },
};
for (const [name, value] of Object.entries(fake)) {
  Object.defineProperty(globalThis, name, { value, configurable: true });
}

// The server: `answer(call, token)` gives [status, body], or throws for no answer at all.
let answer;
let calls;
globalThis.fetch = async (url, opts = {}) => {
  const call = (opts.method || "GET") + " " + new URL(url).pathname;
  const token = opts.headers.Authorization?.replace("Bearer ", "");
  calls.push(call + " " + token);
  const [status, data] = answer(call, token);
  return { status, ok: status < 300, json: async () => data };
};

const js = "../sites/console/js/";
const { TOKEN_KEY, EMAIL_KEY, state } = await import(js + "state.js");
const { api } = await import(js + "api.js");
const { newToken, replaceToken } = await import(js + "account-api.js");

const settle = async () => {
  for (let i = 0; i < 5; i++) await new Promise((done) => setImmediate(done));
};

beforeEach(() => {
  calls = [];
  stored.clear();
  stored.set(TOKEN_KEY, "old");
  stored.set(EMAIL_KEY, "a@example.com");
  Object.assign(state, {
    token: "old", email: "a@example.com", view: "account",
    revealedToken: null, accountError: null, accountLoading: false,
  });
});

test("the new token is stored before its first use", async () => {
  answer = (call) => {
    if (call === "POST /me/token/replace") return [200, { token: "new" }];
    assert.equal(stored.get(TOKEN_KEY), "new");
    return [200, {}];
  };
  replaceToken();
  await settle();
  assert.deepEqual(calls, ["POST /me/token/replace old", "GET /me new"]);
  assert.deepEqual([state.token, state.revealedToken, state.revealedTokenReplaced], ["new", "new", true]);
  assert.deepEqual([state.accountLoading, state.accountError], [false, null]);
});

test("without an answer the old token stays", async () => {
  answer = () => { throw new Error("offline"); };
  replaceToken();
  await settle();
  assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.revealedToken], ["old", "old", null]);
  assert.deepEqual([state.accountLoading, state.accountError], [false, "offline"]);
});

test("a first use without an answer keeps the new token", async () => {
  answer = (call) => {
    if (call === "GET /me") throw new Error("offline");
    return [200, { token: "new" }];
  };
  replaceToken();
  await settle();
  assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.revealedToken], ["new", "new", "new"]);
});

test("a new token that was replaced itself gives way to the old one", async () => {
  answer = (call) => (call === "GET /me" ? [401, {}] : [200, { token: "new" }]);
  replaceToken();
  await settle();
  assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.revealedToken], ["old", "old", null]);
  assert.match(state.accountError, /try again/);
  assert.equal(state.view, "account");
});

test("another token leaves this browser's alone", async () => {
  answer = () => [200, { token: "ci" }];
  newToken();
  await settle();
  assert.deepEqual(calls, ["POST /me/token old"]);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], ["old", "old"]);
  assert.deepEqual([state.revealedToken, state.revealedTokenReplaced], ["ci", false]);
});

test("a tab with the replaced token goes on with the stored one", async () => {
  stored.set(TOKEN_KEY, "new");
  answer = (_, token) => (token === "new" ? [200, { ok: 1 }] : [401, {}]);
  assert.deepEqual(await api("GET", "/projects"), { ok: 1 });
  assert.equal(state.token, "new");
});

test("it signs out if the stored one is no good, or another account's", async () => {
  answer = () => [401, {}];
  stored.set(TOKEN_KEY, "new");
  await assert.rejects(api("GET", "/projects"), /sign in again/);
  assert.deepEqual(calls, ["GET /projects old", "GET /projects new"]);
  assert.equal(stored.has(TOKEN_KEY), false);

  calls = [];
  Object.assign(state, { token: "old", email: "a@example.com" });
  stored.set(TOKEN_KEY, "theirs");
  stored.set(EMAIL_KEY, "b@example.com");
  await assert.rejects(api("GET", "/projects"), /sign in again/);
  assert.deepEqual(calls, ["GET /projects old"]);
});
