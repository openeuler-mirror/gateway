// Run with: node --test crates/boom-dashboard/tests/frontend_config.test.cjs
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

function dashboard() {
  const elements = new Map();
  elements.set("modal-overlay", { addEventListener() {} });
  const calls = [];
  const alerts = [];
  const window = {};
  const storage = { getItem() { return null; }, setItem() {}, removeItem() {} };
  const context = vm.createContext({
    window,
    document: {
      addEventListener() {},
      getElementById: (id) => elements.get(id) || null,
      querySelector: () => null,
      querySelectorAll: () => [],
      createElement: () => ({
        classList: { add() {} },
        remove() {},
        set textContent(value) {
          this.innerHTML = String(value ?? "").replace(/&/g, "&amp;")
            .replace(/</g, "&lt;").replace(/>/g, "&gt;");
        },
      }),
    },
    localStorage: storage,
    sessionStorage: storage,
    confirm: () => true,
    alert: (msg) => alerts.push(msg),
    setTimeout: () => 0,
    clearTimeout: () => {},
    // api()'s timeout wrapper drives every fetch through an AbortController;
    // vm contexts do not inherit host globals.
    AbortController,
    clearInterval: () => {},
    setInterval: () => 0,
    fetch: async (url, opts = {}) => {
      const method = (opts.method || "GET").toUpperCase();
      const body = opts.body ? JSON.parse(opts.body) : null;
      calls.push({ url, method, body });
      return {
        status: 200,
        ok: true,
        json: async () => ({ ok: true }),
      };
    },
    t: (key) => key,
    console: { error() {}, warn() {} },
  });
  const source = readFileSync(join(__dirname, "../src/frontend/app.js"), "utf8");
  vm.runInContext(source.replace(/\}\)\(\);\s*$/, `
    window.configTest = {
      renderCardTrace,
      syncTraceFields: typeof syncTraceFields === "function" ? syncTraceFields : null,
      saveConfigSectionKind,
    };
  })();`), context);
  return { window, elements, calls, alerts };
}

function trace(overrides = {}) {
  return {
    enabled: true,
    capture_body: true,
    max_body_bytes: 131072,
    propagate_only: true,
    export_without_traceparent: false,
    metrics: { enabled: false },
    report_filter: {},
    otlp: {},
    ...overrides,
  };
}

test("trace options only show fields that apply to the selected switches", () => {
  const app = dashboard();
  const enabledWithoutBody = app.window.configTest.renderCardTrace(trace({ capture_body: false }));
  assert.match(enabledWithoutBody, /<div id="cfg-tr-capture-body-field">/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-max-body-field" class="field-full" hidden>/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-propagate-only-field" hidden>/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-export-without-traceparent-field">/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-metrics-field" class="field-full trace-metrics-row">/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-filter-section">/);
  assert.match(enabledWithoutBody, /<div id="cfg-tr-otlp-section">/);

  const disabledWithBody = app.window.configTest.renderCardTrace(trace({
    enabled: false,
    export_without_traceparent: true,
    metrics: { enabled: true },
  }));
  assert.match(disabledWithBody, /<div id="cfg-tr-capture-body-field" hidden>/);
  assert.match(disabledWithBody, /<div id="cfg-tr-max-body-field" class="field-full" hidden>/);
  assert.match(disabledWithBody, /<div id="cfg-tr-propagate-only-field">/);
  assert.match(disabledWithBody, /<div id="cfg-tr-export-without-traceparent-field" hidden>/);
  assert.match(disabledWithBody, /<div id="cfg-tr-metrics-field" class="field-full trace-metrics-row" hidden>/);
  assert.match(disabledWithBody, /<div id="cfg-tr-filter-section" hidden>/);
  assert.match(disabledWithBody, /<div id="cfg-tr-otlp-section" hidden>/);
  assert.doesNotMatch(disabledWithBody, /class="cfg-warn-note"/);
});

test("trace switch changes synchronize every conditional field and restore visible values", () => {
  const app = dashboard();
  for (const [id, checked] of [["cfg-tr-enabled", true], ["cfg-tr-capture-body", false]]) {
    app.elements.set(id, { checked });
  }
  for (const id of [
    "cfg-tr-capture-body-field",
    "cfg-tr-max-body-field",
    "cfg-tr-propagate-only-field",
    "cfg-tr-export-without-traceparent-field",
    "cfg-tr-metrics-field",
    "cfg-tr-filter-section",
    "cfg-tr-otlp-section",
  ]) {
    app.elements.set(id, { hidden: false });
  }
  assert.equal(typeof app.window.configTest.syncTraceFields, "function");

  app.window.configTest.syncTraceFields();
  assert.equal(app.elements.get("cfg-tr-capture-body-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-max-body-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-propagate-only-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-export-without-traceparent-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-metrics-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-filter-section").hidden, false);
  assert.equal(app.elements.get("cfg-tr-otlp-section").hidden, false);

  app.elements.get("cfg-tr-enabled").checked = false;
  app.elements.get("cfg-tr-capture-body").checked = true;
  app.window.configTest.syncTraceFields();
  assert.equal(app.elements.get("cfg-tr-capture-body-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-max-body-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-propagate-only-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-export-without-traceparent-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-metrics-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-filter-section").hidden, true);
  assert.equal(app.elements.get("cfg-tr-otlp-section").hidden, true);

  app.elements.get("cfg-tr-enabled").checked = true;
  app.window.configTest.syncTraceFields();
  assert.equal(app.elements.get("cfg-tr-capture-body-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-max-body-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-propagate-only-field").hidden, true);
  assert.equal(app.elements.get("cfg-tr-export-without-traceparent-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-metrics-field").hidden, false);
  assert.equal(app.elements.get("cfg-tr-filter-section").hidden, false);
  assert.equal(app.elements.get("cfg-tr-otlp-section").hidden, false);
});

test("trace checkboxes share a row while metrics stays separate", () => {
  const app = dashboard();
  const html = app.window.configTest.renderCardTrace(trace());
  assert.match(html, /<div class="field-full trace-checkbox-row">/);
  assert.match(html, /<div id="cfg-tr-metrics-field" class="field-full trace-metrics-row">/);
});

test("config cards submit atomic leaf-path patches without clobbering unexposed siblings", async () => {
  const app = dashboard();
  const setInputs = (entries) => {
    for (const [id, props] of Object.entries(entries)) {
      app.elements.set(id, { value: "", checked: false, ...props });
    }
  };

  // Server card: patches only host/port/workers (never wipes server.instance_id).
  setInputs({
    "cfg-server-host": { value: "0.0.0.0" },
    "cfg-server-port": { value: "4000" },
    "cfg-server-workers": { value: "8" },
  });
  await app.window.configTest.saveConfigSectionKind("server", {});
  const serverPut = app.calls.find((c) => c.method === "PUT" && c.url === "/dashboard/api/admin/config");
  assert.ok(serverPut, "expected batched PUT /admin/config for server card");
  assert.deepEqual(
    serverPut.body.patches.map((p) => p.path),
    ["server.host", "server.port", "server.workers"],
  );
  assert.equal(app.alerts.length, 0);

  // Prompt-log card: patches only form-managed paths (never overwrites whole
  // prompt_log section, so jsonl_export, segment.block_bytes, otlp.environment stay untouched).
  app.calls.length = 0;
  setInputs({
    "cfg-pl-ret-enabled": { checked: true },
    "cfg-pl-ret-max-age": { value: "7" },
    "cfg-pl-ret-max-total-gb": { value: "0" },
    "cfg-pl-ret-disk-pct": { value: "90" },
    "cfg-pl-enabled": { checked: true },
    "cfg-pl-dir": { value: "/data/prompt_logs" },
    "cfg-pl-capture": { checked: false },
    "cfg-pl-excluded-keys": { value: "" },
    "cfg-pl-excluded-teams": { value: "" },
    "cfg-pl-record-headers": { value: "x-trace-id" },
    "cfg-pl-seg-max-mb": { value: "256" },
    "cfg-pl-otlp-enabled": { checked: false },
    "cfg-pl-otlp-endpoint": { value: "" },
    "cfg-pl-otlp-service-name": { value: "boom-gateway" },
    "cfg-pl-otlp-service-version": { value: "" },
    "cfg-pl-otlp-timeout-secs": { value: "10" },
    "cfg-pl-otlp-batch-size": { value: "512" },
    "cfg-pl-otlp-flush-interval-secs": { value: "5" },
    "cfg-pl-otlp-max-attribute-bytes": { value: "4096" },
    "cfg-pl-otlp-headers": { value: '{"Authorization":"****"}' },
    "cfg-pl-otlp-max-queue-size": { value: "10000" },
    "cfg-pl-otlp-max-queue-bytes": { value: "67108864" },
  });
  await app.window.configTest.saveConfigSectionKind("prompt_log", {});
  const plConfigPuts = app.calls.filter((c) => c.method === "PUT" && c.url === "/dashboard/api/admin/config");
  assert.equal(plConfigPuts.length, 1, "expected a single atomic PUT /admin/config");
  const plPaths = plConfigPuts[0].body.patches.map((p) => p.path);
  assert.ok(!plPaths.includes("prompt_log"), "must not overwrite whole prompt_log section");
  assert.ok(!plPaths.some((p) => p.startsWith("prompt_log.jsonl_export")), "must not touch jsonl_export");
  assert.ok(plPaths.includes("prompt_log.segment.max_segment_mb"));
  assert.equal(app.alerts.length, 0);

  // Router card: patches only router-card fields (never reads hidden General
  // card inputs or strips rollback / model_group_alias / auto_router).
  app.calls.length = 0;
  setInputs({
    "cfg-rs-policy": { value: "kvc_aware" },
    "cfg-rs-affinity-ctx": { value: "0" },
    "cfg-rs-affinity-ttl": { value: "3600" },
    "cfg-rs-affinity-rebal": { value: "20" },
    "cfg-rs-flow-timeout": { value: "600" },
    "cfg-kvc-ttl": { value: "1200" },
    "cfg-kvc-max-blocks": { value: "500000" },
  });
  await app.window.configTest.saveConfigSectionKind("router", { router_settings: {} });
  const routerPuts = app.calls.filter((c) => c.method === "PUT" && c.url === "/dashboard/api/admin/config");
  assert.equal(routerPuts.length, 1);
  assert.deepEqual(
    routerPuts[0].body.patches.map((p) => p.path),
    [
      "router_settings.schedule_policy",
      "router_settings.key_affinity_context_threshold",
      "router_settings.key_affinity_ttl_secs",
      "router_settings.rebalance_threshold",
      "router_settings.flow_control_queue_timeout_secs",
      "router_settings.kvc_aware.max_blocks",
      "router_settings.kvc_aware.router_ttl_secs",
    ],
  );
  assert.equal(app.alerts.length, 0);
});
