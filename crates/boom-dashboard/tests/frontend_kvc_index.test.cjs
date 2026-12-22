// Run with: node --test crates/boom-dashboard/tests/frontend_kvc_index.test.cjs
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

function makeElement(id) {
  const classes = new Set();
  const el = {
    id,
    innerHTML: "",
    value: "",
    checked: false,
    style: {},
    dataset: {},
    classList: {
      add(c) { classes.add(c); },
      remove(c) { classes.delete(c); },
      toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      contains(c) { return classes.has(c); },
    },
    addEventListener() {},
    setAttribute() {},
    getAttribute() { return null; },
    querySelector() { return null; },
    querySelectorAll() { return []; },
    getBoundingClientRect() { return { top: 0, left: 0, width: 0, bottom: 0 }; },
  };
  // esc() in app.js round-trips textContent→innerHTML on a created div;
  // mirror that so escaped strings survive (test data has no HTML specials).
  let text = "";
  Object.defineProperty(el, "textContent", {
    get() { return text; },
    set(v) { text = String(v); el.innerHTML = text; },
  });
  return el;
}

function loadApp() {
  const elements = new Map([
    ["modal-overlay", makeElement("modal-overlay")],
    ["quota-overview-wrap", makeElement("quota-overview-wrap")],
    ["inflight-table-wrap", makeElement("inflight-table-wrap")],
    ["page-login", makeElement("page-login")],
    ["chat-queue-status", makeElement("chat-queue-status")],
    ["kvc-index-wrap", makeElement("kvc-index-wrap")],
  ]);
  let fetchImpl = async () => ({
    status: 200,
    ok: true,
    json: async () => ({ healthy: true, active: [], history: [], requests: [] }),
  });
  const storage = {
    getItem() { return null; },
    setItem() {},
    removeItem() {},
  };
  const window = {
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent() {},
    innerWidth: 1024,
    innerHeight: 768,
  };
  const context = vm.createContext({
    window,
    document: {
      documentElement: { dataset: {}, style: { setProperty() {} } },
      addEventListener() {},
      getElementById: (id) => elements.get(id) || null,
      querySelector: () => null,
      querySelectorAll: () => [],
      createElement: () => makeElement("created"),
      body: makeElement("body"),
    },
    localStorage: storage,
    sessionStorage: storage,
    location: { hash: "#/admin/debug" },
    confirm: () => true,
    alert() {},
    setTimeout: () => 0,
    clearTimeout() {},
    setInterval: () => 0,
    clearInterval() {},
    AbortController,
    URLSearchParams,
    fetch: (url, opts) => fetchImpl(url, opts),
    // app.js calls the i18n global t() bare. Keys under test carry {var}
    // placeholders that live in the dictionary VALUE, so a key-only mock
    // would drop the interpolated numbers — provide the few templates we
    // assert on and interpolate exactly like i18n.js does.
    t: (key, vars) => {
      const T = {
        "debug.kvc_index.fill_sub": "{blocks} / {max} blocks",
        "debug.kvc_index.meta":
          "block_size {bs} B · TTL {ttl} · TTL pending {tpending} · shells {shells} ({pct}) · sweep: {runs} runs · last {since} · pending {spending}",
      };
      let s = T[key] || key;
      if (vars) {
        for (const k of Object.keys(vars)) s = s.split("{" + k + "}").join(String(vars[k]));
      }
      return s;
    },
    console: { error() {}, warn() {}, log() {} },
  });
  const source = readFileSync(join(__dirname, "../src/frontend/app.js"), "utf8");
  vm.runInContext(
    source.replace(/\}\)\(\);\s*$/, `
      window.kvcIndexTest = { renderKvcIndex, fmtSweepAge };
    })();`),
    context
  );
  return {
    app: window.kvcIndexTest,
    wrap: elements.get("kvc-index-wrap"),
  };
}

test("renderKvcIndex shows the disabled note when enabled is false", () => {
  const { app, wrap } = loadApp();
  app.renderKvcIndex({ enabled: false });
  assert.ok(wrap.innerHTML.includes("debug.kvc_index.disabled"), wrap.innerHTML);
  assert.ok(!wrap.innerHTML.includes("kcs-grid"), "no cards when disabled");
});

test("renderKvcIndex computes fill pct with warn/danger thresholds", () => {
  const { app, wrap } = loadApp();
  app.renderKvcIndex({
    enabled: true,
    block_size: 512,
    blocks: 9000,
    max_blocks: 10000,
    nodes: 9500,
    shells: 500,
    ttl_secs: 600,
    ttl_pending: 12,
    models: [{ model: "m1", blocks: 9000 }],
    sweep_attempts: 3,
    sweep_pending: false,
    sweep_ever_ran: true,
    sweep_since_last_ms: 42000,
  });
  assert.ok(wrap.innerHTML.includes("90.0%"), "fill pct value");
  assert.ok(wrap.innerHTML.includes('progress-fill danger'), ">=90% → danger");
  assert.ok(wrap.innerHTML.includes("9,000 / 10,000"), "blocks / capacity sub-line");
  assert.ok(wrap.innerHTML.includes("shells 500 (5.3%)"), "shells moved into the meta line");
  assert.ok(wrap.innerHTML.includes("common.no"), "sweep pending flag rendered");

  app.renderKvcIndex({
    enabled: true, blocks: 750, max_blocks: 1000, nodes: 800, shells: 25,
    models: [], sweep_ever_ran: false,
  });
  assert.ok(wrap.innerHTML.includes("75.0%"));
  assert.ok(wrap.innerHTML.includes('progress-fill warn'), ">=70% → warn");
  assert.ok(wrap.innerHTML.includes("debug.kvc_index.sweep_never"), "never swept");

  app.renderKvcIndex({
    enabled: true, blocks: 0, max_blocks: 1000, nodes: 0, shells: 0,
    models: [], sweep_ever_ran: false,
  });
  assert.ok(wrap.innerHTML.includes("debug.kvc_index.no_data"), "zero-blocks note");
  assert.ok(
    wrap.innerHTML.includes('progress-fill"'),
    "below thresholds → no warn/danger modifier class"
  );
});

test("renderKvcIndex renders the per-model blocks table", () => {
  const { app, wrap } = loadApp();
  app.renderKvcIndex({
    enabled: true,
    block_size: 512,
    blocks: 30,
    max_blocks: 100,
    nodes: 40,
    shells: 10,
    models: [
      { model: "qwen3-32b", blocks: 21 },
      { model: "glm-4.6", blocks: 9 },
    ],
    sweep_ever_ran: false,
  });
  assert.ok(wrap.innerHTML.includes("data-table"), "table rendered");
  assert.ok(wrap.innerHTML.includes("qwen3-32b"));
  assert.ok(wrap.innerHTML.includes("glm-4.6"));
  assert.ok(wrap.innerHTML.includes("21"), "qwen3-32b block count");
  assert.ok(wrap.innerHTML.includes("9"), "glm-4.6 block count");
  assert.ok(wrap.innerHTML.includes("70.0%"), "21/30 share");
  assert.ok(wrap.innerHTML.includes("30.0%"), "9/30 share");
  assert.equal(
    wrap.innerHTML.split("kcs-cell").length - 1,
    1,
    "single card — prefix-trees and nodes cards removed"
  );
});

test("fmtSweepAge humanizes sweep age", () => {
  const { app } = loadApp();
  assert.equal(app.fmtSweepAge(500), "500 ms");
  assert.equal(app.fmtSweepAge(42000), "42 s");
  assert.equal(app.fmtSweepAge(300000), "5.0 min");
  assert.equal(app.fmtSweepAge(7200000), "2.0 h");
});
