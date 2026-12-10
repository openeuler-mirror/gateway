// Run with: node --test crates/boom-dashboard/tests/frontend_inflight_scope.test.cjs
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

function makeElement(initial = {}) {
  const listeners = new Map();
  const classes = new Set(initial.classes || []);
  return {
    innerHTML: "",
    value: initial.value ?? "",
    style: {},
    dataset: initial.dataset || {},
    classList: {
      add(c) { classes.add(c); },
      remove(c) { classes.delete(c); },
      contains(c) { return classes.has(c); },
    },
    addEventListener(type, listener) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(listener);
    },
    querySelectorAll() {
      return [];
    },
  };
}

function loadApp() {
  const inflightEl = makeElement();
  const elements = new Map([
    ["modal-overlay", makeElement()],
    ["quota-overview-wrap", makeElement()],
    ["inflight-table-wrap", inflightEl],
  ]);
  const window = {};
  const storage = { getItem() { return null; }, setItem() {}, removeItem() {} };
  const context = vm.createContext({
    window,
    localStorage: storage,
    sessionStorage: storage,
    document: {
      addEventListener() {},
      getElementById: (id) => elements.get(id) || null,
      createElement: () => ({
        set textContent(value) {
          this.innerHTML = String(value ?? "")
            .replace(/&/g, "&amp;")
            .replace(/</g, "&lt;")
            .replace(/>/g, "&gt;");
        },
      }),
    },
    t: (key, args) => key + (args ? JSON.stringify(args) : ""),
    console: { error() {}, warn() {} },
    setTimeout: () => 1,
    clearTimeout: () => {},
    AbortController,
    URLSearchParams,
    fetch: () => Promise.resolve({ ok: true, status: 200, json: async () => ({}) }),
  });
  const source = readFileSync(join(__dirname, "../src/frontend/app.js"), "utf8");
  vm.runInContext(
    source.replace(/\}\)\(\);\s*$/, `
      window.inflightScopeTest = {
        renderInflightTable,
      };
    })();`),
    context
  );
  return { window, inflightEl, source };
}

test("i18n defines inflight_scope keys in both en and zh", () => {
  const i18nSource = readFileSync(join(__dirname, "../src/frontend/i18n.js"), "utf8");
  const keys = [
    "form.model.inflight_scope",
    "form.model.inflight_scope.per_node",
    "form.model.inflight_scope.cluster",
    "tip.model.inflight_scope",
  ];
  for (const key of keys) {
    const matches = i18nSource.match(new RegExp(`"${key.replace(/\./g, "\\.")}"\\s*:`, "g")) || [];
    assert.equal(matches.length, 2, `expected 2 language entries for ${key}, got ${matches.length}`);
  }
});

test("model form wires inflight_scope select and submit payload", () => {
  const { source } = loadApp();
  assert.match(source, /<select id="m-model-inflight-scope">/);
  assert.match(source, /inflight_scope:\s*document\.getElementById\("m-model-inflight-scope"\)\.value \|\| "per_node"/);
});

test("renderInflightTable displays exact cluster cap for uneven split and per_node sum", () => {
  const { window, inflightEl } = loadApp();
  window.inflightScopeTest.renderInflightTable(
    {
      self_instance_id: "self-0",
      deployments: [
        {
          model: "deepseek-cluster",
          deployment_id: "dep-cluster",
          fc_queue: 0,
          in_reqs: 1,
          in_reqs_max: 12,
          in_reqs_configured_max: 35,
          inflight_scope: "cluster",
          in_context: 0,
          in_context_max: 0,
          queued_keys: [],
          key_stats: [],
        },
        {
          model: "qwen-per-node",
          deployment_id: "dep-per-node",
          fc_queue: 0,
          in_reqs: 1,
          in_reqs_max: 20,
          in_reqs_configured_max: 20,
          inflight_scope: "per_node",
          in_context: 0,
          in_context_max: 0,
          queued_keys: [],
          key_stats: [],
        },
      ],
      peers: {
        "peer-1": {
          inflight: {
            "dep-cluster": { fc_queue: 0, in_reqs: 1, in_reqs_max: 12, in_context: 0, in_context_max: 0 },
            "dep-per-node": { fc_queue: 0, in_reqs: 1, in_reqs_max: 20, in_context: 0, in_context_max: 0 },
          },
        },
        "peer-2": {
          inflight: {
            "dep-cluster": { fc_queue: 0, in_reqs: 1, in_reqs_max: 11, in_context: 0, in_context_max: 0 },
            "dep-per-node": { fc_queue: 0, in_reqs: 1, in_reqs_max: 20, in_context: 0, in_context_max: 0 },
          },
        },
      },
    },
    null
  );
  // Cluster mode sums 12 + 12 + 11 = 35 (not 12 * 3 = 36).
  assert.match(inflightEl.innerHTML, /<span class="sum-sigma">Σ<\/span>3 \/ 35<\/span>/);
  // Per-node mode sums 20 * 3 = 60.
  assert.match(inflightEl.innerHTML, /<span class="sum-sigma">Σ<\/span>3 \/ 60<\/span>/);
});
