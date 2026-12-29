// The console's CDN card (sites/console/js/views/cdn.js) against made-up answers:
// `node --test tools/console-cdn.test.mjs`. It lives here because everything under sites/console
// is published.
import assert from "node:assert/strict";
import { test } from "node:test";

const node = (tag) => ({
  tag, kids: [], style: {},
  appendChild(k) { this.kids.push(k); },
  setAttribute() {}, addEventListener() {}, querySelector: () => null,
});
const fake = {
  document: { getElementById: node, createElement: node, createTextNode: (t) => ({ text: String(t) }), addEventListener() {} },
  localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
  window: { addEventListener() {} },
};
for (const [name, value] of Object.entries(fake)) {
  Object.defineProperty(globalThis, name, { value, configurable: true });
}

const { state } = await import("../sites/console/js/state.js");
const { renderCdnPanel } = await import("../sites/console/js/views/cdn.js");

const text = (n) => (n == null ? "" : (n.text ?? n.textContent ?? "") + (n.kids || []).map(text).join(" "));
const GB = 1e9;
const month = (name, gb) => ({ month: name, delivered_bytes: gb * GB, origin_bytes: 0, by_region: {}, cost_micro_usd: 0 });
const summary = (over) => ({
  project_id: "game", offered: true, state: "on", budget_bytes: 2000 * GB,
  this_month: month("2026-12", 1600), earlier: [month("2026-11", 10)],
  usage_read_unix: 1790000000, late: "It can stop late.", pace: { state: "no_fresh_figures" },
  notices: [
    { month: "2026-12", percent: 80, used_bytes: 1600 * GB, budget_bytes: 2000 * GB },
    { month: "2026-11", percent: 100, used_bytes: 1, budget_bytes: 1 },
  ],
  ...over,
});
const shown = () => text(renderCdnPanel({ id: "game" }));

test("the owner sees this month's warnings and the use", () => {
  state.cdn = summary();
  assert.match(shown(), /80% of the budget is used/);
  assert.match(shown(), /1\.60? TB of 2(\.00?)? TB used/);
  assert.doesNotMatch(shown(), /2026-11: the budget is used up/);
  assert.match(shown(), /doesn't mean there is no traffic/);
  assert.match(shown(), /Figures read .+It can stop late/);
  const pace = { state: "measured", bytes_per_hour: 60 * GB, as_of_unix: 1790000000, ends_unix: 1790003600 };
  const n = { month: "2026-12", percent: 60, hours_left: 6, used_bytes: 1, budget_bytes: 2 };
  state.cdn = summary({ pace, notices: [n] });
  assert.match(shown(), /60\.00 GB an hour/);
  assert.match(shown(), /ends within 6 hours/);
  state.cdn = summary({ state: "over_budget" });
  assert.match(shown(), /Stopped/);
});

test("nothing where there is no CDN, and never another project's", () => {
  state.cdn = null;
  assert.equal(renderCdnPanel({ id: "game" }), null);
  state.cdn = summary({ offered: false, budget_bytes: 0 });
  assert.equal(renderCdnPanel({ id: "game" }), null);
  state.cdn = summary({ project_id: "other" });
  assert.equal(renderCdnPanel({ id: "game" }), null);
});
