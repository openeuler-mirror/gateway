// Run with: node --test crates/boom-dashboard/tests/frontend_logs.test.cjs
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
    dispatch(type, event = {}) {
      for (const listener of listeners.get(type) || []) listener(event);
    },
    querySelectorAll() {
      return initial.filterInputs || [];
    },
  };
}

function dashboard() {
  const keyAliasInput = makeElement({
    value: "DeepSeek",
    classes: ["col-filter"],
    dataset: { col: "key_alias" },
  });
  const filterInputs = [keyAliasInput];
  const elements = new Map([
    ["modal-overlay", makeElement()],
    ["quota-overview-wrap", makeElement()],
    ["logs-table", makeElement({ filterInputs })],
    ["logs-tbody", makeElement()],
    ["logs-pagination", makeElement()],
    ["user-logs-pagination", makeElement()],
    ["logs-range", makeElement({ value: "24h" })],
    ["logs-filter-key-alias", keyAliasInput],
    ["logs-key-suggestions", makeElement({ classes: ["hidden"] })],
    ["btn-apply-logs-filters", makeElement()],
    ["btn-reset-logs-filters", makeElement()],
    ["btn-logs-cancel", makeElement({ classes: ["hidden"] })],
    ["kvc-dfx-wrap", makeElement()],
    ["kvc-dfx-table", makeElement()],
    ["kvc-dfx-tbody", makeElement()],
    ["kvc-dfx-pagination", makeElement()],
  ]);
  const requests = [];
  const timers = [];
  const window = { __KVC_DEBUG: true };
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
          this.innerHTML = String(value ?? "").replace(/&/g, "&amp;")
            .replace(/</g, "&lt;").replace(/>/g, "&gt;");
        },
      }),
    },
    t: (key, args) => key + (args ? JSON.stringify(args) : ""),
    console: { error() {}, warn() {} },
    setTimeout: (fn) => { timers.push(fn); return timers.length; },
    clearTimeout: () => {},
    AbortController,
    URLSearchParams,
    fetch(url) {
      return new Promise((resolve, reject) => requests.push({
        url,
        reject,
        reply(data) { resolve({ ok: true, status: 200, json: async () => data }); },
      }));
    },
  });
  const source = readFileSync(join(__dirname, "../src/frontend/app.js"), "utf8");
  assert.match(source, /\}\)\(\);\s*$/);
  vm.runInContext(source.replace(/\}\)\(\);\s*$/, `
    window.logsTest = {
      enter() { setupLogsFilters(); return loadLogs(); },
      loadKvcDfx,
      renderUserLogsPagination,
    };
  })();`), context);
  return {
    window,
    requests,
    timers,
    table: elements.get("logs-table"),
    keyAliasInput,
    suggestions: elements.get("logs-key-suggestions"),
    rangeSelect: elements.get("logs-range"),
    resetBtn: elements.get("btn-reset-logs-filters"),
    pagination: () => elements.get("logs-pagination").innerHTML,
    userPagination: () => elements.get("user-logs-pagination").innerHTML,
    filterInputs,
  };
}

test("logs page defaults to 24h range and reset restores 24h", async () => {
  const app = dashboard();
  const initial = app.window.logsTest.enter();
  assert.equal(app.rangeSelect.value, "24h");
  assert.equal(app.requests[0].url, "/dashboard/api/admin/logs?page=1&per_page=50&range=24h");
  app.requests[0].reply({ logs: [], page: 1, per_page: 50, total: 0, total_capped: false, has_next: false });
  await initial;

  // Switch to 1h -> triggers query with range=1h.
  app.rangeSelect.value = "1h";
  app.rangeSelect.dispatch("change");
  assert.equal(app.requests[1].url, "/dashboard/api/admin/logs?page=1&per_page=50&range=1h");
  app.requests[1].reply({ logs: [], page: 1, per_page: 50, total: 51, total_capped: true, has_next: true });
  await new Promise((r) => setImmediate(r));
  assert.match(app.pagination(), /"total":"2\+"/);
  assert.match(app.pagination(), /"count":"51\+"/);

  // Reset filters -> restores default 24h range and clears filter inputs.
  app.resetBtn.dispatch("click");
  assert.equal(app.rangeSelect.value, "24h");
  assert.equal(app.filterInputs[0].value, "");
  assert.equal(app.requests[2].url, "/dashboard/api/admin/logs?page=1&per_page=50&range=24h");
});

test("selecting an active key suggestion pins key_hash, while editing reverts to strict key_alias", async () => {
  const app = dashboard();
  const initial = app.window.logsTest.enter();
  app.requests[0].reply({ logs: [], page: 1, per_page: 50, total: 0, total_capped: false, has_next: false });
  await initial;

  // Typing 001657126 schedules key autocomplete lookup.
  app.keyAliasInput.value = "001657126";
  app.table.dispatch("input", { target: app.keyAliasInput });
  assert.ok(app.timers.length > 0);
  const suggestPromise = app.timers[app.timers.length - 1]();
  assert.equal(app.requests[1].url, "/dashboard/api/admin/keys?search=001657126&per_page=10");
  app.requests[1].reply({
    keys: [{ token_hash: "hash-yww", key_alias: "杨文武-001657126", token_prefix: "sk-1234" }],
  });
  await suggestPromise;
  assert.equal(app.suggestions.classList.contains("hidden"), false);

  // Clicking a suggestion switches to indexed key_hash without key_alias.
  app.suggestions.dispatch("click", {
    target: { dataset: { tokenHash: "hash-yww", label: "杨文武-001657126" } },
  });
  assert.equal(app.keyAliasInput.classList.contains("key-hash-pinned"), true);
  assert.equal(app.requests[2].url, "/dashboard/api/admin/logs?page=1&per_page=50&range=24h&key_hash=hash-yww");
  app.requests[2].reply({ logs: [], page: 1, per_page: 50, total: 0, total_capped: false, has_next: false });
  await new Promise((r) => setImmediate(r));

  // Editing the input unpins key_hash and sends strict key_alias on Enter.
  app.keyAliasInput.value = "001";
  app.table.dispatch("input", { target: app.keyAliasInput });
  assert.equal(app.keyAliasInput.classList.contains("key-hash-pinned"), false);
  app.table.dispatch("keydown", { key: "Enter", target: app.keyAliasInput, preventDefault() {} });
  assert.equal(app.requests[3].url, "/dashboard/api/admin/logs?page=1&per_page=50&range=24h&key_alias=001");
});

test("user logs pagination renders lower-bound 2+ pages rather than inflated 1000+ pages", () => {
  const app = dashboard();
  app.window.logsTest.renderUserLogsPagination({
    page: 1, per_page: 50, total: 51, total_capped: true, has_next: true,
  });
  assert.match(app.userPagination(), /"total":"2\+"/);
  assert.match(app.userPagination(), /"count":"51\+"/);
  assert.doesNotMatch(app.userPagination(), /1000\+/);
});

test("kvc dfx table requests skip_count=true since it only renders page and has_next", async () => {
  const app = dashboard();
  const pending = app.window.logsTest.loadKvcDfx(1);
  assert.equal(app.requests[0].url, "/dashboard/api/admin/logs?page=1&per_page=50&skip_count=true");
  app.requests[0].reply({ logs: [], page: 1, per_page: 50, total: 0, total_capped: false, has_next: false });
  await pending;
});

test("index.html and i18n.js declare 1h, 6h, and 24h (selected) range options", () => {
  const html = readFileSync(join(__dirname, "../src/frontend/index.html"), "utf8");
  assert.match(html, /<option value="1h" data-i18n="logs\.range\.1h">/);
  assert.match(html, /<option value="6h" data-i18n="logs\.range\.6h">/);
  assert.match(html, /<option value="24h" selected data-i18n="logs\.range\.24h">/);

  const i18n = readFileSync(join(__dirname, "../src/frontend/i18n.js"), "utf8");
  for (const key of ["logs.range.1h", "logs.range.6h", "logs.range.24h"]) {
    const matches = i18n.match(new RegExp(`"${key.replace(/\./g, "\\.")}"`, "g")) || [];
    assert.equal(matches.length, 2, `${key} should exist in both EN and ZH dictionaries`);
  }
});
