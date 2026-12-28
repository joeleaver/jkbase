// The console's token changes (sites/console/js/account-api.js) against a made-up server:
// `node --test tools/console-token.test.mjs`. Nothing leaves the process.
import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

// Just enough of a browser for the modules to load and `render` to run.
const element = () => ({ appendChild() {}, querySelector: () => null, setAttribute() {}, addEventListener() {} });
const stored = new Map();
let held = Promise.resolve();
const fake = {
  document: { getElementById: element, createElement: element, createTextNode: element, addEventListener() {} },
  localStorage: {
    getItem: (k) => stored.get(k) ?? null,
    setItem: (k, v) => stored.set(k, v),
    removeItem: (k) => stored.delete(k),
  },
  window: { addEventListener() {} },
  navigator: { locks: { request: (_, work) => (held = held.then(work, work)) } },
};
for (const [name, value] of Object.entries(fake)) {
  Object.defineProperty(globalThis, name, { value, configurable: true });
}

// The server: `answer(call, token)` gives [status, body], or throws for no answer at all.
let answer;
let calls;
let bodies;
globalThis.fetch = async (url, opts = {}) => {
  const call = (opts.method || "GET") + " " + new URL(url).pathname;
  const token = opts.headers.Authorization?.replace("Bearer ", "");
  calls.push(call + " " + token);
  bodies.push(opts.body);
  const [status, data] = answer(call, token);
  return { status, ok: status < 300, json: async () => data };
};

const js = "../sites/console/js/";
const { TOKEN_KEY, EMAIL_KEY, state } = await import(js + "state.js");
const { api, logout, verifyToken } = await import(js + "api.js");
const { newToken, replaceToken } = await import(js + "account-api.js");
const { downloadObject, objApi, uploadObject } = await import(js + "objects-api.js");

const settle = async () => {
  for (let i = 0; i < 5; i++) await new Promise((done) => setImmediate(done));
};

beforeEach(() => {
  calls = [];
  bodies = [];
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
  assert.equal(state.revealedTokenReplaced, false, "the old one hasn't ended for sure");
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
  assert.deepEqual([state.revealedToken, state.revealedTokenReplaced], ["ci", null]);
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
  assert.deepEqual([stored.get(TOKEN_KEY), stored.get(EMAIL_KEY)], ["theirs", "b@example.com"]);
  assert.deepEqual([state.token, state.view], [null, "auth"]);
});

test("a tab that loads with a refused token leaves another account's sign-in", async () => {
  answer = () => {
    stored.set(TOKEN_KEY, "theirs");
    stored.set(EMAIL_KEY, "b@example.com");
    return [401, {}];
  };
  verifyToken();
  await settle();
  assert.deepEqual([stored.get(TOKEN_KEY), state.token, state.view], ["theirs", null, "auth"]);
});

test("signing out takes the token another tab stored too", () => {
  stored.set(TOKEN_KEY, "new");
  logout();
  assert.deepEqual([state.token, stored.size], [null, 0]);
});

test("a refused request isn't repeated as someone who signed in since", async () => {
  answer = () => {
    signInAsB();
    return [401, {}];
  };
  await assert.rejects(api("POST", "/projects", { name: "x" }), /sign-in changed/);
  assert.deepEqual(calls, ["POST /projects old"]);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], ["b", "b"]);
});

test("a replace that waited doesn't replace the token of someone who signed in since", async () => {
  let release;
  held = new Promise((done) => (release = done));
  answer = () => [200, { token: "new" }];
  replaceToken();
  signInAsB();
  release();
  await settle();
  assert.deepEqual(calls, []);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], ["b", "b"]);
  assert.match(state.accountError, /not replaced/);
});

test("another token isn't shown to someone who signed in since", async () => {
  answer = () => {
    signInAsB();
    return [200, { token: "ci" }];
  };
  newToken();
  await settle();
  assert.deepEqual([state.token, state.revealedToken], ["b", null]);
});

test("a replace that waited for another tab's replaces that tab's token", async () => {
  let release;
  held = new Promise((done) => (release = done));
  answer = (call, token) => {
    if (call === "GET /me") return [200, {}];
    return token === "theirs" ? [200, { token: "new" }] : [401, {}];
  };
  replaceToken();
  await settle();
  assert.deepEqual(calls, []);
  stored.set(TOKEN_KEY, "theirs");
  release();
  await settle();
  assert.deepEqual(calls, ["POST /me/token/replace theirs", "GET /me new"]);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], ["new", "new"]);
});

test("the storage view goes on with the stored token too", async () => {
  Object.assign(state, { currentBucket: "b", currentPrefix: "" });
  answer = (_, token) => (token === "new" ? [200, {}] : [401, {}]);
  for (const request of [
    () => objApi("GET", "/_console/x"),
    () => uploadObject("p", { name: "f", type: "" }),
    () => downloadObject("p", "f"),
  ]) {
    calls = [];
    bodies = [];
    state.token = "old";
    stored.set(TOKEN_KEY, "new");
    request();
    await settle();
    assert.match(calls[0], / old$/);
    assert.equal(calls[1], calls[0].replace(/old$/, "new"));
    assert.equal(bodies[1], bodies[0]);
    assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.view], ["new", "new", "account"]);
  }
});

test("signed out while it was asked for: the new token isn't kept", async () => {
  answer = () => {
    stored.delete(TOKEN_KEY);
    state.token = null;
    return [200, { token: "new" }];
  };
  replaceToken();
  await settle();
  assert.deepEqual(calls, ["POST /me/token/replace old"]);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], [null, undefined]);
});

// Signing out and in again in this tab, as someone else.
const signInAsB = () => {
  stored.set(TOKEN_KEY, "b");
  stored.set(EMAIL_KEY, "b@example.com");
  Object.assign(state, { token: "b", email: "b@example.com" });
};

test("signed in as someone else while it was asked for: theirs stays", async () => {
  answer = () => {
    signInAsB();
    return [200, { token: "new" }];
  };
  replaceToken();
  await settle();
  assert.deepEqual(calls, ["POST /me/token/replace old"]);
  assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.revealedToken], ["b", "b", null]);
});

test("signed in as someone else during the first use: theirs stays, the new one isn't shown", async () => {
  for (const status of [200, 401]) {
    Object.assign(state, { token: "old", email: "a@example.com" });
    stored.set(TOKEN_KEY, "old");
    stored.set(EMAIL_KEY, "a@example.com");
    answer = (call) => {
      if (call !== "GET /me") return [200, { token: "new" }];
      signInAsB();
      return [status, {}];
    };
    replaceToken();
    await settle();
    assert.deepEqual([state.token, stored.get(TOKEN_KEY), state.revealedToken], ["b", "b", null]);
  }
});

test("a browser without locks replaces too", async () => {
  const { locks } = navigator;
  navigator.locks = undefined;
  answer = () => [200, { token: "new" }];
  replaceToken();
  await settle();
  navigator.locks = locks;
  assert.deepEqual([state.token, stored.get(TOKEN_KEY)], ["new", "new"]);
});

test("several requests refused at once say the session expired", async () => {
  answer = () => [401, {}];
  state.revealedToken = "shown";
  const said = await Promise.all([1, 2].map(() => api("GET", "/x").catch((e) => e.message)));
  assert.deepEqual(said, Array(2).fill("Session expired. Please sign in again."));
  assert.equal(stored.get(TOKEN_KEY), undefined);
  assert.equal(state.revealedToken, null, "nothing is left for who signs in next");
});
