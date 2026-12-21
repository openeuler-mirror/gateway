// Run with: node --test crates/boom-dashboard/tests/frontend_logout_poll.test.cjs
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

function makeElement(id) {
  const classes = new Set();
  return {
    id,
    innerHTML: "",
    textContent: "",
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
    getBoundingClientRect() { return { top: 0, left: 0, width: 0, height: 0, bottom: 0 }; },
  };
}

function loadApp() {
  const timers = new Map();
  let nextTimer = 1;
  const elements = new Map([
    ["modal-overlay", makeElement("modal-overlay")],
    ["quota-overview-wrap", makeElement("quota-overview-wrap")],
    ["inflight-table-wrap", makeElement("inflight-table-wrap")],
    ["page-login", makeElement("page-login")],
    ["chat-queue-status", makeElement("chat-queue-status")],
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
    location: { hash: "#/admin/status" },
    confirm: () => true,
    alert() {},
    setTimeout: (fn, ms) => {
      const id = nextTimer++;
      timers.set(id, { fn, ms, kind: "timeout" });
      return id;
    },
    clearTimeout: (id) => { timers.delete(id); },
    setInterval: (fn, ms) => {
      const id = nextTimer++;
      timers.set(id, { fn, ms, kind: "interval" });
      return id;
    },
    clearInterval: (id) => { timers.delete(id); },
    AbortController,
    URLSearchParams,
    fetch: (url, opts) => fetchImpl(url, opts),
    t: (key) => key,
    console: { error() {}, warn() {}, log() {} },
  });
  const source = readFileSync(join(__dirname, "../src/frontend/app.js"), "utf8");
  vm.runInContext(
    source.replace(/\}\)\(\);\s*$/, `
      window.logoutPollTest = {
        showLogin,
        api,
        startNavDotPoll,
        startAlertsPoll,
        startInflightPoll,
        startStressPoll,
        startAnalyticsPoll,
        startModelPoll,
        startConsumptionPoll,
        startSchedulePoll,
        startTracePanePoll,
        startOtlpStatusPoll,
        startTraceOtlpStatusPoll,
        startQueuePolling,
        startTopbarInstancesPoll,
        startUsageRefresh,
      };
    })();`),
    context
  );
  const app = window.logoutPollTest;
  return {
    app,
    activeIntervals: () => [...timers.values()].filter((t) => t.kind === "interval"),
    setFetch: (impl) => { fetchImpl = impl; },
  };
}

function startAllPollers(app) {
  app.startTopbarInstancesPoll();
  app.startUsageRefresh();
  app.startNavDotPoll();
  app.startAlertsPoll();
  app.startInflightPoll();
  app.startStressPoll();
  app.startAnalyticsPoll();
  app.startModelPoll();
  app.startConsumptionPoll();
  app.startSchedulePoll();
  app.startTracePanePoll();
  app.startOtlpStatusPoll();
  app.startTraceOtlpStatusPoll();
  app.startQueuePolling("demo-model");
}

test("showLogin stops the nav-dot poll started on admin login", () => {
  const { app, activeIntervals } = loadApp();
  app.startNavDotPoll();
  assert.equal(activeIntervals().length, 1);
  app.showLogin();
  assert.equal(activeIntervals().length, 0, "nav-dot interval must stop on logout");
});

test("showLogin stops every dashboard poller", () => {
  const { app, activeIntervals } = loadApp();
  startAllPollers(app);
  assert.equal(activeIntervals().length, 14);
  app.showLogin();
  assert.equal(
    activeIntervals().length,
    0,
    `poll intervals leaked after showLogin: ${activeIntervals().map((t) => t.ms).join(", ")}`
  );
});

test("a 401 response tears down pollers through showLogin", async () => {
  const { app, activeIntervals, setFetch } = loadApp();
  startAllPollers(app);
  setFetch(async () => ({
    status: 401,
    ok: false,
    json: async () => ({ error: "unauthorized" }),
  }));
  await assert.rejects(() => app.api("/admin/alerts"), /unauthorized/);
  assert.equal(activeIntervals().length, 0, "401 must stop all poll intervals");
});
