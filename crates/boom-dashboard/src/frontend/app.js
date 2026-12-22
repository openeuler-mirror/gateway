// ── BooMGateway Dashboard SPA ────────────────────────────
(function () {
  "use strict";

  const API = "/dashboard/api";
  let currentUser = null;
  let usageRefreshTimer = null;

  // ── Theme ─────────────────────────────────────────────
  function getTheme() { return document.documentElement.dataset.theme || "dark"; }
  function setTheme(t) {
    document.documentElement.dataset.theme = t;
    localStorage.setItem("boom-theme", t);
    updateThemeIcons();
    document.dispatchEvent(new CustomEvent("themechange"));
  }
  function updateThemeIcons() {
    var theme = getTheme();
    document.querySelectorAll(".topbar-theme-btn").forEach(function(btn) {
      btn.classList.toggle("active", btn.dataset.theme === theme);
    });
  }
  function isDark() { return getTheme() === "dark"; }

  // ── Toast ─────────────────────────────────────────────
  function showToast(msg, duration) {
    duration = duration || 2500;
    var container = document.getElementById("toast-container");
    if (!container) return;
    var el = document.createElement("div");
    el.className = "toast";
    el.textContent = msg;
    container.appendChild(el);
    setTimeout(function() {
      el.classList.add("toast-out");
      setTimeout(function() { el.remove(); }, 200);
    }, duration);
  }

  // ── Tooltip helper ────────────────────────────────────
  // Usage: tip("description text") → returns HTML string with ? icon
  function tip(text) {
    const safe = esc(text).replace(/"/g, "&quot;");
    return `<span class="field-tip" data-tip="${safe}">?</span>`;
  }

  // ── Cached data for dropdowns ──────────────────────────
  // Populated lazily when modals need them.
  let cachedModelNames = null;
  let cachedPlanNames = null;

  async function getModelNames() {
    if (cachedModelNames) return cachedModelNames;
    try {
      const data = await api("/admin/models");
      cachedModelNames = (data.models || []).map((m) => m.model_name);
      // deduplicate
      cachedModelNames = [...new Set(cachedModelNames)];
    } catch { cachedModelNames = []; }
    return cachedModelNames;
  }

  async function getPlanNames() {
    if (cachedPlanNames) return cachedPlanNames;
    try {
      const data = await api("/admin/plans");
      cachedPlanNames = (data.plans || []).map((p) => p.name);
    } catch { cachedPlanNames = []; }
    return cachedPlanNames;
  }

  // Return plan names filtered to type=key (for key create/edit dropdown).
  // Mirrors getTeamPlanNames' filter pattern — type=key plans only.
  async function getKeyPlanNames() {
    try {
      const data = await api("/admin/plans");
      return (data.plans || [])
        .filter((p) => !p.type || p.type === "key")
        .map((p) => p.name);
    } catch { return []; }
  }

  // Return plan names filtered to type=team (for team modal dropdown).
  async function getTeamPlanNames() {
    try {
      const data = await api("/admin/plans");
      return (data.plans || [])
        .filter((p) => !p.type || p.type === "team")
        .map((p) => p.name);
    } catch { return []; }
  }

  // Invalidate caches after mutations
  function invalidateCaches() { cachedModelNames = null; cachedPlanNames = null; cachedModelVis = null; }

  // ── Model visibility badge ────────────────────────────
  // model_name → { visibility, allowed_teams } from /admin/models
  // model_configs (the model-level config table), non-normal models only.
  // Used by the stats and models pages to badge public (🌐) and private
  // (🔒 + team count) models.
  let cachedModelVis = null;

  async function getModelVisibility() {
    if (cachedModelVis) return cachedModelVis;
    try {
      const data = await api("/admin/models");
      const map = {};
      (data.model_configs || []).forEach((c) => {
        if (c.visibility && c.visibility !== "normal") {
          map[c.model_name] = {
            visibility: c.visibility,
            allowed_teams: Array.isArray(c.allowed_teams) ? c.allowed_teams : [],
          };
        }
      });
      cachedModelVis = map;
    } catch { cachedModelVis = {}; }
    return cachedModelVis;
  }

  // Text badge for non-normal models: yellow "Private" / blue "Public".
  // `vis` accepts either the getModelVisibility map entry
  // { visibility, allowed_teams } or a raw /admin/models row; normal/absent
  // → "". Private keeps the team count as a hover tooltip.
  function visibilityBadgeFor(vis) {
    if (!vis || !vis.visibility || vis.visibility === "normal") return "";
    if (vis.visibility === "public") {
      return '<span class="badge public-model-badge" title="'
        + esc(t("models.public_model")) + '">' + esc(t("models.badge_public")) + '</span>';
    }
    const teams = Array.isArray(vis.allowed_teams) ? vis.allowed_teams : [];
    return '<span class="badge private-model-badge" title="'
      + esc(t("models.private_teams", { n: teams.length })) + '">' + esc(t("models.badge_private")) + '</span>';
  }

  // ── Init ──────────────────────────────────────────────
  document.addEventListener("DOMContentLoaded", () => {
    setupLogin();
    setupLogout();
    setupAdminButtons();
    setupTopbar();
    updateLangToggle();
    updateThemeIcons();
    setupViewportTooltip();
    bindRangeControls();
    initSidebarVersion();
    window.addEventListener("hashchange", () => { onRoute(); onUserRoute(); });
    document.addEventListener("languagechange", () => {
      // Topbar seg is a view of lang state — sync it for programmatic
      // switches, not just topbar clicks (which sync in their own handler).
      updateLangToggle();
      // Re-render visible dynamic content so t() picks up the new language.
      onRoute();
      onUserRoute();
      // KVC AWARE pane blocks render their own labels via t() — reload
      // them if the pane is visible so they aren't stuck in the old language.
      const activePane = document.querySelector(".debug-pane.active");
      if (activePane && activePane.dataset.pane === "kvc") loadKvcAwarePane();
      if (activePane && activePane.dataset.pane === "rollback") loadRollbackStats();
      // User sidebar title is dynamic (key alias), not in the i18n dict —
      // re-apply after applyI18n() so it isn't stuck on the default label.
      applyUserSidebarTitle();
    });
    checkSession();
  });

  // Fetch /health once on load and inject the version into both sidebars;
  // remember the instance id for the topbar roster (self fallback before the
  // first authenticated poll lands) — behind an LB each page load can land
  // on a different instance. /health is unauthenticated (liveness endpoint),
  // so this works pre-login.
  async function initSidebarVersion() {
    try {
      const res = await fetch("/health");
      if (!res.ok) return;
      const data = await res.json().catch(() => null);
      if (!data || !data.version) return;
      const v = "v" + String(data.version);
      document.getElementById("sidebar-version-user").textContent = v;
      document.getElementById("sidebar-version-admin").textContent = v;
      if (data.instance_id) {
        window.__BOOM_INSTANCE_ID = data.instance_id;
      }
    } catch {
      // Network/probe failure — leave the placeholder; not worth surfacing.
    }
  }

  // ── Topbar (sidebar collapse / language / theme) ──────
  function setupTopbar() {
    if (localStorage.getItem("boom-nav-collapsed") === "1") {
      document.body.classList.add("nav-collapsed");
    }
    var collapseBtn = document.getElementById("topbar-collapse");
    if (collapseBtn) {
      collapseBtn.addEventListener("click", function () {
        var collapsed = document.body.classList.toggle("nav-collapsed");
        localStorage.setItem("boom-nav-collapsed", collapsed ? "1" : "0");
      });
    }
    document.querySelectorAll(".topbar-lang-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        window.__i18n.setLang(btn.dataset.lang);
        updateLangToggle();
      });
    });
    document.querySelectorAll(".topbar-theme-btn").forEach(function (btn) {
      btn.addEventListener("click", function () { setTheme(btn.dataset.theme); });
    });
  }

  function updateLangToggle() {
    var current = window.__i18n.currentLang();
    document.querySelectorAll(".topbar-lang-btn").forEach(function (btn) {
      btn.classList.toggle("active", btn.dataset.lang === current);
    });
    document.documentElement.setAttribute("lang", current === "en" ? "en" : "zh-CN");
  }

  // ── Topbar instance roster ────────────────────────────
  // The one place instance-ID *identity* is shown: which instance serves
  // this dashboard (filled chip) and which peers are alive (outline chips,
  // data-inst keeps the inflight-row hover linkage). Row-level data chips
  // (logs/analytics instance columns, stress legend, inflight table badges)
  // are per-row attribution, not identity — they stay in their sections.
  // Height follows content: a wide cluster wraps to multiple rows, and
  // --topbar-h re-pins the fixed-bar offsets (main-content padding, toast
  // container).
  var topbarInstancesTimer = null;
  function syncTopbarHeight() {
    var bar = document.getElementById("topbar");
    if (!bar) return;
    var h = Math.max(48, Math.round(bar.getBoundingClientRect().height));
    document.documentElement.style.setProperty("--topbar-h", h + "px");
  }
  async function loadTopbarInstances() {
    var el = document.getElementById("topbar-instances");
    if (!el) return;
    try {
      var data = await api("/admin/instances");
      var self = data.self || window.__BOOM_INSTANCE_ID || "";
      var html = "";
      if (self) {
        html += '<span class="inst-chip inst-chip-self" style="--ib:' + peerColor(self) + '" data-inst="' + esc(self) +
          '" title="' + esc(t("topbar.self_instance")) + " · " + esc(self) + '">' + esc(self) + "</span>";
      }
      (data.peers || []).forEach(function (pid) {
        html += '<span class="inst-chip inst-chip-peer" style="--ib:' + peerColor(pid) + '" data-inst="' + esc(pid) +
          '" title="' + esc(pid) + '">' + esc(pid) + "</span>";
      });
      el.innerHTML = html;
      syncTopbarHeight();
    } catch {
      // Transient failure — keep the last roster; it's contextual chrome.
    }
  }
  function startTopbarInstancesPoll() {
    if (topbarInstancesTimer) return;
    loadTopbarInstances();
    topbarInstancesTimer = setInterval(loadTopbarInstances, 15000);
    window.addEventListener("resize", syncTopbarHeight);
  }
  function stopTopbarInstancesPoll() {
    if (topbarInstancesTimer) clearInterval(topbarInstancesTimer);
    topbarInstancesTimer = null;
    var el = document.getElementById("topbar-instances");
    if (el) el.innerHTML = "";
    syncTopbarHeight();
  }

  // ── Viewport-aware tooltip for .cell-tip and .field-tip ──────
  // Positions tooltip above or below the element depending on available space.
  // Both the table-cell hover hints and the form-field "?" buttons route
  // through this single JS-positioned tooltip so that:
  //   1. The tooltip can escape containers with `overflow:auto` (modals,
  //      scrollable panels) — a CSS `::after` pseudo-element cannot.
  //   2. The same viewport-clamping logic applies everywhere, so a "?"
  //      button near the right edge or bottom of the screen no longer
  //      has its hint clipped.
  function setupViewportTooltip() {
    var tip = document.getElementById("vtip");
    if (!tip) return;
    document.addEventListener("mouseover", function(e) {
      var el = e.target.closest(".cell-tip, .field-tip");
      if (!el || !el.dataset.tip) { tip.classList.remove("show"); return; }
      tip.textContent = el.dataset.tip;
      tip.classList.add("show");
      // Measure after adding to DOM
      var r = el.getBoundingClientRect();
      var tw = tip.offsetWidth;
      var th = tip.offsetHeight;
      var vw = window.innerWidth;
      var vh = window.innerHeight;
      // Default: above, centered
      var top = r.top - th - 8;
      var left = r.left + r.width / 2 - tw / 2;
      // Not enough space above → flip below
      if (top < 4) top = r.bottom + 8;
      // Clamp horizontal
      if (left < 4) left = 4;
      if (left + tw > vw - 4) left = vw - tw - 4;
      // If still off-screen bottom, just clamp
      if (top + th > vh - 4) top = vh - th - 4;
      tip.style.top = top + "px";
      tip.style.left = left + "px";
    });
    document.addEventListener("mouseout", function(e) {
      var el = e.target.closest(".cell-tip, .field-tip");
      if (el) tip.classList.remove("show");
    });
  }

  // ── API helpers ───────────────────────────────────────
  // All write operations (POST/PUT/PATCH/DELETE) trigger a single unified
  // confirm dialog before the request is sent. This is the one entry point
  // for accidental-click protection — call sites don't need to confirm on
  // their own, and existing per-call confirms should be removed to avoid
  // double-prompting. Caller can pass `skipConfirm: true` to bypass (used
  // by internal batch sequences where the user already confirmed once).
  // Default deadline for api() requests. Without one, a wedged backend
  // (serial admin channel / statement without timeout) shows up as an
  // eternal spinner; long-running calls (export, writeback, imports, logs)
  // opt out via opts.timeoutMs.
  const API_TIMEOUT_MS = 30000;

  async function api(path, opts = {}) {
    const method = (opts.method || "GET").toUpperCase();
    const isWrite = ["POST", "PUT", "PATCH", "DELETE"].includes(method);
    if (isWrite && !opts.skipConfirm) {
      if (!confirm(t("common.confirm_write"))) {
        throw new Error(t("common.canceled"));
      }
    }
    const { timeoutMs = API_TIMEOUT_MS, ...fetchOpts } = opts;
    // Bridge a caller-provided signal (logs Cancel button) into the timeout
    // controller so both paths abort the same fetch.
    const callerSignal = fetchOpts.signal;
    const controller = new AbortController();
    const forwardAbort = () => controller.abort();
    if (callerSignal) {
      if (callerSignal.aborted) controller.abort();
      else callerSignal.addEventListener("abort", forwardAbort);
    }
    let timedOut = false;
    const timer = setTimeout(() => { timedOut = true; controller.abort(); }, timeoutMs);
    let res;
    try {
      res = await fetch(API + path, {
        headers: { "Content-Type": "application/json", ...fetchOpts.headers },
        ...fetchOpts,
        signal: controller.signal,
      });
    } catch (err) {
      if (err && err.name === "AbortError" && timedOut) {
        throw new Error(t("common.timeout", { seconds: Math.round(timeoutMs / 1000) }));
      }
      throw err;
    } finally {
      clearTimeout(timer);
      if (callerSignal) callerSignal.removeEventListener("abort", forwardAbort);
    }
    if (res.status === 401) { showLogin(); throw new Error("unauthorized"); }
    if (res.status === 204) return null;
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(data.error || data.message || res.statusText);
    // Surface partial-success warnings (e.g. DB write ok but reload failed).
    // The request itself didn't fail, but the user needs to know the
    // operation didn't fully take effect.
    if (data && data.warning) {
      console.warn("Server warning:", data.warning);
      try {
        alert(t("common.warning_prefix", { message: data.warning }));
      } catch {
        alert(t("common.warning_prefix", { message: data.warning }));
      }
    }
    return data;
  }

  // ── Session ───────────────────────────────────────────
  async function checkSession() {
    try {
      const me = await api("/auth/me");
      currentUser = me;
      navigateToDashboard(me.role);
    } catch {
      showLogin();
    }
  }

  function showLogin() {
    currentUser = null;
    // Drop every poller along with the session — they'd otherwise keep
    // firing against a 401-ing API behind the login screen.
    stopAllPollers();
    document.querySelectorAll(".page").forEach((p) => p.classList.remove("active"));
    document.getElementById("page-login").classList.add("active");
  }

  // Single teardown point for logout / 401 / failed session check. Keep this
  // list in sync with every setInterval poller in this file (admin sections,
  // topbar roster, nav dot, user usage, chat queue).
  function stopAllPollers() {
    clearUsageRefresh();
    stopTopbarInstancesPoll();
    stopNavDotPoll();
    stopAlertsPoll();
    stopAnalyticsPoll();
    stopModelPoll();
    stopConsumptionPoll();
    stopSchedulePoll();
    stopInflightPoll();
    stopStressPoll();
    stopTracePanePoll();
    stopOtlpStatusPoll();
    stopTraceOtlpStatusPoll();
    stopQueuePolling();
  }

  function navigateToDashboard(role) {
    document.querySelectorAll(".page").forEach((p) => p.classList.remove("active"));
    if (role === "admin") {
      document.getElementById("page-admin").classList.add("active");
      onRoute();
      startNavDotPoll();
      startTopbarInstancesPoll();
    } else {
      applyUserSidebarTitle();
      document.getElementById("page-dashboard").classList.add("active");
      loadUserData();
      startUsageRefresh();
      onUserRoute();
    }
  }

  // User sidebar title shows the logged-in user's key alias (fallback user_id),
  // served by the backend as currentUser.user_id. It is NOT in the i18n
  // dictionary — this helper is the single source of truth so language
  // switches don't clobber it.
  function applyUserSidebarTitle() {
    const titleEl = document.getElementById("user-sidebar-title");
    if (!titleEl || !currentUser) return;
    titleEl.textContent = currentUser.user_id || t("user.sidebar_title");
  }

  // ── Login ─────────────────────────────────────────────
  // The username slot's layout box is always reserved (CSS .ghost keeps the
  // space, hides the field), so the password field, login button and mode
  // toggle never move when switching — admin mode just fades the field in
  // above them.
  let isAdminMode = false;
  function setAdminMode(admin) {
    isAdminMode = admin;
    const userIdGroup = document.getElementById("user-id-group");
    const userIdInput = document.getElementById("user_id");
    const hint = document.getElementById("login-hint");
    const apiKeyInput = document.getElementById("api_key");
    const toggle = document.getElementById("admin-toggle");
    if (admin) {
      userIdInput.value = "admin";
      userIdGroup.classList.remove("ghost");
      hint.textContent = t("login.master_subtitle");
      apiKeyInput.placeholder = t("login.master_key");
      toggle.textContent = t("login.user_link");
    } else {
      userIdInput.value = "";
      userIdGroup.classList.add("ghost");
      hint.textContent = t("login.subtitle");
      apiKeyInput.placeholder = t("login.api_key_placeholder");
      toggle.textContent = t("login.admin_link");
    }
  }

  function setupLogin() {
    document.getElementById("admin-toggle").addEventListener("click", (e) => {
      e.preventDefault();
      setAdminMode(!isAdminMode);
    });
    setAdminMode(false);
    document.getElementById("login-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const errEl = document.getElementById("login-error");
      errEl.classList.add("hidden");
      const btn = document.getElementById("login-btn");
      btn.disabled = true;
      btn.textContent = t("login.logging_in");
      try {
        // Normal users have no username — the key alone identifies them.
        const userId = isAdminMode
          ? document.getElementById("user_id").value.trim()
          : "";
        const res = await fetch(API + "/auth/login", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            user_id: userId,
            // Copied keys often pick up surrounding whitespace — only the
            // first through last significant characters are the key.
            api_key: document.getElementById("api_key").value.trim(),
          }),
        });
        if (!res.ok) {
          const data = await res.json().catch(() => ({}));
          throw new Error(data.error || data.message || t("login.failed"));
        }
        const data = await res.json();
        currentUser = data;
        if (data.api_key) sessionStorage.setItem("boom_chat_api_key", data.api_key);
        navigateToDashboard(data.role);
      } catch (err) {
        errEl.textContent = err.message;
        errEl.classList.remove("hidden");
      } finally {
        btn.disabled = false;
        btn.textContent = t("login.submit");
      }
    });
  }

  // ── Logout ────────────────────────────────────────────
  function setupLogout() {
    document.getElementById("logout-btn").addEventListener("click", doLogout);
    document.getElementById("logout-btn-admin").addEventListener("click", doLogout);
  }

  async function doLogout() {
    sessionStorage.removeItem("boom_chat_api_key");
    await fetch(API + "/auth/logout", { method: "POST" }).catch(() => {});
    showLogin();
  }

  // ── Routing (admin) ───────────────────────────────────
  function onRoute() {
    const hash = location.hash || "#/admin/stats";
    // Match by section, not exact href: analytics sub-page hashes
    // (#/admin/analytics/model/<name>) must still highlight the sidebar.
    document.querySelectorAll("#page-admin .nav-link").forEach((a) => {
      a.classList.toggle("active", a.dataset.section === sectionFromHash(hash));
    });
    document.querySelectorAll("#page-admin .section").forEach((s) => {
      s.classList.toggle("active", s.id === sectionFromHash(hash));
    });
    const section = sectionFromHash(hash);
    if (section === "admin-stats") {
      loadStats();
      startInflightPoll();
    } else {
      stopInflightPoll();
    }
    if (section === "admin-stress") {
      startStressPoll();
    } else {
      stopStressPoll();
    }
    // Analytics board: one section, four panes (overview / model /
    // consumption / schedule). The active pane comes from the hash, and
    // ONLY that pane's poller runs — closed panes don't refresh.
    if (section === "admin-analytics") {
      setupAnalytics();
      const page = analyticsPageFromHash(hash);
      document.querySelectorAll("#admin-analytics .an-pane").forEach((p) => {
        p.classList.toggle("active", p.dataset.anpane === page);
      });
      document.querySelectorAll("#admin-analytics .an-subtab").forEach((b) => {
        b.classList.toggle("active", b.dataset.anpage === page);
      });
      if (page === "overview") startAnalyticsPoll();
      else stopAnalyticsPoll();
      // loadModel re-parses the hash each time — model A → B switches are
      // same-pane hash changes that fire onRoute (quota-page pattern).
      if (page === "model") { setupModelPage(); startModelPoll(); }
      else stopModelPoll();
      // Main (cached) consumption view polls 60s; the key drill-down is a
      // direct query — startConsumptionPoll skips the interval there.
      if (page === "consumption") { setupConsumptionPage(); startConsumptionPoll(); }
      else stopConsumptionPoll();
      if (page === "schedule") { setupSchedulePage(); startSchedulePoll(); }
      else stopSchedulePoll();
    } else {
      stopAnalyticsPoll();
      stopModelPoll();
      stopConsumptionPoll();
      stopSchedulePoll();
    }
    if (section === "admin-status") {
      loadAlerts();
      startAlertsPoll();
    } else {
      stopAlertsPoll();
    }
    if (section === "admin-config") {
      startOtlpStatusPoll();
      startTraceOtlpStatusPoll();
    } else {
      stopOtlpStatusPoll();
      stopTraceOtlpStatusPoll();
    }
    if (section === "admin-models") { loadModels(); mgEnterSection(); }
    else if (section === "admin-plans") loadPlans();
    else if (section === "admin-keys") { setupKeysSearch(); loadKeys(); }
    else if (section === "admin-quota") loadQuota();
    else if (section === "admin-logs") { setupLogsFilters(); loadLogs(); }
    else if (section === "admin-debug") {
      setupDebugSubtabs(); setupAnomalyControls(); setupTracePane();
      loadAgentStats(); loadAuditLogStats();
      // KVC AWARE pane content loads on pane entry; the active pane
      // persists across section re-entries, so refresh it if visible.
      const activePane = document.querySelector(".debug-pane.active");
      if (activePane && activePane.dataset.pane === "kvc") loadKvcAwarePane();
      if (activePane && activePane.dataset.pane === "rollback") loadRollbackStats();
    }
    else if (section === "admin-config") loadConfigPage();
    // The trace-pane poll only means anything while its pane is visible.
    // Leaving the debug section used to leak a 2s snapshot+otlp-status
    // poll that kept firing on every page (sections are static DOM, the
    // pane guard can't detect section switches).
    if (section !== "admin-debug") stopTracePanePoll();
  }

  function sectionFromHash(hash) {
    if (hash.includes("/admin/stats")) return "admin-stats";
    if (hash.includes("/admin/models")) return "admin-models";
    if (hash.includes("/admin/plans")) return "admin-plans";
    if (hash.includes("/admin/keys")) return "admin-keys";
    if (hash.includes("/admin/quota")) return "admin-quota";
    if (hash.includes("/admin/logs")) return "admin-logs";
    if (hash.includes("/admin/debug")) return "admin-debug";
    if (hash.includes("/admin/config")) return "admin-config";
    if (hash.includes("/admin/analytics")) return "admin-analytics";
    if (hash.includes("/admin/stress")) return "admin-stress";
    if (hash.includes("/admin/status")) return "admin-status";
    return "admin-models";
  }

  // Active pane inside the analytics section. Sub-pages live under
  // #/admin/analytics/<page>[/<param>]; a bare #/admin/analytics is the
  // overview.
  function analyticsPageFromHash(hash) {
    if (hash.includes("/admin/analytics/model")) return "model";
    if (hash.includes("/admin/analytics/consumption")) return "consumption";
    if (hash.includes("/admin/analytics/schedule")) return "schedule";
    return "overview";
  }

  // ── Stats ─────────────────────────────────────────────
  function loadStats() {
    loadInflight();
    loadRequestRateStats();
    loadDeployment24hSummary();
  }

  // ── Analytics Board (business volume over selectable range) ─────
  // The server keeps in-memory snapshots per range: today is refreshed
  // from boom_request_log by a boom-main task every 30s; rolling 24h/3d/7d
  // windows lazy-load on request and re-aggregate at most once per ~60s.
  // This page polls the API every 60s; the server re-aggregates from the
  // DB at most once per 5 min, so while the page is viewed the data
  // refreshes every ~5 min — and when nobody is on the page nothing
  // syncs at all (no background task). Leaving the page stops polling.
  // The Refresh button passes force=1 to trigger one extra sync before
  // responding. All wall-clock rendering is UTC+8 to match the backend's
  // day boundary, regardless of the browser's timezone.
  const ANALYTICS_RANGES = ["today", "1d", "3d", "7d"];
  let analyticsTimer = null;
  let analyticsData = null;
  // Per-instance usage breakdown (separate endpoint, same range window).
  let instancesData = null;
  let analyticsSortKey = "requests";
  // Collapse state for the 100%-error phantom-model group; survives poll
  // re-renders, resets on reload.
  let analyticsErrExpanded = false;
  let analyticsRange = ANALYTICS_RANGES.includes(localStorage.getItem("analyticsRange"))
    ? localStorage.getItem("analyticsRange") : "today";

  function startAnalyticsPoll() {
    stopAnalyticsPoll();
    loadAnalytics(false);
    analyticsTimer = setInterval(() => loadAnalytics(false), 60000);
  }

  function stopAnalyticsPoll() {
    if (analyticsTimer) {
      clearInterval(analyticsTimer);
      analyticsTimer = null;
    }
  }

  function updateAnalyticsRangeUI() {
    // Overview + model detail + consumption + schedule share the range
    // state; keep the bars in sync (drilling in keeps the window you were
    // looking at).
    document
      .querySelectorAll("#an-range button, #md-range button, #cs-range button, #sc-range button")
      .forEach((b) => {
        b.classList.toggle("active", b.dataset.range === analyticsRange);
      });
  }

  function setupAnalytics() {
    const btn = document.getElementById("btn-refresh-analytics");
    if (btn && !btn.dataset.bound) {
      btn.dataset.bound = "1";
      btn.addEventListener("click", () => loadAnalytics(true));
    }
    // Sub-tabs navigate by hash — onRoute then swaps panes and pollers.
    const tabs = document.querySelector("#admin-analytics .an-subtabs");
    if (tabs && !tabs.dataset.bound) {
      tabs.dataset.bound = "1";
      tabs.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-anpage]");
        if (!b) return;
        const target = "#/admin/analytics/" + b.dataset.anpage;
        if (location.hash !== target) location.hash = target;
      });
    }
    const rangeBar = document.getElementById("an-range");
    if (rangeBar && !rangeBar.dataset.bound) {
      rangeBar.dataset.bound = "1";
      rangeBar.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-range]");
        if (!b || b.dataset.range === analyticsRange) return;
        analyticsRange = b.dataset.range;
        localStorage.setItem("analyticsRange", analyticsRange);
        updateAnalyticsRangeUI();
        loadAnalytics(false);
      });
    }
    const tableWrap = document.getElementById("an-table-wrap");
    if (tableWrap && !tableWrap.dataset.bound) {
      tableWrap.dataset.bound = "1";
      tableWrap.addEventListener("click", (e) => {
        // 100%-error group row: toggle the collapsed phantom models.
        if (e.target.closest("tr[data-errgroup]")) {
          analyticsErrExpanded = !analyticsErrExpanded;
          if (analyticsData) renderAnalyticsModels(analyticsData);
          return;
        }
        const th = e.target.closest("th[data-sort]");
        if (th) {
          analyticsSortKey = th.dataset.sort;
          if (analyticsData) renderAnalyticsModels(analyticsData);
          return;
        }
        // Row click → model drill-down. Model names are URL path segments
        // ("*" is a real fallback model name) — always encodeURIComponent.
        const tr = e.target.closest("tr[data-model]");
        if (tr) {
          location.hash = "#/admin/analytics/model/" + encodeURIComponent(tr.dataset.model);
        }
      });
    }
    updateAnalyticsRangeUI();
    setupAnalyticsTooltip();
  }

  async function loadAnalytics(force) {
    const requested = analyticsRange;
    const qs = "?range=" + requested + (force ? "&force=1" : "");
    try {
      // Both endpoints share the range window; the instances fetch is
      // fault-isolated so an older backend without it leaves the overview
      // intact.
      const [res, inst] = await Promise.all([
        api("/admin/stats/daily" + qs),
        api("/admin/stats/instances" + qs).catch(() => null),
      ]);
      // A range switch can race an in-flight poll — only the response
      // matching the range still on screen gets rendered.
      if (requested !== analyticsRange) return;
      analyticsData = res;
      instancesData = inst;
      renderAnalytics();
    } catch (e) {
      // Read-only page — polling errors (expired session etc.) shouldn't
      // spam the console every 10s. api() already redirects on 401.
    }
  }

  // ── Analytics formatting helpers ──
  // Compact figures for card values (<10k stays exact — request counts are
  // usually in that range and "9,876" reads better than "9.9K").
  function fmtCompactNum(v) {
    const n = Number(v);
    if (!isFinite(n)) return "—";
    if (n < 10000) return n.toLocaleString();
    if (n < 1e6) return (n / 1e3).toFixed(n < 1e5 ? 1 : 0) + "K";
    if (n < 1e9) return (n / 1e6).toFixed(n < 1e8 ? 1 : 0) + "M";
    return (n / 1e9).toFixed(2) + "B";
  }
  function fmtFullNum(v) {
    const n = Number(v);
    return isFinite(n) ? n.toLocaleString() : "—";
  }
  // UTC+8 wall-clock from epoch seconds, independent of browser timezone.
  function cstParts(epochSecs) {
    const d = new Date((epochSecs + 8 * 3600) * 1000);
    const p2 = (x) => String(x).padStart(2, "0");
    return {
      hour: d.getUTCHours(),
      minute: d.getUTCMinutes(),
      time: p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes()) + ":" + p2(d.getUTCSeconds()),
    };
  }

  function renderAnalytics() {
    const data = analyticsData;
    const sub = document.getElementById("analytics-subtitle");
    const ok = data && data.ready;
    if (sub) {
      sub.textContent = ok
        ? t("analytics.subtitle." + (data.range || "today"), {
            day: data.day,
            time: cstParts(data.generated_at).time,
          })
        : "—";
    }
    if (!ok) {
      // Surface the server's reason (no DB vs failed refresh) instead of
      // one generic line — it's the first thing you need when the board
      // won't come up.
      const detail = data && data.error ? " — " + esc(String(data.error)) : "";
      const msg = '<p class="loading">' + esc(t("analytics.unavailable")) + detail + "</p>";
      ["an-metrics-wrap", "an-hourly-wrap", "an-table-wrap", "an-instances-wrap"].forEach((id) => {
        const el = document.getElementById(id);
        if (el) el.innerHTML = msg;
      });
      const hint = document.getElementById("an-models-hint");
      if (hint) hint.textContent = "";
      const instHint = document.getElementById("an-instances-hint");
      if (instHint) instHint.textContent = "";
      return;
    }
    renderAnalyticsMetrics(data);
    renderAnalyticsSeries(data);
    renderAnalyticsModels(data);
    renderAnalyticsInstances();
  }

  function renderAnalyticsMetrics(data) {
    const wrap = document.getElementById("an-metrics-wrap");
    if (!wrap) return;
    const totals = data;
    const errPct = totals.total_requests > 0
      ? (totals.total_errors / totals.total_requests * 100)
      : 0;
    const cachePct = totals.total_input_tokens > 0
      ? (totals.total_cached_tokens / totals.total_input_tokens * 100)
      : 0;
    const errHtml = totals.total_errors > 0
      ? '<span class="an-err-text">' +
          esc(t("analytics.metrics.errors_hint", {
            n: fmtFullNum(totals.total_errors),
            rate: errPct.toFixed(2) + "%",
          })) +
        "</span>"
      : esc(t("analytics.no_error"));
    const cacheHtml = totals.total_cached_tokens > 0
      ? " · " + esc(t("analytics.metrics.cache_hint", { pct: cachePct.toFixed(1) + "%" }))
      : "";

    const cards = [
      { label: t("analytics.metrics.requests"), value: fmtCompactNum(totals.total_requests),
        hint: fmtFullNum(totals.total_requests) + " · " + errHtml },
      { label: t("analytics.metrics.input_tokens"), value: fmtCompactNum(totals.total_input_tokens),
        hint: fmtFullNum(totals.total_input_tokens) + cacheHtml },
      { label: t("analytics.metrics.output_tokens"), value: fmtCompactNum(totals.total_output_tokens),
        hint: fmtFullNum(totals.total_output_tokens) },
      { label: t("analytics.metrics.active_keys"), value: fmtCompactNum(totals.active_keys),
        hint: t("analytics.metrics.keys_hint") },
      { label: t("analytics.metrics.active_teams"), value: fmtCompactNum(totals.active_teams),
        hint: t("analytics.metrics.teams_hint") },
    ];
    wrap.innerHTML = cards.map((c) =>
      '<div class="an-metric">' +
        '<div class="an-metric-label">' + esc(c.label) + "</div>" +
        '<div class="an-metric-value">' + esc(c.value) + "</div>" +
        '<div class="an-metric-hint" title="' + esc(c.hint.replace(/<[^>]+>/g, "")) + '">' + c.hint + "</div>" +
      "</div>"
    ).join("");
  }

  // ── Analytics request-volume chart (SVG line over a time-bucket
  // series). Bucket size and slot count come from the snapshot: today/24h
  // = 10-min buckets (144 slots), 3d = 30-min (144), 7d = 1h (168) — every
  // window renders ~144 points. Window-relative slot index =
  // (slot_epoch − since_epoch) / bucket_secs, both from the snapshot. ──
  const AN_W = 720, AN_H = 160;
  let anChartCtx = null; // chart geometry shared with the hover overlay

  function renderAnalyticsSeries(data) {
    const wrap = document.getElementById("an-hourly-wrap");
    if (!wrap) return;
    const total = Math.max(1, Number(data.total_slots) || 144);
    const bucket = Math.max(60, Number(data.bucket_secs) || 600);
    const since = Number(data.since_epoch) || 0;
    const isToday = data.range === "today";

    const slots = Array.from({ length: total }, () => ({ requests: 0, input: 0, output: 0 }));
    (data.series || []).forEach((p) => {
      const idx = Math.round((p.slot_epoch - since) / bucket);
      if (idx >= 0 && idx < total) {
        slots[idx].requests += p.requests || 0;
        slots[idx].input += p.input_tokens || 0;
        slots[idx].output += p.output_tokens || 0;
      }
    });
    // Today's chart draws only the elapsed part — the blank right side
    // reads as "not happened yet" rather than a line diving to zero.
    // Rolling windows are all history and draw in full.
    const nowSecs = Math.floor(Date.now() / 1000);
    const elapsed = Math.floor((nowSecs - since) / bucket) + 1;
    const span = isToday ? Math.min(Math.max(elapsed, 1), total) : total;
    const max = Math.max(1, ...slots.slice(0, span).map((s) => s.requests));
    // Nice axis ceiling (1/2/5×10ⁿ). Fifths split it into integer steps;
    // quarters can yield 12.5/37.5 tick labels.
    const niceCeil = (v) => {
      if (v <= 5) return 5;
      const exp = Math.pow(10, Math.floor(Math.log10(v)));
      const f = v / exp;
      return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * exp;
    };
    const yMax = niceCeil(max);
    anChartCtx = { yMax, total, bucket, since, span };

    const x = (i) => ((i + 0.5) / total) * AN_W; // slot center
    const y = (v) => AN_H - (v / yMax) * AN_H;
    let lineD = "";
    for (let i = 0; i < span; i++) {
      lineD += (i ? "L" : "M") + x(i).toFixed(1) + " " + y(slots[i].requests).toFixed(1);
    }
    const areaD = lineD +
      "L" + x(span - 1).toFixed(1) + " " + AN_H +
      "L" + x(0).toFixed(1) + " " + AN_H + "Z";

    const yLabels = [1, 0.8, 0.6, 0.4, 0.2].map((p) =>
      '<span style="bottom:' + p * 100 + '%">' + fmtCompactNum(yMax * p) + "</span>"
    ).join("");
    const gridLines = [0.2, 0.4, 0.6, 0.8, 1].map((p) => {
      const gy = ((1 - p) * AN_H).toFixed(1);
      return '<line class="an-grid" vector-effect="non-scaling-stroke" x1="0" x2="' + AN_W + '" y1="' + gy + '" y2="' + gy + '"></line>';
    }).join("");
    // X labels: CST midnight marks get a date ("MM-DD"); other aligned
    // hours get "HH:00". Stride grows with the window — 3h for 10-min
    // buckets, 6h for 30-min, 12h for the 7-day/1h grid.
    const stepH = bucket <= 600 ? 3 : total > 144 ? 12 : 6;
    const p2 = (n) => String(n).padStart(2, "0");
    let xLabels = "";
    for (let i = 0; i < total; i++) {
      const d = new Date((since + i * bucket + 28800) * 1000);
      let label = "";
      if (d.getUTCMinutes() === 0 && d.getUTCHours() === 0) {
        label = p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate());
      } else if (d.getUTCMinutes() === 0 && d.getUTCHours() % stepH === 0) {
        label = p2(d.getUTCHours()) + ":00";
      }
      if (label) {
        xLabels += '<span style="left:' + ((i + 0.5) / total * 100) + '%">' + label + "</span>";
      }
    }

    wrap.innerHTML =
      '<div class="an-hchart">' +
        '<div class="an-hplot">' +
          '<div class="an-hy">' + yLabels + "</div>" +
          '<div class="an-svgwrap">' +
            '<svg class="an-svg" viewBox="0 0 ' + AN_W + " " + AN_H + '" preserveAspectRatio="none">' +
              '<defs><linearGradient id="an-grad" x1="0" y1="0" x2="0" y2="1">' +
                '<stop class="an-grad-a" offset="0"></stop>' +
                '<stop class="an-grad-b" offset="1"></stop>' +
              "</linearGradient></defs>" +
              gridLines +
              '<path class="an-area" d="' + areaD + '"></path>' +
              '<path class="an-line" vector-effect="non-scaling-stroke" d="' + lineD + '"></path>' +
              '<line class="an-hoverline" id="an-hoverline" vector-effect="non-scaling-stroke" x1="0" x2="0" y1="0" y2="' + AN_H + '"></line>' +
              '<circle class="an-hoverdot" id="an-hoverdot" vector-effect="non-scaling-stroke" r="3.5" cx="0" cy="0"></circle>' +
              '<circle class="an-nowdot" cx="' + x(span - 1).toFixed(1) + '" cy="' + y(slots[span - 1].requests).toFixed(1) + '" r="3"></circle>' +
            "</svg>" +
          "</div>" +
        "</div>" +
        '<div class="an-hx">' + xLabels + "</div>" +
        '<div class="an-tip" id="an-tip"></div>' +
      "</div>";
  }

  function setupAnalyticsTooltip() {
    const wrap = document.getElementById("an-hourly-wrap");
    if (!wrap || wrap.dataset.tipBound) return;
    wrap.dataset.tipBound = "1";
    const tip = () => document.getElementById("an-tip");
    const hide = () => {
      const el = tip();
      if (el) el.style.display = "none";
      ["an-hoverline", "an-hoverdot"].forEach((id) => {
        const n = document.getElementById(id);
        if (n) n.style.visibility = "hidden";
      });
    };
    wrap.addEventListener("mousemove", (e) => {
      const plot = e.target.closest(".an-svgwrap");
      const el = tip();
      if (!plot || !el || !analyticsData || !anChartCtx) {
        hide();
        return;
      }
      const rect = plot.getBoundingClientRect();
      const frac = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
      const slot = Math.min(anChartCtx.total - 1, Math.floor(frac * anChartCtx.total));
      // Today's future slots are blank — no tooltip there.
      if (slot > anChartCtx.span - 1) { hide(); return; }

      const agg = { requests: 0, input_tokens: 0, output_tokens: 0 };
      (analyticsData.series || []).forEach((p) => {
        if (Math.round((p.slot_epoch - anChartCtx.since) / anChartCtx.bucket) === slot) {
          agg.requests += p.requests || 0;
          agg.input_tokens += p.input_tokens || 0;
          agg.output_tokens += p.output_tokens || 0;
        }
      });

      const vx = ((slot + 0.5) / anChartCtx.total) * AN_W;
      const line = document.getElementById("an-hoverline");
      const dot = document.getElementById("an-hoverdot");
      if (line) {
        line.setAttribute("x1", vx);
        line.setAttribute("x2", vx);
        line.style.visibility = "visible";
      }
      if (dot) {
        dot.setAttribute("cx", vx);
        dot.setAttribute("cy", AN_H - (agg.requests / anChartCtx.yMax) * AN_H);
        dot.style.visibility = "visible";
      }

      // "HH:MM – HH:MM", prefixed with the date when the window spans
      // multiple days (or the bucket crosses midnight).
      const p2 = (n) => String(n).padStart(2, "0");
      const multiDay = anChartCtx.total * anChartCtx.bucket > 86400;
      const fmt = (t, withDate) => {
        const d = new Date((t + 28800) * 1000);
        return (withDate ? p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate()) + " " : "") +
          p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes());
      };
      const startT = anChartCtx.since + slot * anChartCtx.bucket;
      const endT = startT + anChartCtx.bucket;
      const sd = new Date((startT + 28800) * 1000);
      const ed = new Date((endT + 28800) * 1000);
      const crossesMidnight =
        sd.getUTCDate() !== ed.getUTCDate() || sd.getUTCMonth() !== ed.getUTCMonth();
      const range = fmt(startT, multiDay) + " – " + fmt(endT, multiDay || crossesMidnight);
      el.innerHTML =
        '<div class="an-tip-head">' + range + "</div>" +
        '<div class="an-tip-row"><span>' + esc(t("analytics.series.requests")) + "</span><b>" + fmtFullNum(agg.requests) + "</b></div>" +
        '<div class="an-tip-row"><span>' + esc(t("analytics.series.input")) + "</span><b>" + fmtFullNum(agg.input_tokens) + "</b></div>" +
        '<div class="an-tip-row"><span>' + esc(t("analytics.series.output")) + "</span><b>" + fmtFullNum(agg.output_tokens) + "</b></div>";
      el.style.display = "block";
      const gridRect = wrap.getBoundingClientRect();
      const tipW = el.offsetWidth;
      let left = e.clientX - gridRect.left + 14;
      if (left + tipW > gridRect.width) left = e.clientX - gridRect.left - tipW - 14;
      el.style.left = left + "px";
      el.style.top = Math.max(0, e.clientY - gridRect.top - 30) + "px";
    });
    wrap.addEventListener("mouseleave", hide);
  }

  function renderAnalyticsModels(data) {
    const wrap = document.getElementById("an-table-wrap");
    if (!wrap) return;
    const hint = document.getElementById("an-models-hint");
    if (hint) hint.textContent = t("analytics.models.hint", { n: (data.models || []).length });

    const all = (data.models || []).slice();
    if (!all.length) {
      wrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
      return;
    }
    // 100%-error rows are almost always phantom model names (client asked
    // for a model that doesn't exist; the gateway 404s but still audits
    // the request). Collapse them into one expandable group at the bottom
    // so real models stay readable.
    const isErrAll = (m) => m.requests > 0 && m.errors >= m.requests;
    const models = all.filter((m) => !isErrAll(m));
    const errModels = all.filter((m) => isErrAll(m));
    const totalOf = (m) => (m.input_tokens || 0) + (m.output_tokens || 0);
    const sortVal = (m) => analyticsSortKey === "total_tokens" ? totalOf(m) : (m[analyticsSortKey] || 0);
    models.sort((a, b) => sortVal(b) - sortVal(a));
    errModels.sort((a, b) => sortVal(b) - sortVal(a));
    const totalReq = data.total_requests || 0;
    const maxReq = Math.max(1, ...models.map((m) => m.requests));

    const th = (key, labelKey, cls) => {
      const classes = [];
      if (cls) classes.push(cls);
      if (key && analyticsSortKey === key) classes.push("an-sorted");
      return "<th " + (key ? 'data-sort="' + key + '" ' : "") +
        (classes.length ? 'class="' + classes.join(" ") + '" ' : "") + ">" +
        esc(t(labelKey)) + (key ? ' <span class="an-sort-arrow"></span>' : "") + "</th>";
    };

    const head =
      "<tr><th>#</th>" +
      th(null, "analytics.models.model") +
      th("requests", "analytics.models.requests", "num") +
      th(null, "analytics.models.share") +
      th(null, "analytics.models.inout", "num") +
      th("total_tokens", "analytics.models.total", "num") +
      th(null, "analytics.models.cached", "num") +
      th(null, "analytics.models.errors", "num") +
      th(null, "analytics.models.errrate", "num") +
      "</tr>";

    const rowOf = (m, rank) => {
      const share = totalReq > 0 ? (m.requests / totalReq * 100) : 0;
      const barW = (m.requests / maxReq * 100).toFixed(2);
      const errRate = m.requests > 0 ? (m.errors / m.requests * 100) : 0;
      const errRateCls = m.errors === 0 ? "an-errrate-zero" : errRate >= 5 ? "an-errrate-high" : errRate >= 1 ? "an-errrate-low" : "";
      const total = totalOf(m);
      return '<tr data-model="' + esc(m.model) + '">' + rank +
        '<td class="an-model" title="' + esc(m.model) + '">' + esc(m.model) + "</td>" +
        '<td class="num" title="' + fmtFullNum(m.requests) + '">' + fmtFullNum(m.requests) + "</td>" +
        '<td><div class="an-share"><div class="an-share-bar"><i style="width:' + barW + '%"></i></div><span>' + share.toFixed(1) + "%</span></div></td>" +
        '<td class="num" title="' + fmtFullNum(m.input_tokens) + " / " + fmtFullNum(m.output_tokens) + '">' +
          fmtCompactNum(m.input_tokens) + " / " + fmtCompactNum(m.output_tokens) + "</td>" +
        '<td class="num" title="' + fmtFullNum(total) + '">' + fmtCompactNum(total) + "</td>" +
        '<td class="num" title="' + fmtFullNum(m.cached_tokens) + '">' + fmtCompactNum(m.cached_tokens) + "</td>" +
        '<td class="num' + (m.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(m.errors) + "</td>" +
        '<td class="num ' + errRateCls + '">' + errRate.toFixed(2) + "%</td>" +
      "</tr>";
    };

    const rows = models.map((m, i) =>
      rowOf(m, i < 3
        ? '<td class="an-rank an-rank--top">' + (i + 1) + "</td>"
        : '<td class="an-rank">' + (i + 1) + "</td>")
    ).join("");

    let errHtml = "";
    if (errModels.length) {
      const chev = analyticsErrExpanded ? "▾" : "▸";
      errHtml =
        '<tr class="an-errgroup" data-errgroup="1"><td></td>' +
          '<td colspan="8">' + chev + " " +
          esc(t("analytics.models.errgroup", { n: errModels.length })) + "</td></tr>" +
        (analyticsErrExpanded
          ? errModels.map((m) => rowOf(m, '<td class="an-rank">·</td>')).join("")
          : "");
    }

    wrap.innerHTML =
      '<table class="an-table"><thead>' + head + "</thead><tbody>" + rows + errHtml + "</tbody></table>";
  }

  // ── Analytics per-instance usage table: how the window's traffic splits
  // across stable instance ids, each with its own error rate and latency.
  // Server sorts by request volume; "unknown" = rows written by older
  // binaries before the instance_id column existed. ──
  function renderAnalyticsInstances() {
    const wrap = document.getElementById("an-instances-wrap");
    if (!wrap) return;
    const hint = document.getElementById("an-instances-hint");
    const data = instancesData;
    if (!data || !data.ready) {
      if (hint) hint.textContent = "";
      wrap.innerHTML = '<p class="loading">' + esc(t("analytics.unavailable")) + "</p>";
      return;
    }
    const rows = data.instances || [];
    if (hint) hint.textContent = t("analytics.instances.hint", { n: rows.length });
    if (!rows.length) {
      wrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
      return;
    }
    const totalReq = data.requests || 0;
    const maxReq = Math.max(1, ...rows.map((r) => r.requests || 0));
    const nameOf = (r) =>
      r.instance_id === "unknown" ? t("analytics.instances.unknown") : r.instance_id;
    const lastOf = (r) => {
      const secs = Number(r.last_active_epoch) || 0;
      if (!secs) return "—";
      const d = new Date((secs + 8 * 3600) * 1000);
      const p2 = (x) => String(x).padStart(2, "0");
      return d.getUTCFullYear() + "-" + p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate()) +
        " " + p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes());
    };

    const head =
      "<tr><th>" + esc(t("analytics.instances.instance")) + "</th>" +
      '<th class="num">' + esc(t("analytics.models.requests")) + "</th>" +
      "<th>" + esc(t("analytics.models.share")) + "</th>" +
      '<th class="num">' + esc(t("analytics.models.inout")) + "</th>" +
      '<th class="num">' + esc(t("analytics.models.errors")) + "</th>" +
      '<th class="num">' + esc(t("analytics.models.errrate")) + "</th>" +
      '<th class="num">' + esc(t("analytics.instances.avg_duration")) + "</th>" +
      '<th class="num">' + esc(t("analytics.instances.last_active")) + "</th>" +
      "</tr>";

    const rowOf = (r) => {
      const share = totalReq > 0 ? (r.requests / totalReq * 100) : 0;
      const barW = (r.requests / maxReq * 100).toFixed(2);
      const errRate = r.requests > 0 ? (r.errors / r.requests * 100) : 0;
      const errRateCls = r.errors === 0 ? "an-errrate-zero" : errRate >= 5 ? "an-errrate-high" : errRate >= 1 ? "an-errrate-low" : "";
      const dur = r.avg_duration_ms == null ? "—" : Math.round(r.avg_duration_ms).toLocaleString() + " ms";
      const idCell = r.instance_id === "unknown"
        ? esc(nameOf(r))
        : instanceChip(r.instance_id, ' title="' + esc(nameOf(r)) + '"');
      return "<tr>" +
        '<td class="an-model">' + idCell + "</td>" +
        '<td class="num" title="' + fmtFullNum(r.requests) + '">' + fmtFullNum(r.requests) + "</td>" +
        '<td><div class="an-share"><div class="an-share-bar"><i style="width:' + barW + '%"></i></div><span>' + share.toFixed(1) + "%</span></div></td>" +
        '<td class="num" title="' + fmtFullNum(r.input_tokens) + " / " + fmtFullNum(r.output_tokens) + '">' +
          fmtCompactNum(r.input_tokens) + " / " + fmtCompactNum(r.output_tokens) + "</td>" +
        '<td class="num' + (r.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(r.errors) + "</td>" +
        '<td class="num ' + errRateCls + '">' + errRate.toFixed(2) + "%</td>" +
        '<td class="num">' + esc(dur) + "</td>" +
        '<td class="num">' + esc(lastOf(r)) + "</td>" +
      "</tr>";
    };

    wrap.innerHTML =
      '<table class="an-table"><thead>' + head + "</thead><tbody>" +
      rows.map(rowOf).join("") + "</tbody></table>";
  }

  // ── Analytics detail pages: generic multi-series trend chart ──
  // Same geometry/axes as the overview chart above (720×160 SVG, CST
  // wall-clock x labels, niceCeil y), but supports N series and binds
  // hover state per container so several charts can coexist on the detail
  // pages. The overview chart is left untouched — this helper is the one
  // new pages build on.
  function renderTrendChart(wrapId, spec) {
    const wrap = document.getElementById(wrapId);
    if (!wrap) return;
    const total = Math.max(1, Number(spec.total) || 144);
    const bucket = Math.max(60, Number(spec.bucket) || 600);
    const since = Number(spec.since) || 0;
    const span = Math.max(1, Math.min(Number(spec.span) || total, total));
    const series = (spec.series || []).filter((s) => Array.isArray(s.values));
    const niceCeil = (v) => {
      if (v <= 5) return 5;
      const exp = Math.pow(10, Math.floor(Math.log10(v)));
      const f = v / exp;
      return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * exp;
    };
    let max = 0;
    series.forEach((s) => {
      for (let i = 0; i < span; i++) {
        const v = s.values[i];
        if (v != null && v > max) max = v;
      }
    });
    const yMax = spec.yMax != null ? spec.yMax : niceCeil(Math.max(max, 0.000001));
    const fmtY = spec.fmtY || fmtCompactNum;
    const ctx = { total, bucket, since, span, yMax, series, tooltipRows: spec.tooltipRows };
    wrap._trendCtx = ctx;
    bindTrendHover(wrap);

    const x = (i) => ((i + 0.5) / total) * AN_W;
    const y = (v) => AN_H - (Math.min(v, yMax) / yMax) * AN_H;
    // Null values (e.g. ratio buckets with zero denominator) break the
    // line into subpaths instead of diving to zero.
    const pathOf = (values) => {
      let d = "", pen = false;
      for (let i = 0; i < span; i++) {
        const v = values[i];
        if (v == null) { pen = false; continue; }
        d += (pen ? "L" : "M") + x(i).toFixed(1) + " " + y(v).toFixed(1);
        pen = true;
      }
      return d;
    };
    const paths = series.map((s) => {
      const d = pathOf(s.values);
      if (!d) return "";
      const line = '<path class="tr-line" style="stroke:' + s.color + '" vector-effect="non-scaling-stroke" d="' + d + '"></path>';
      // Single-series charts get a soft area fill; with 2+ series the
      // fills would stack over each other and muddy the lines.
      if (series.length === 1) {
        const lastIdx = (() => { for (let i = span - 1; i >= 0; i--) if (s.values[i] != null) return i; return -1; })();
        if (lastIdx >= 0) {
          const areaD = d +
            "L" + x(lastIdx).toFixed(1) + " " + AN_H +
            "L" + x(0).toFixed(1) + " " + AN_H + "Z";
          return '<path class="tr-area" style="fill:' + s.color + '" d="' + areaD + '"></path>' + line;
        }
      }
      return line;
    }).join("");

    const yLabels = [1, 0.8, 0.6, 0.4, 0.2].map((p) =>
      '<span style="bottom:' + p * 100 + '%">' + fmtY(yMax * p) + "</span>"
    ).join("");
    const gridLines = [0.2, 0.4, 0.6, 0.8, 1].map((p) => {
      const gy = ((1 - p) * AN_H).toFixed(1);
      return '<line class="an-grid" vector-effect="non-scaling-stroke" x1="0" x2="' + AN_W + '" y1="' + gy + '" y2="' + gy + '"></line>';
    }).join("");
    const stepH = bucket <= 600 ? 3 : total > 144 ? 12 : 6;
    const p2 = (n) => String(n).padStart(2, "0");
    let xLabels = "";
    for (let i = 0; i < total; i++) {
      const d = new Date((since + i * bucket + 28800) * 1000);
      let label = "";
      if (d.getUTCMinutes() === 0 && d.getUTCHours() === 0) {
        label = p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate());
      } else if (d.getUTCMinutes() === 0 && d.getUTCHours() % stepH === 0) {
        label = p2(d.getUTCHours()) + ":00";
      }
      if (label) xLabels += '<span style="left:' + ((i + 0.5) / total * 100) + '%">' + label + "</span>";
    }
    const legend = series.length > 1
      ? '<div class="tr-legend">' + series.map((s) =>
          '<span class="tr-legend-item"><i class="tr-swatch" style="background:' + s.color + '"></i>' + esc(s.label) + "</span>"
        ).join("") + "</div>"
      : "";

    wrap.innerHTML =
      '<div class="an-hchart">' + legend +
        '<div class="an-hplot">' +
          '<div class="an-hy">' + yLabels + "</div>" +
          '<div class="an-svgwrap">' +
            '<svg class="an-svg" viewBox="0 0 ' + AN_W + " " + AN_H + '" preserveAspectRatio="none">' +
              gridLines + paths +
              '<line class="an-hoverline" vector-effect="non-scaling-stroke" x1="0" x2="0" y1="0" y2="' + AN_H + '"></line>' +
            "</svg>" +
          "</div>" +
        "</div>" +
        '<div class="an-hx">' + xLabels + "</div>" +
        '<div class="an-tip"></div>' +
      "</div>";
  }

  // One-time hover binding per chart container; the fresh geometry lives
  // on wrap._trendCtx and is re-pointed by every renderTrendChart call.
  function bindTrendHover(wrap) {
    if (!wrap || wrap.dataset.trendBound) return;
    wrap.dataset.trendBound = "1";
    const q = (sel) => wrap.querySelector(sel);
    const hide = () => {
      const tip = q(".an-tip");
      if (tip) tip.style.display = "none";
      const line = q(".an-hoverline");
      if (line) line.style.visibility = "hidden";
    };
    wrap.addEventListener("mousemove", (e) => {
      const ctx = wrap._trendCtx;
      const plot = e.target.closest(".an-svgwrap");
      const tip = q(".an-tip");
      if (!ctx || !plot || !tip) { hide(); return; }
      const rect = plot.getBoundingClientRect();
      const frac = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
      const slot = Math.min(ctx.total - 1, Math.floor(frac * ctx.total));
      if (slot > ctx.span - 1) { hide(); return; }
      const line = q(".an-hoverline");
      if (line) {
        const vx = ((slot + 0.5) / ctx.total) * AN_W;
        line.setAttribute("x1", vx);
        line.setAttribute("x2", vx);
        line.style.visibility = "visible";
      }
      const startT = ctx.since + slot * ctx.bucket;
      const endT = startT + ctx.bucket;
      const multiDay = ctx.total * ctx.bucket > 86400;
      const fmtT = (t, withDate) => {
        const d = new Date((t + 28800) * 1000);
        return (withDate ? p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate()) + " " : "") +
          p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes());
      };
      const sd = new Date((startT + 28800) * 1000);
      const ed = new Date((endT + 28800) * 1000);
      const crossesMidnight = sd.getUTCDate() !== ed.getUTCDate() || sd.getUTCMonth() !== ed.getUTCMonth();
      const rows = (ctx.tooltipRows ? ctx.tooltipRows(slot) : [])
        .map((r) => '<div class="an-tip-row"><span>' + esc(r.label) + "</span><b>" + esc(r.value) + "</b></div>")
        .join("");
      tip.innerHTML =
        '<div class="an-tip-head">' + fmtT(startT, multiDay) + " – " + fmtT(endT, multiDay || crossesMidnight) + "</div>" + rows;
      tip.style.display = "block";
      const gridRect = wrap.getBoundingClientRect();
      const tipW = tip.offsetWidth;
      let left = e.clientX - gridRect.left + 14;
      if (left + tipW > gridRect.width) left = e.clientX - gridRect.left - tipW - 14;
      tip.style.left = left + "px";
      tip.style.top = Math.max(0, e.clientY - gridRect.top - 30) + "px";
    });
    wrap.addEventListener("mouseleave", hide);
  }

  // ── Analytics detail: model drill-down page ──
  // Selected model lives in the hash (#/admin/analytics/model/<enc>) so reload,
  // back/forward and overview row clicks all work through plain
  // navigation. Shares the overview's range selector state
  // (analyticsRange + localStorage) — drilling in keeps the window you
  // were looking at.
  let modelTimer = null;
  let mdData = null;

  function currentModelFromHash() {
    const m = (location.hash || "").match(/\/admin\/analytics\/model\/([^/?#]+)/);
    return m ? decodeURIComponent(m[1]) : "";
  }

  function startModelPoll() {
    stopModelPoll();
    loadModel(false);
    modelTimer = setInterval(() => loadModel(false), 60000);
  }

  function stopModelPoll() {
    if (modelTimer) {
      clearInterval(modelTimer);
      modelTimer = null;
    }
  }

  function setupModelPage() {
    const btn = document.getElementById("btn-refresh-model");
    if (btn && !btn.dataset.bound) {
      btn.dataset.bound = "1";
      btn.addEventListener("click", () => loadModel(true));
    }
    const bar = document.getElementById("md-range");
    if (bar && !bar.dataset.bound) {
      bar.dataset.bound = "1";
      bar.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-range]");
        if (!b || b.dataset.range === analyticsRange) return;
        analyticsRange = b.dataset.range;
        localStorage.setItem("analyticsRange", analyticsRange);
        updateAnalyticsRangeUI();
        loadModel(false);
      });
    }
    updateAnalyticsRangeUI();
  }

  async function loadModel(force) {
    const model = currentModelFromHash();
    if (!model) {
      mdData = null;
      renderModel();
      return;
    }
    const requested = model + "|" + analyticsRange;
    try {
      const res = await api(
        "/admin/stats/model/" + encodeURIComponent(model) +
          "?range=" + analyticsRange + (force ? "&force=1" : "")
      );
      // A hash change (model or range switch) can race an in-flight
      // request — only render what's still on screen.
      if (requested !== currentModelFromHash() + "|" + analyticsRange) return;
      mdData = res;
      renderModel();
    } catch (e) {
      // Read-only poller — api() already surfaces auth problems.
    }
  }

  function fmtMs(v) {
    return v == null ? "—" : Math.round(v).toLocaleString() + " ms";
  }
  // Compact axis form for latency: "800 ms" / "4.5 s" — the default axis
  // formatter is the K/M/B count scale, which is wrong for durations.
  function fmtAxisMs(v) {
    if (v == null) return "—";
    return v >= 1000 ? (v / 1000).toFixed(1) + " s" : Math.round(v) + " ms";
  }
  function fmtPct(v) {
    return v == null ? "—" : (v * 100).toFixed(1) + "%";
  }

  function renderModel() {
    const body = document.getElementById("md-body");
    const sub = document.getElementById("md-subtitle");
    const model = currentModelFromHash();
    if (sub) sub.textContent = model || "—";
    if (!body) return;
    if (!model) {
      body.innerHTML =
        '<div class="card an-panel"><p class="loading">' + esc(t("model.empty")) + "</p>" +
        '<a class="tr-back" href="#/admin/analytics/overview">← ' + esc(t("model.back_overview")) + "</a></div>";
      return;
    }
    const data = mdData;
    if (!data || !data.ready) {
      const detail = data && data.error ? " — " + esc(String(data.error)) : "";
      body.innerHTML = '<p class="loading">' + esc(t("analytics.unavailable")) + detail + "</p>";
      return;
    }

    const errRate = data.requests > 0 ? (data.errors / data.requests * 100) : 0;
    const cards = [
      { label: t("analytics.metrics.requests"), value: fmtFullNum(data.requests), hint: "" },
      { label: t("analytics.metrics.input_tokens"), value: fmtCompactNum(data.input_tokens), hint: "" },
      { label: t("analytics.metrics.output_tokens"), value: fmtCompactNum(data.output_tokens), hint: "" },
      { label: t("analytics.metrics.errors"), value: fmtFullNum(data.errors),
        hint: errRate.toFixed(2) + "%" },
      { label: t("model.metrics.cache_hit"), value: fmtPct(data.cache_hit_ratio),
        hint: t("model.metrics.cache_hit_hint") },
      { label: t("model.metrics.avg_duration"), value: fmtMs(data.avg_duration_ms),
        hint: t("model.metrics.avg_duration_hint") },
      { label: t("model.metrics.avg_ttft"), value: fmtMs(data.avg_ttft_ms),
        hint: t("model.metrics.avg_ttft_hint") },
      { label: t("model.metrics.avg_queue"), value: fmtMs(data.avg_queue_wait_ms),
        hint: t("model.metrics.avg_queue_hint") },
    ];
    const metrics = '<div class="an-metrics">' + cards.map((c) =>
      '<div class="an-metric">' +
        '<div class="an-metric-label">' + esc(c.label) + "</div>" +
        '<div class="an-metric-value">' + esc(c.value) + "</div>" +
        (c.hint ? '<div class="an-metric-hint">' + esc(c.hint) + "</div>" : "") +
      "</div>"
    ).join("") + "</div>";

    // Skeleton with empty chart containers; renderTrendChart fills them
    // after the innerHTML assignment.
    const chartCard = (id, titleKey, hint) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '"></div>' +
      "</div>";

    body.innerHTML = metrics +
      chartCard("md-chart-req", "model.series.requests", t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) })) +
      chartCard("md-chart-tokens", "model.series.tokens", t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) })) +
      chartCard("md-chart-cache", "model.series.cache", t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) })) +
      chartCard("md-chart-latency", "model.series.latency", t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) })) +
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t("model.hist.title")) + '</h3><span class="an-hint">' +
          esc(t("model.hist.total", { n: fmtFullNum(data.timed_requests) })) + "</span></div>" +
        '<div id="md-hist"></div>' +
      "</div>" +
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t("model.deploy.title")) + '</h3><span class="an-hint">' +
          esc(t("model.deploy.hint", { n: (data.deployments || []).length })) + "</span></div>" +
        '<div id="md-deploy"></div>' +
      "</div>";

    // ── Charts ──
    const total = Math.max(1, Number(data.total_slots) || 144);
    const bucket = Math.max(60, Number(data.bucket_secs) || 600);
    const since = Number(data.since_epoch) || 0;
    const span = data.range === "today"
      ? Math.min(Math.max(Math.floor((Date.now() / 1000 - since) / bucket) + 1, 1), total)
      : total;
    const zeros = () => Array.from({ length: total }, () => 0);
    const req = zeros(), err = zeros(), input = zeros(), output = zeros();
    const cached = zeros(), inputForRatio = zeros(), dur = Array.from({ length: total }, () => null);
    (data.series || []).forEach((p) => {
      const idx = Math.round((p.slot_epoch - since) / bucket);
      if (idx < 0 || idx >= total) return;
      req[idx] += p.requests || 0;
      err[idx] += p.errors || 0;
      input[idx] += p.input_tokens || 0;
      output[idx] += p.output_tokens || 0;
      cached[idx] += p.cached_tokens || 0;
      inputForRatio[idx] += p.input_tokens || 0;
      if (p.avg_duration_ms != null) dur[idx] = p.avg_duration_ms;
    });
    const ratioAt = (i) => (inputForRatio[i] > 0 ? cached[i] / inputForRatio[i] : null);
    const C_MAIN = "var(--primary)", C_ALT = "var(--warn)", C_ERR = "var(--danger)";

    renderTrendChart("md-chart-req", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.requests"), color: C_MAIN, values: req },
        { label: t("analytics.metrics.errors"), color: C_ERR, values: err },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.requests"), value: fmtFullNum(req[i]) },
        { label: t("analytics.metrics.errors"), value: fmtFullNum(err[i]) },
      ],
    });
    renderTrendChart("md-chart-tokens", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.input"), color: C_MAIN, values: input },
        { label: t("analytics.series.output"), color: C_ALT, values: output },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.input"), value: fmtFullNum(input[i]) },
        { label: t("analytics.series.output"), value: fmtFullNum(output[i]) },
      ],
    });
    const ratioVals = Array.from({ length: total }, (_, i) => ratioAt(i));
    renderTrendChart("md-chart-cache", {
      since, bucket, total, span, yMax: 1,
      fmtY: (v) => Math.round(v * 100) + "%",
      series: [{ label: t("model.series.cache"), color: C_MAIN, values: ratioVals }],
      tooltipRows: (i) => [{ label: t("model.series.cache"), value: fmtPct(ratioAt(i)) }],
    });
    renderTrendChart("md-chart-latency", {
      since, bucket, total, span,
      fmtY: fmtAxisMs,
      series: [{ label: t("model.series.latency"), color: C_MAIN, values: dur }],
      tooltipRows: (i) => [{ label: t("model.series.latency"), value: fmtMs(dur[i]) }],
    });

    // ── Latency histogram ──
    const hist = document.getElementById("md-hist");
    if (hist) {
      const labels = ["model.hist.lt100", "model.hist.lt300", "model.hist.lt1s",
        "model.hist.lt3s", "model.hist.lt10s", "model.hist.gte10s"];
      const counts = data.latency_hist || [0, 0, 0, 0, 0, 0];
      const maxCnt = Math.max(1, ...counts);
      hist.innerHTML = '<div class="md-hist">' + counts.map((c, i) =>
        '<div class="md-hist-row">' +
          '<span class="md-hist-label">' + esc(t(labels[i])) + "</span>" +
          '<div class="md-hist-track"><i style="width:' + (c / maxCnt * 100).toFixed(2) + '%"></i></div>' +
          '<span class="md-hist-val">' + fmtFullNum(c) + "</span>" +
        "</div>"
      ).join("") + "</div>";
    }

    // ── Deployment split table ──
    const depWrap = document.getElementById("md-deploy");
    if (depWrap) {
      const deps = data.deployments || [];
      if (!deps.length) {
        depWrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
      } else {
        const th = (labelKey, cls) =>
          "<th" + (cls ? ' class="' + cls + '"' : "") + ">" + esc(t(labelKey)) + "</th>";
        const head = "<tr>" +
          th("model.deploy.th.deployment") + th("model.deploy.th.model_name") +
          th("model.deploy.th.requests", "num") + th("model.deploy.th.input", "num") +
          th("model.deploy.th.output", "num") + th("model.deploy.th.errors", "num") +
          th("model.deploy.th.avg_duration", "num") + th("model.deploy.th.avg_ttft", "num") +
          "</tr>";
        const rows = deps.map((d) => {
          const depId = d.deployment_id ? esc(d.deployment_id) : '<span class="an-dim">' + esc(t("model.deploy.unattributed")) + "</span>";
          const modelName = d.model_name ? esc(d.model_name) : '<span class="an-dim">' + esc(t("model.deploy.unattributed")) + "</span>";
          return "<tr>" +
            '<td title="' + esc(d.deployment_id || "") + '">' + depId + "</td>" +
            '<td title="' + esc(d.model_name || "") + '">' + modelName + "</td>" +
            '<td class="num">' + fmtFullNum(d.requests) + "</td>" +
            '<td class="num">' + fmtCompactNum(d.input_tokens) + "</td>" +
            '<td class="num">' + fmtCompactNum(d.output_tokens) + "</td>" +
            '<td class="num' + (d.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(d.errors) + "</td>" +
            '<td class="num">' + fmtMs(d.avg_duration_ms) + "</td>" +
            '<td class="num">' + fmtMs(d.avg_ttft_ms) + "</td>" +
          "</tr>";
        }).join("");
        depWrap.innerHTML = '<table class="an-table"><thead>' + head + "</thead><tbody>" + rows + "</tbody></table>";
      }
    }
  }

  function bucketLabel(bucketSecs) {
    if (bucketSecs <= 600) return t("model.bucket.10m");
    if (bucketSecs <= 1800) return t("model.bucket.30m");
    return t("model.bucket.1h");
  }

  // ── Analytics detail: consumption page ──
  // Main view (#/admin/consumption): token spend by key / team / end-user
  // tag / client IP from the TTL-cached snapshot, polled every 60s.
  // Key drill-down (#/admin/consumption/key/<hash>): direct uncached
  // query, no polling — manual refresh only (key cardinality is
  // unbounded, caching would only add prune pressure).
  let consumptionTimer = null;
  let csData = null; // main-view snapshot
  let csKeyData = null; // key drill-down report

  function currentKeyFromHash() {
    const m = (location.hash || "").match(/\/admin\/analytics\/consumption\/key\/([^/?#]+)/);
    return m ? decodeURIComponent(m[1]) : "";
  }

  function startConsumptionPoll() {
    stopConsumptionPoll();
    loadConsumption(false);
    if (!currentKeyFromHash()) {
      consumptionTimer = setInterval(() => loadConsumption(false), 60000);
    }
  }

  function stopConsumptionPoll() {
    if (consumptionTimer) {
      clearInterval(consumptionTimer);
      consumptionTimer = null;
    }
  }

  function setupConsumptionPage() {
    const btn = document.getElementById("btn-refresh-consumption");
    if (btn && !btn.dataset.bound) {
      btn.dataset.bound = "1";
      btn.addEventListener("click", () => loadConsumption(true));
    }
    const bar = document.getElementById("cs-range");
    if (bar && !bar.dataset.bound) {
      bar.dataset.bound = "1";
      bar.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-range]");
        if (!b || b.dataset.range === analyticsRange) return;
        analyticsRange = b.dataset.range;
        localStorage.setItem("analyticsRange", analyticsRange);
        updateAnalyticsRangeUI();
        loadConsumption(false);
      });
    }
    // Key ranking rows navigate into the drill-down sub-view.
    const bodyEl = document.getElementById("cs-body");
    if (bodyEl && !bodyEl.dataset.keybound) {
      bodyEl.dataset.keybound = "1";
      bodyEl.addEventListener("click", (e) => {
        const tr = e.target.closest("tr[data-key]");
        if (tr) {
          location.hash = "#/admin/analytics/consumption/key/" + encodeURIComponent(tr.dataset.key);
        }
      });
    }
    updateAnalyticsRangeUI();
  }

  async function loadConsumption(force) {
    const keyHash = currentKeyFromHash();
    const requested = (keyHash || "-") + "|" + analyticsRange;
    try {
      const res = keyHash
        ? await api(
            "/admin/stats/consumption/key/" + encodeURIComponent(keyHash) +
              "?range=" + analyticsRange
          )
        : await api(
            "/admin/stats/consumption?range=" + analyticsRange + (force ? "&force=1" : "")
          );
      // A hash change (main ⇄ key view, or range switch) can race an
      // in-flight request — only render what's still on screen.
      if (requested !== (currentKeyFromHash() || "-") + "|" + analyticsRange) return;
      if (keyHash) csKeyData = res;
      else csData = res;
      renderConsumption();
    } catch (e) {
      // Read-only poller — api() already surfaces auth problems.
    }
  }

  // UTC+8 "MM-DD HH:mm" from epoch seconds (first/last seen columns).
  function fmtCstDT(epoch) {
    if (epoch == null) return "—";
    const d = new Date((epoch + 8 * 3600) * 1000);
    const p2 = (x) => String(x).padStart(2, "0");
    return (
      p2(d.getUTCMonth() + 1) + "-" + p2(d.getUTCDate()) + " " +
      p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes())
    );
  }

  function keyDisplayLabel(k) {
    return k.key_alias || k.key_name || k.key_hash || "";
  }

  function renderConsumption() {
    const body = document.getElementById("cs-body");
    if (!body) return;
    if (currentKeyFromHash()) renderConsumptionKey(body);
    else renderConsumptionMain(body);
  }

  function renderConsumptionMain(body) {
    const sub = document.getElementById("cs-subtitle");
    if (sub) sub.textContent = t("consumption.subtitle");
    const data = csData;
    if (!data || !data.ready) {
      const detail = data && data.error ? " — " + esc(String(data.error)) : "";
      body.innerHTML = '<p class="loading">' + esc(t("analytics.unavailable")) + detail + "</p>";
      return;
    }

    const errRate = data.requests > 0 ? (data.errors / data.requests * 100) : 0;
    const cards = [
      { label: t("analytics.metrics.requests"), value: fmtFullNum(data.requests), hint: "" },
      { label: t("analytics.metrics.input_tokens"), value: fmtCompactNum(data.input_tokens), hint: "" },
      { label: t("analytics.metrics.output_tokens"), value: fmtCompactNum(data.output_tokens), hint: "" },
      { label: t("analytics.metrics.errors"), value: fmtFullNum(data.errors),
        hint: errRate.toFixed(2) + "%" },
      { label: t("model.metrics.cache_hit"), value: fmtPct(
          data.input_tokens > 0 ? data.cached_tokens / data.input_tokens : null),
        hint: t("model.metrics.cache_hit_hint") },
    ];
    const metrics = '<div class="an-metrics">' + cards.map((c) =>
      '<div class="an-metric">' +
        '<div class="an-metric-label">' + esc(c.label) + "</div>" +
        '<div class="an-metric-value">' + esc(c.value) + "</div>" +
        (c.hint ? '<div class="an-metric-hint">' + esc(c.hint) + "</div>" : "") +
      "</div>"
    ).join("") + "</div>";

    const chartCard = (id, titleKey, hint) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '"></div>' +
      "</div>";
    const bucketHint = t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) });

    const tableCard = (id, titleKey, hint, inner) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '">' + inner + "</div>" +
      "</div>";

    body.innerHTML = metrics +
      chartCard("cs-chart-tokens", "model.series.tokens", bucketHint) +
      chartCard("cs-chart-req", "model.series.requests", bucketHint) +
      tableCard("cs-keys", "consumption.keys.title",
        t("consumption.keys.hint", { n: (data.keys || []).length }), "") +
      tableCard("cs-teams", "consumption.teams.title", "", "") +
      tableCard("cs-tags", "consumption.tags.title", "", "") +
      tableCard("cs-ips", "consumption.ips.title", "", "");

    // ── Charts ──
    const total = Math.max(1, Number(data.total_slots) || 144);
    const bucket = Math.max(60, Number(data.bucket_secs) || 600);
    const since = Number(data.since_epoch) || 0;
    const span = data.range === "today"
      ? Math.min(Math.max(Math.floor((Date.now() / 1000 - since) / bucket) + 1, 1), total)
      : total;
    const req = Array.from({ length: total }, () => 0);
    const err = Array.from({ length: total }, () => 0);
    const input = Array.from({ length: total }, () => 0);
    const output = Array.from({ length: total }, () => 0);
    (data.series || []).forEach((p) => {
      const idx = Math.round((p.slot_epoch - since) / bucket);
      if (idx < 0 || idx >= total) return;
      req[idx] += p.requests || 0;
      err[idx] += p.errors || 0;
      input[idx] += p.input_tokens || 0;
      output[idx] += p.output_tokens || 0;
    });
    const C_MAIN = "var(--primary)", C_ALT = "var(--warn)", C_ERR = "var(--danger)";
    renderTrendChart("cs-chart-tokens", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.input"), color: C_MAIN, values: input },
        { label: t("analytics.series.output"), color: C_ALT, values: output },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.input"), value: fmtFullNum(input[i]) },
        { label: t("analytics.series.output"), value: fmtFullNum(output[i]) },
      ],
    });
    renderTrendChart("cs-chart-req", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.requests"), color: C_MAIN, values: req },
        { label: t("analytics.metrics.errors"), color: C_ERR, values: err },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.requests"), value: fmtFullNum(req[i]) },
        { label: t("analytics.metrics.errors"), value: fmtFullNum(err[i]) },
      ],
    });

    // ── Key ranking ──
    const keysWrap = document.getElementById("cs-keys");
    if (keysWrap) {
      const keys = data.keys || [];
      if (!keys.length) {
        keysWrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
      } else {
        const th = (labelKey, cls) =>
          "<th" + (cls ? ' class="' + cls + '"' : "") + ">" + esc(t(labelKey)) + "</th>";
        const head = "<tr>" +
          th("consumption.th.rank", "num") + th("consumption.th.key") +
          th("analytics.metrics.requests", "num") + th("analytics.metrics.input_tokens", "num") +
          th("analytics.metrics.output_tokens", "num") + th("analytics.metrics.errors", "num") +
          th("consumption.th.cache", "num") + th("consumption.th.first_seen") +
          th("consumption.th.last_seen") + "</tr>";
        const rows = keys.map((k, i) =>
          "<tr data-key=\"" + esc(k.key_hash) + "\" title=\"" + esc(k.key_hash) + "\">" +
            '<td class="num an-dim">' + (i + 1) + "</td>" +
            "<td>" + esc(keyDisplayLabel(k)) + ' <span class="an-dim">' + esc(shortHash(k.key_hash)) + "</span></td>" +
            '<td class="num">' + fmtFullNum(k.requests) + "</td>" +
            '<td class="num">' + fmtCompactNum(k.input_tokens) + "</td>" +
            '<td class="num">' + fmtCompactNum(k.output_tokens) + "</td>" +
            '<td class="num' + (k.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(k.errors) + "</td>" +
            '<td class="num">' + fmtPct(k.cache_hit_ratio) + "</td>" +
            "<td>" + fmtCstDT(k.first_seen_epoch) + "</td>" +
            "<td>" + fmtCstDT(k.last_seen_epoch) + "</td>" +
          "</tr>"
        ).join("");
        keysWrap.innerHTML =
          '<table class="an-table"><thead>' + head + "</thead><tbody>" + rows + "</tbody></table>";
      }
    }

    // ── Teams / user tags / client IPs ──
    const renderAggTable = (wrapId, rows, cols, rowHtml) => {
      const wrap = document.getElementById(wrapId);
      if (!wrap) return;
      if (!rows.length) {
        wrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
        return;
      }
      const head = "<tr>" + cols.map((c) =>
        "<th" + (c.cls ? ' class="' + c.cls + '"' : "") + ">" + esc(t(c.labelKey)) + "</th>"
      ).join("") + "</tr>";
      wrap.innerHTML =
        '<table class="an-table"><thead>' + head + "</thead><tbody>" +
        rows.map(rowHtml).join("") + "</tbody></table>";
    };
    const numCol = (labelKey) => ({ labelKey, cls: "num" });
    renderAggTable(
      "cs-teams",
      data.teams || [],
      [{ labelKey: "consumption.th.team" }, numCol("consumption.th.keys"),
       numCol("analytics.metrics.requests"), numCol("analytics.metrics.input_tokens"),
       numCol("analytics.metrics.output_tokens"), numCol("analytics.metrics.errors")],
      (r) =>
        "<tr>" +
          "<td>" + (r.team_id
            ? esc(r.team_id)
            : '<span class="an-dim">' + esc(t("consumption.none_team")) + "</span>") + "</td>" +
          '<td class="num">' + fmtFullNum(r.active_keys) + "</td>" +
          '<td class="num">' + fmtFullNum(r.requests) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.input_tokens) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.output_tokens) + "</td>" +
          '<td class="num' + (r.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(r.errors) + "</td>" +
        "</tr>"
    );
    renderAggTable(
      "cs-tags",
      data.user_tags || [],
      [{ labelKey: "consumption.th.tag" }, numCol("analytics.metrics.requests"),
       numCol("analytics.metrics.input_tokens"), numCol("analytics.metrics.output_tokens"),
       numCol("analytics.metrics.errors")],
      (r) =>
        "<tr>" +
          "<td>" + esc(r.user_tag1) + "</td>" +
          '<td class="num">' + fmtFullNum(r.requests) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.input_tokens) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.output_tokens) + "</td>" +
          '<td class="num' + (r.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(r.errors) + "</td>" +
        "</tr>"
    );
    renderAggTable(
      "cs-ips",
      data.client_ips || [],
      [{ labelKey: "consumption.th.ip" }, numCol("analytics.metrics.requests"),
       numCol("analytics.metrics.input_tokens"), numCol("analytics.metrics.output_tokens"),
       numCol("analytics.metrics.errors")],
      (r) =>
        "<tr>" +
          "<td>" + (r.client_ip
            ? esc(r.client_ip)
            : '<span class="an-dim">' + esc(t("consumption.unknown_ip")) + "</span>") + "</td>" +
          '<td class="num">' + fmtFullNum(r.requests) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.input_tokens) + "</td>" +
          '<td class="num">' + fmtCompactNum(r.output_tokens) + "</td>" +
          '<td class="num' + (r.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(r.errors) + "</td>" +
        "</tr>"
    );
  }

  function renderConsumptionKey(body) {
    const sub = document.getElementById("cs-subtitle");
    const data = csKeyData;
    const keyHash = currentKeyFromHash();
    if (sub) {
      sub.textContent = data && (data.key_alias || data.key_name)
        ? (data.key_alias || data.key_name) + " · " + shortHash(keyHash)
        : keyHash || "—";
    }
    if (!data || !data.ready) {
      const detail = data && data.error ? " — " + esc(String(data.error)) : "";
      body.innerHTML = '<p class="loading">' + esc(t("analytics.unavailable")) + detail + "</p>";
      return;
    }

    const errRate = data.requests > 0 ? (data.errors / data.requests * 100) : 0;
    const cards = [
      { label: t("analytics.metrics.requests"), value: fmtFullNum(data.requests), hint: "" },
      { label: t("analytics.metrics.input_tokens"), value: fmtCompactNum(data.input_tokens), hint: "" },
      { label: t("analytics.metrics.output_tokens"), value: fmtCompactNum(data.output_tokens), hint: "" },
      { label: t("model.metrics.cache_hit"), value: fmtPct(
          data.input_tokens > 0 ? data.cached_tokens / data.input_tokens : null),
        hint: t("model.metrics.cache_hit_hint") },
      { label: t("analytics.metrics.errors"), value: fmtFullNum(data.errors),
        hint: errRate.toFixed(2) + "%" },
      { label: t("model.metrics.avg_duration"), value: fmtMs(data.avg_duration_ms),
        hint: t("model.metrics.avg_duration_hint") },
      { label: t("model.metrics.avg_ttft"), value: fmtMs(data.avg_ttft_ms),
        hint: t("model.metrics.avg_ttft_hint") },
    ];
    const metrics = '<div class="an-metrics">' + cards.map((c) =>
      '<div class="an-metric">' +
        '<div class="an-metric-label">' + esc(c.label) + "</div>" +
        '<div class="an-metric-value">' + esc(c.value) + "</div>" +
        (c.hint ? '<div class="an-metric-hint">' + esc(c.hint) + "</div>" : "") +
      "</div>"
    ).join("") + "</div>";

    const chartCard = (id, titleKey, hint) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '"></div>' +
      "</div>";
    const bucketHint = t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) });

    body.innerHTML =
      '<a class="tr-back" href="#/admin/analytics/consumption">← ' + esc(t("consumption.back_keys")) + "</a>" +
      metrics +
      chartCard("csk-chart-req", "model.series.requests", bucketHint) +
      chartCard("csk-chart-tokens", "model.series.tokens", bucketHint) +
      chartCard("csk-chart-cache", "model.series.cache", bucketHint) +
      chartCard("csk-chart-latency", "model.series.latency", bucketHint);

    const total = Math.max(1, Number(data.total_slots) || 144);
    const bucket = Math.max(60, Number(data.bucket_secs) || 600);
    const since = Number(data.since_epoch) || 0;
    const span = data.range === "today"
      ? Math.min(Math.max(Math.floor((Date.now() / 1000 - since) / bucket) + 1, 1), total)
      : total;
    const req = Array.from({ length: total }, () => 0);
    const err = Array.from({ length: total }, () => 0);
    const input = Array.from({ length: total }, () => 0);
    const output = Array.from({ length: total }, () => 0);
    const cached = Array.from({ length: total }, () => 0);
    const dur = Array.from({ length: total }, () => null);
    (data.series || []).forEach((p) => {
      const idx = Math.round((p.slot_epoch - since) / bucket);
      if (idx < 0 || idx >= total) return;
      req[idx] += p.requests || 0;
      err[idx] += p.errors || 0;
      input[idx] += p.input_tokens || 0;
      output[idx] += p.output_tokens || 0;
      cached[idx] += p.cached_tokens || 0;
      if (p.avg_duration_ms != null) dur[idx] = p.avg_duration_ms;
    });
    const ratioAt = (i) => (input[i] > 0 ? cached[i] / input[i] : null);
    const C_MAIN = "var(--primary)", C_ALT = "var(--warn)", C_ERR = "var(--danger)";
    renderTrendChart("csk-chart-req", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.requests"), color: C_MAIN, values: req },
        { label: t("analytics.metrics.errors"), color: C_ERR, values: err },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.requests"), value: fmtFullNum(req[i]) },
        { label: t("analytics.metrics.errors"), value: fmtFullNum(err[i]) },
      ],
    });
    renderTrendChart("csk-chart-tokens", {
      since, bucket, total, span,
      series: [
        { label: t("analytics.series.input"), color: C_MAIN, values: input },
        { label: t("analytics.series.output"), color: C_ALT, values: output },
      ],
      tooltipRows: (i) => [
        { label: t("analytics.series.input"), value: fmtFullNum(input[i]) },
        { label: t("analytics.series.output"), value: fmtFullNum(output[i]) },
      ],
    });
    renderTrendChart("csk-chart-cache", {
      since, bucket, total, span, yMax: 1,
      fmtY: (v) => Math.round(v * 100) + "%",
      series: [{ label: t("model.series.cache"), color: C_MAIN,
        values: Array.from({ length: total }, (_, i) => ratioAt(i)) }],
      tooltipRows: (i) => [{ label: t("model.series.cache"), value: fmtPct(ratioAt(i)) }],
    });
    renderTrendChart("csk-chart-latency", {
      since, bucket, total, span,
      fmtY: fmtAxisMs,
      series: [{ label: t("model.series.latency"), color: C_MAIN, values: dur }],
      tooltipRows: (i) => [{ label: t("model.series.latency"), value: fmtMs(dur[i]) }],
    });
  }

  function shortHash(hash) {
    const s = String(hash || "");
    return s.length > 12 ? s.slice(0, 8) + "…" : s;
  }

  // ── Schedule & Cache History ─────────────────────────
  // Answers "did key-affinity routing actually improve cache hit and
  // TTFT": schedule policy distribution over time, KV prefix hit / trie
  // utilization / provider cache ratio trends, and a per-policy
  // comparison table. 60s poll like the other cached analytics views.
  let scheduleTimer = null;
  let scheduleData = null;

  function startSchedulePoll() {
    stopSchedulePoll();
    loadSchedule(false);
    scheduleTimer = setInterval(() => loadSchedule(false), 60000);
  }

  function stopSchedulePoll() {
    if (scheduleTimer) {
      clearInterval(scheduleTimer);
      scheduleTimer = null;
    }
  }

  function setupSchedulePage() {
    const btn = document.getElementById("btn-refresh-schedule");
    if (btn && !btn.dataset.bound) {
      btn.dataset.bound = "1";
      btn.addEventListener("click", () => loadSchedule(true));
    }
    const bar = document.getElementById("sc-range");
    if (bar && !bar.dataset.bound) {
      bar.dataset.bound = "1";
      bar.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-range]");
        if (!b || b.dataset.range === analyticsRange) return;
        analyticsRange = b.dataset.range;
        localStorage.setItem("analyticsRange", analyticsRange);
        updateAnalyticsRangeUI();
        loadSchedule(false);
      });
    }
    updateAnalyticsRangeUI();
  }

  async function loadSchedule(force) {
    const requested = analyticsRange;
    try {
      const res = await api(
        "/admin/stats/schedule?range=" + analyticsRange + (force ? "&force=1" : "")
      );
      // A range switch can race the in-flight request — drop stale renders.
      if (requested !== analyticsRange) return;
      scheduleData = res;
      renderSchedule();
    } catch (e) {
      // Read-only poller — api() already surfaces auth problems.
    }
  }

  function renderSchedule() {
    const body = document.getElementById("sc-body");
    if (!body) return;
    const sub = document.getElementById("sc-subtitle");
    if (sub) sub.textContent = t("schedule.subtitle");
    const data = scheduleData;
    if (!data || !data.ready) {
      const detail = data && data.error ? " — " + esc(String(data.error)) : "";
      body.innerHTML = '<p class="loading">' + esc(t("analytics.unavailable")) + detail + "</p>";
      return;
    }

    const errRate = data.requests > 0 ? (data.errors / data.requests * 100) : 0;
    const cards = [
      { label: t("analytics.metrics.requests"), value: fmtFullNum(data.requests), hint: "" },
      { label: t("analytics.metrics.errors"), value: fmtFullNum(data.errors),
        hint: errRate.toFixed(2) + "%" },
      { label: t("schedule.metrics.kv_hit"), value: fmtPct(data.kv_hit_ratio),
        hint: t("schedule.metrics.kv_hit_hint") },
      { label: t("schedule.metrics.trie_util"), value: fmtPct(data.trie_util_ratio),
        hint: t("schedule.metrics.trie_util_hint") },
      { label: t("model.metrics.cache_hit"), value: fmtPct(data.cache_hit_ratio),
        hint: t("model.metrics.cache_hit_hint") },
    ];
    const metrics = '<div class="an-metrics">' + cards.map((c) =>
      '<div class="an-metric">' +
        '<div class="an-metric-label">' + esc(c.label) + "</div>" +
        '<div class="an-metric-value">' + esc(c.value) + "</div>" +
        (c.hint ? '<div class="an-metric-hint">' + esc(c.hint) + "</div>" : "") +
      "</div>"
    ).join("") + "</div>";

    const chartCard = (id, titleKey, hint) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '"></div>' +
      "</div>";
    const bucketHint = t("model.series.hint", { bucket: bucketLabel(data.bucket_secs) });
    const tableCard = (id, titleKey, hint, inner) =>
      '<div class="card an-panel">' +
        '<div class="an-card-head"><h3>' + esc(t(titleKey)) + '</h3><span class="an-hint">' + esc(hint) + "</span></div>" +
        '<div id="' + id + '">' + inner + "</div>" +
      "</div>";

    body.innerHTML = metrics +
      chartCard("sc-chart-policy", "schedule.chart.policy", bucketHint) +
      chartCard("sc-chart-kv", "schedule.chart.kv", bucketHint) +
      chartCard("sc-chart-trie", "schedule.chart.trie", bucketHint) +
      chartCard("sc-chart-cache", "schedule.chart.cache", bucketHint) +
      tableCard("sc-policy-table", "schedule.table.title",
        t("schedule.table.hint"), "");

    const total = Math.max(1, Number(data.total_slots) || 144);
    const bucket = Math.max(60, Number(data.bucket_secs) || 600);
    const since = Number(data.since_epoch) || 0;
    const span = data.range === "today"
      ? Math.min(Math.max(Math.floor((Date.now() / 1000 - since) / bucket) + 1, 1), total)
      : total;
    const C_MAIN = "var(--primary)";

    // ── Policy trend: one line per policy, ordered by window requests ──
    const policyTotals = new Map();
    (data.policy_series || []).forEach((p) => {
      policyTotals.set(p.policy, (policyTotals.get(p.policy) || 0) + (p.requests || 0));
    });
    const policyOrder = [...policyTotals.keys()].sort(
      (a, b) => (policyTotals.get(b) || 0) - (policyTotals.get(a) || 0)
    );
    const policyGrids = new Map(policyOrder.map((p) => [p, Array.from({ length: total }, () => 0)]));
    (data.policy_series || []).forEach((p) => {
      const grid = policyGrids.get(p.policy);
      if (!grid) return;
      const idx = Math.round((p.slot_epoch - since) / bucket);
      if (idx < 0 || idx >= total) return;
      grid[idx] += p.requests || 0;
    });
    if (policyOrder.length) {
      renderTrendChart("sc-chart-policy", {
        since, bucket, total, span,
        series: policyOrder.map((p, i) => ({
          label: p, color: deploymentColor(i), values: policyGrids.get(p),
        })),
        tooltipRows: (i) => policyOrder.map((p) => ({
          label: p, value: fmtFullNum(policyGrids.get(p)[i]),
        })),
      });
    } else {
      const wrap = document.getElementById("sc-chart-policy");
      if (wrap) wrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
    }

    // ── Ratio trends: null (no denominator) breaks the line ──
    const ratioGrid = (pick) => {
      const grid = Array.from({ length: total }, () => null);
      (data.series || []).forEach((p) => {
        const idx = Math.round((p.slot_epoch - since) / bucket);
        if (idx < 0 || idx >= total) return;
        grid[idx] = pick(p);
      });
      return grid;
    };
    const pctChart = (id, labelKey, grid) => {
      if (!grid.some((v) => v != null)) {
        const wrap = document.getElementById(id);
        if (wrap) wrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
        return;
      }
      renderTrendChart(id, {
        since, bucket, total, span, yMax: 1,
        fmtY: (v) => Math.round(v * 100) + "%",
        series: [{ label: t(labelKey), color: C_MAIN, values: grid }],
        tooltipRows: (i) => [{ label: t(labelKey), value: fmtPct(grid[i]) }],
      });
    };
    pctChart("sc-chart-kv", "schedule.chart.kv", ratioGrid((p) => p.kv_hit_ratio));
    pctChart("sc-chart-trie", "schedule.chart.trie", ratioGrid((p) => p.trie_util_ratio));
    pctChart("sc-chart-cache", "schedule.chart.cache",
      ratioGrid((p) => p.cache_hit_ratio));

    // ── Policy comparison table ──
    const tableWrap = document.getElementById("sc-policy-table");
    if (tableWrap) {
      const policies = data.policies || [];
      if (!policies.length) {
        tableWrap.innerHTML = '<p class="loading">' + esc(t("common.no_records")) + "</p>";
      } else {
        const th = (labelKey, cls) =>
          "<th" + (cls ? ' class="' + cls + '"' : "") + ">" + esc(t(labelKey)) + "</th>";
        const head = "<tr>" +
          th("schedule.th.policy") + th("analytics.metrics.requests", "num") +
          th("analytics.metrics.errors", "num") +
          th("schedule.th.kv", "num") + th("schedule.th.trie", "num") +
          th("schedule.th.cache", "num") +
          th("schedule.th.avg_duration", "num") + th("schedule.th.avg_ttft", "num") +
          th("schedule.th.avg_queue", "num") + "</tr>";
        const rows = policies.map((p, i) =>
          '<tr><td><span class="tr-swatch" style="background:' + deploymentColor(i) +
            '"></span> ' + esc(p.policy) + "</td>" +
            '<td class="num">' + fmtFullNum(p.requests) + "</td>" +
            '<td class="num' + (p.errors > 0 ? " an-err-text" : "") + '">' + fmtFullNum(p.errors) + "</td>" +
            '<td class="num">' + fmtPct(p.kv_hit_ratio) + "</td>" +
            '<td class="num">' + fmtPct(p.trie_util_ratio) + "</td>" +
            '<td class="num">' + fmtPct(p.cache_hit_ratio) + "</td>" +
            '<td class="num">' + fmtMs(p.avg_duration_ms) + "</td>" +
            '<td class="num">' + fmtMs(p.avg_ttft_ms) + "</td>" +
            '<td class="num">' + fmtMs(p.avg_queue_wait_ms) + "</td>" +
          "</tr>"
        ).join("");
        tableWrap.innerHTML =
          '<table class="an-table"><thead>' + head + "</thead><tbody>" + rows + "</tbody></table>";
      }
    }
  }

  // ── In-Flight ─────────────────────────────────────────
  let inflightTimer = null;

  // ── System Pressure ───────────────────────────────────
  // 5s poll + canvas redraw. Stops when leaving admin-stress section.
  // Data is per-instance 10s MAX points with 24h retention (DB-backed;
  // every dashboard reads the same rows). The client caches the full
  // window and polls incrementally: only points newer than the cursor
  // cross the wire after the initial load.
  let stressTimer = null;
  // Last uptime map pulled by renderStress — kept so a language switch can
  // re-render (chips + duration formatting are language-dependent)
  // immediately instead of waiting for the next 5s poll.
  let stressUptimeMap = {};
  let stressSelfId = "";
  // instance_id -> samples[{ts, cpu_pct, …}]; newest ts seen = `since`
  // cursor for the next incremental poll.
  let stressSeries = {};
  let stressSince = 0;

  document.addEventListener("languagechange", () => {
    renderStressUptime(stressSelfId, stressUptimeMap);
  });

  function startStressPoll() {
    stopStressPoll();
    // Immediate fetch so the chart appears without waiting the first tick.
    loadStress();
    stressTimer = setInterval(loadStress, 5000);
  }

  function stopStressPoll() {
    if (stressTimer) {
      clearInterval(stressTimer);
      stressTimer = null;
    }
  }

  async function loadStress() {
    try {
      const res = await api("/admin/stress/history?since=" + stressSince);
      renderStress(res);
    } catch (e) {
      // Silently skip — dashboard is read-only, errors shouldn't spam the
      // console every 5s. Network errors usually mean logout.
    }
  }

  // ── Status / Alerts ───────────────────────────────────
  // Nav dot + status page. A slow global poll (30s) keeps the nav dot fresh
  // even when the user is elsewhere; entering the status page switches to a
  // faster poll and re-renders the cards.
  let alertsTimer = null;
  let navDotTimer = null;

  function startAlertsPoll() {
    stopAlertsPoll();
    loadAlerts();
    alertsTimer = setInterval(loadAlerts, 5000);
  }

  function stopAlertsPoll() {
    if (alertsTimer) {
      clearInterval(alertsTimer);
      alertsTimer = null;
    }
  }

  function startNavDotPoll() {
    if (navDotTimer) return;
    updateAlertNavDot();
    navDotTimer = setInterval(updateAlertNavDot, 30000);
  }

  function stopNavDotPoll() {
    if (navDotTimer) {
      clearInterval(navDotTimer);
      navDotTimer = null;
    }
  }

  async function fetchAlerts() {
    try {
      return await api("/admin/alerts");
    } catch (e) {
      return null; // read-only poll — don't spam console
    }
  }

  function setNavDot(healthy) {
    const dot = document.getElementById("alert-nav-dot");
    if (!dot) return;
    dot.classList.toggle("green", healthy);
    dot.classList.toggle("red", !healthy);
    dot.setAttribute("title", healthy ? t("status.healthy") : t("status.unhealthy"));
  }

  async function updateAlertNavDot() {
    const snap = await fetchAlerts();
    if (snap) setNavDot(snap.healthy);
  }

  async function loadAlerts() {
    const snap = await fetchAlerts();
    if (!snap) return;
    setNavDot(snap.healthy);

    const banner = document.getElementById("status-health-banner");
    if (banner) {
      banner.classList.toggle("status-banner--green", snap.healthy);
      banner.classList.toggle("status-banner--red", !snap.healthy);
      banner.textContent = snap.healthy
        ? t("status.healthy")
        : t("status.unhealthy_count", { count: snap.active_count });
    }

    const activeCount = document.getElementById("status-active-count");
    if (activeCount) {
      activeCount.textContent = String(snap.active_count || 0);
      activeCount.classList.toggle("status-panel__count--red", (snap.active_count || 0) > 0);
      activeCount.classList.toggle("status-panel__count--green", !(snap.active_count || 0));
    }
    const historyCount = document.getElementById("status-history-count");
    if (historyCount) historyCount.textContent = String((snap.history || []).length);

    renderActiveAlerts(snap.active || []);
    renderAlertHistory(snap.history || []);
  }

  function fmtAlertTs(ms) {
    if (!ms) return "—";
    return new Date(ms).toLocaleString();
  }

  // "2h 13m" / "45s" — for live alerts duration grows until cleared.
  function fmtDuration(fromMs, toMs) {
    if (!fromMs) return "—";
    const end = toMs || Date.now();
    let s = Math.max(0, Math.floor((end - fromMs) / 1000));
    const d = Math.floor(s / 86400); s -= d * 86400;
    const h = Math.floor(s / 3600); s -= h * 3600;
    const m = Math.floor(s / 60); s -= m * 60;
    if (d > 0) return `${d}d ${h}h`;
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m ${s}s`;
    return `${s}s`;
  }

  function alertKindLabel(kind) {
    if (kind === "deployment_auto_disabled") return t("status.kind.deployment");
    if (kind === "otel_exporter_offline") return t("status.kind.otel");
    return kind || "—";
  }

  function renderActiveAlerts(alerts) {
    const wrap = document.getElementById("status-active-wrap");
    if (!wrap) return;
    if (alerts.length === 0) {
      wrap.innerHTML = `<div class="status-empty"><span class="status-empty__icon">✓</span>${t("status.no_active")}</div>`;
      return;
    }
    wrap.innerHTML = alerts.map((a) => `
      <div class="alert-card alert-card--red">
        <div class="alert-card__top">
          <span class="alert-card__badge alert-card__badge--red"></span>
          <span class="alert-card__kind">${esc(alertKindLabel(a.kind))}</span>
          <span class="alert-card__target">${esc(a.target || a.key)}</span>
          <span class="alert-card__duration">${t("status.duration_prefix")}${esc(fmtDuration(a.raised_at))}</span>
        </div>
        <div class="alert-card__message">${esc(a.message || "")}</div>
        <div class="alert-card__times">
          <span>${t("status.raised_at")} ${esc(fmtAlertTs(a.raised_at))}</span>
          <span class="alert-card__live">${t("status.ongoing")}</span>
        </div>
      </div>
    `).join("");
  }

  function renderAlertHistory(history) {
    const wrap = document.getElementById("status-history-wrap");
    if (!wrap) return;
    if (history.length === 0) {
      wrap.innerHTML = `<div class="status-empty"><span class="status-empty__icon">—</span>${t("status.no_history")}</div>`;
      return;
    }
    wrap.innerHTML = history.map((a) => {
      const cleared = a.status === "cleared";
      return `
      <div class="alert-card ${cleared ? "alert-card--green" : "alert-card--red"}">
        <div class="alert-card__top">
          <span class="alert-card__badge ${cleared ? "alert-card__badge--green" : "alert-card__badge--red"}"></span>
          <span class="alert-card__kind">${esc(alertKindLabel(a.kind))}</span>
          <span class="alert-card__target">${esc(a.target || a.key)}</span>
          <span class="alert-card__duration">${t("status.duration_prefix")}${esc(fmtDuration(a.raised_at, a.cleared_at))}</span>
        </div>
        <div class="alert-card__message">${esc(a.message || "")}</div>
        <div class="alert-card__times">
          <span>${t("status.raised_at")} ${esc(fmtAlertTs(a.raised_at))}</span>
          <span>→</span>
          <span>${cleared ? `${t("status.cleared_at")} ${esc(fmtAlertTs(a.cleared_at))}` : t("status.ongoing")}</span>
        </div>
      </div>
    `; }).join("");
  }

  // Fold the response into the per-instance cache. Server rows are
  // ts-ascending per instance; resent boundary points replace, newer ones
  // append. Points past the 24h window are trimmed client-side so the
  // cache mirrors the DB's retention and stays bounded.
  function mergeStressSeries(instances) {
    const cutoff = Math.floor(Date.now() / 1000) - 24 * 3600;
    for (const inst of instances || []) {
      let arr = stressSeries[inst.instance_id] || (stressSeries[inst.instance_id] = []);
      for (const s of inst.samples || []) {
        if (s.ts > stressSince) stressSince = s.ts;
        const last = arr[arr.length - 1];
        if (!last || s.ts > last.ts) arr.push(s);
        else if (s.ts === last.ts) arr[arr.length - 1] = s;
      }
      while (arr.length && arr[0].ts <= cutoff) arr.shift();
      if (!arr.length) delete stressSeries[inst.instance_id];
    }
  }

  function renderStress(snap) {
    mergeStressSeries(snap.instances);

    const selfId = snap.self_instance_id || "";
    const samples = stressSeries[selfId] || [];

    renderStressUptime(snap.self_instance_id, snap.uptimes);

    // Every instance (self included) reads from the same DB rows, so all
    // dashboards show the same picture. Self renders as the solid primary
    // main line; peers are dashed overlays in their badge color (same
    // peerColor as the stats page, an instance is one color everywhere).
    const overlayFor = (key) =>
      Object.keys(stressSeries)
        .filter((id) => id !== selfId)
        .map((id) => ({
          color: peerColor(id),
          points: stressSeries[id].map((s) => ({ ts: s.ts, v: s[key] })),
        }))
        .filter((o) => o.points.length > 0);
    renderStressLegend(selfId);

    // CPU = process-level (utime+stime), not normalized. May go far past
    // num_workers × 100 because tokio's blocking pool runs threads outside
    // the worker pool (prompt-log gzip, DB work, file I/O). Y axis auto-
    // scales.
    drawMetricCanvas({
      canvasId: "stress-cpu-canvas",
      valueId: "stress-cpu-value",
      samples,
      accessor: (s) => s.cpu_pct,
      yMax: "auto",
      yMinFloor: 100,
      color: cssVar("--primary") || "#9376ff",
      emptyHint: "Collecting… (first point closes ~10s)",
      formatValue: (v) => v.toFixed(1) + "%",
      formatY: (v) => v.toFixed(0) + "%",
      overlays: overlayFor("cpu_pct"),
    });

    // RSS: bytes → MiB / GiB.
    drawMetricCanvas({
      canvasId: "stress-rss-canvas",
      valueId: "stress-rss-value",
      samples,
      accessor: (s) => s.rss_bytes,
      yMax: "auto",
      yMinFloor: 100 * 1024 * 1024,
      color: cssVar("--primary") || "#9376ff",
      emptyHint: "—",
      formatValue: formatBytes,
      formatY: (v) => formatBytes(v, true),
      overlays: overlayFor("rss_bytes"),
    });

    // Worker queue depth.
    drawMetricCanvas({
      canvasId: "stress-worker-queue-canvas",
      valueId: "stress-worker-queue-value",
      samples,
      accessor: (s) => s.worker_queue_depth,
      yMax: "auto",
      color: cssVar("--primary") || "#9376ff",
      emptyHint: "—",
      formatValue: (v) => String(v),
      formatY: (v) => String(Math.round(v)),
      overlays: overlayFor("worker_queue_depth"),
    });

    // Blocking pool queue.
    drawMetricCanvas({
      canvasId: "stress-blocking-queue-canvas",
      valueId: "stress-blocking-queue-value",
      samples,
      accessor: (s) => s.blocking_tasks_queued,
      yMax: "auto",
      color: cssVar("--primary") || "#9376ff",
      emptyHint: "—",
      formatValue: (v) => String(v),
      formatY: (v) => String(Math.round(v)),
      overlays: overlayFor("blocking_tasks_queued"),
    });

    // Inflight requests — soft fill underneath the line.
    drawMetricCanvas({
      canvasId: "stress-inflight-canvas",
      valueId: "stress-inflight-value",
      samples,
      accessor: (s) => s.inflight,
      yMax: "auto",
      color: cssVar("--primary") || "#9376ff",
      fill: cssVar("--primary-glow") || "rgba(147,118,255,.20)",
      emptyHint: "—",
      formatValue: (v) => String(v),
      formatY: (v) => String(Math.round(v)),
      overlays: overlayFor("inflight"),
    });

    // Flow-control queue depth — requests waiting for a slot (normal + VIP
    // summed across deployments). Dispatched requests are the inflight chart
    // above; together they give total flow-control occupancy.
    drawMetricCanvas({
      canvasId: "stress-fc-queue-canvas",
      valueId: "stress-fc-queue-value",
      samples,
      accessor: (s) => s.fc_queue,
      yMax: "auto",
      color: cssVar("--primary") || "#9376ff",
      emptyHint: "—",
      formatValue: (v) => String(v),
      formatY: (v) => String(Math.round(v)),
      overlays: overlayFor("fc_queue"),
    });
  }

  // One shared legend for all six charts — they always show the same
  // instance set. Hidden when self is alone. A peer whose newest point is
  // >30s old (sampler writes every 10s) is dimmed: instance down, line
  // kept for its remaining history.
  function renderStressLegend(selfId) {
    const el = document.getElementById("stress-legend");
    if (!el) return;
    const ids = Object.keys(stressSeries);
    if (ids.length < 2) {
      el.hidden = true;
      el.innerHTML = "";
      return;
    }
    el.hidden = false;
    const now = Math.floor(Date.now() / 1000);
    const chip = (id, isSelf) => {
      const newest = stressSeries[id][stressSeries[id].length - 1].ts;
      const stale = !isSelf && now - newest > 30;
      const swatchStyle = isSelf ? "" : ` style="border-color:${peerColor(id)}"`;
      const swatchClass = isSelf ? " stress-legend__swatch--self" : "";
      const chipClass = stale ? " stress-legend__chip--stale" : "";
      const label = isSelf ? t("stress.legend.self") : instanceChip(id);
      return `<span class="stress-legend__chip${chipClass}" title="${esc(id)}"><span class="stress-legend__swatch${swatchClass}"${swatchStyle}></span>${label}</span>`;
    };
    const peers = ids.filter((id) => id !== selfId).sort();
    el.innerHTML =
      `<span class="stress-legend__note">${esc(t("stress.legend.note"))}</span>` +
      [chip(selfId, true)].concat(peers.map((id) => chip(id, false))).join("");
  }

  // Uptime strip: one entry per live instance — self labeled, peers as
  // id chips (per-instance data, same convention as the legend below).
  // Only live instances appear (registry heartbeat); a dead instance's
  // curves stay in the charts for their 24h but its uptime is gone with
  // the process.
  function renderStressUptime(selfId, uptimes) {
    stressSelfId = selfId || "";
    stressUptimeMap = uptimes || {};
    const box = document.getElementById("stress-uptime-items");
    if (!box) return;
    const ids = Object.keys(stressUptimeMap).sort((a, b) =>
      a === stressSelfId ? -1 : b === stressSelfId ? 1 : a.localeCompare(b));
    if (!ids.length) {
      box.innerHTML = '<span class="stress-uptime__value">—</span>';
      return;
    }
    box.innerHTML = ids
      .map((id) => {
        const label = id === stressSelfId
          ? '<span class="stress-uptime__self">' + esc(t("topbar.self_instance")) + "</span>"
          : instanceChip(id);
        return (
          '<span class="stress-uptime__item">' +
          label +
          '<span class="stress-uptime__value">' + esc(formatUptime(Number(stressUptimeMap[id]) || 0)) + "</span>" +
          "</span>"
        );
      })
      .join("");
  }

  // Process uptime → "0天 1小时 30分钟 15秒" (zh) / "0d 1h 30m 15s" (en).
  // All four units are always shown — fixed width means the 1.5s poll
  // refresh never makes the value jump around. Deliberately NOT named
  // `formatDuration`: a same-name declaration would hoist over the plan
  // window formatter further below and silently win (that's how
  // "1.5166666min" ended up on screen once).
  function formatUptime(secs) {
    const d = Math.floor(secs / 86400);
    const h = Math.floor((secs % 86400) / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = Math.floor(secs % 60);
    if ((window.__i18n && window.__i18n.currentLang()) === "en") {
      return d + "d " + h + "h " + m + "m " + s + "s";
    }
    return d + "天 " + h + "小时 " + m + "分钟 " + s + "秒";
  }

  // Bytes → "1.23 GiB" / "456 MiB". compact=true → short form for Y axis.
  function formatBytes(b, compact) {
    if (b >= 1024 * 1024 * 1024) {
      return (b / 1024 / 1024 / 1024).toFixed(compact ? 1 : 2) + " GiB";
    }
    if (b >= 1024 * 1024) {
      return (b / 1024 / 1024).toFixed(compact ? 0 : 0) + " MiB";
    }
    return (b / 1024).toFixed(0) + " KiB";
  }

  // Round max up to a "nice" value and pick a tick step that yields ~5 divisions.
  // Returns { max, step }. Used to draw a clean Y axis instead of relying on
  // raw peak × 1.15 which produces ugly labels like "268".
  function niceMaxAndStep(rawMax, targetTicks) {
    if (!isFinite(rawMax) || rawMax <= 0) return { max: 5, step: 1 };
    const rawStep = rawMax / targetTicks;
    const magnitude = Math.pow(10, Math.floor(Math.log10(rawStep)));
    const normalized = rawStep / magnitude;
    let step;
    if (normalized < 1.5) step = 1;
    else if (normalized < 3) step = 2;
    else if (normalized < 7) step = 5;
    else step = 10;
    step *= magnitude;
    const max = Math.ceil(rawMax / step) * step;
    return { max, step };
  }

  // Pick a "nice" time step (in seconds) for the X axis so labels land on
  // recognizable boundaries (whole minutes / 5 min / 15 min / etc). Returns
  // the smallest candidate ≥ range/targetTicks, falling back to 1h.
  function niceTimeStep(rangeSec, targetTicks) {
    const raw = rangeSec / Math.max(1, targetTicks);
    const candidates = [10, 30, 60, 120, 300, 600, 900, 1800, 3600];
    for (const c of candidates) {
      if (c >= raw) return c;
    }
    return 3600;
  }

  // Format a Unix-seconds timestamp as local-time HH:MM. Used for X-axis
  // labels — the dashboard is operator-facing, so wall-clock time is what
  // the operator wants to see (UTC labels would force mental arithmetic).
  function formatTs(ts) {
    const d = new Date(ts * 1000);
    const hh = String(d.getHours()).padStart(2, "0");
    const mm = String(d.getMinutes()).padStart(2, "0");
    return hh + ":" + mm;
  }

  // Read a CSS custom property from :root. Canvas APIs don't accept CSS
  // variables directly, so we resolve them in JS — this is what makes the
  // chart adapt to light/dark themes.
  let _cssVarCache = null;
  let _cssVarTheme = null;
  function cssVar(name) {
    const theme = document.documentElement.dataset.theme || "dark";
    if (_cssVarCache && _cssVarTheme === theme) return _cssVarCache[name] || "";
    _cssVarTheme = theme;
    const styles = getComputedStyle(document.documentElement);
    _cssVarCache = {
      "--text1": styles.getPropertyValue("--text1").trim(),
      "--text2": styles.getPropertyValue("--text2").trim(),
      "--text3": styles.getPropertyValue("--text3").trim(),
      "--border": styles.getPropertyValue("--border").trim(),
      "--surface2": styles.getPropertyValue("--surface2").trim(),
      "--primary": styles.getPropertyValue("--primary").trim(),
      "--primary-glow": styles.getPropertyValue("--primary-glow").trim(),
    };
    return _cssVarCache[name] || "";
  }
  // Re-alpha an rgba() string for canvas gradient stops (used by the area
  // fill fade). Non-rgba input passes through untouched.
  function fadeRgba(str, alpha) {
    const m = /^rgba?\(([^)]+)\)$/.exec(String(str).trim());
    if (!m) return str;
    const parts = m[1].split(",").map((x) => x.trim());
    if (parts.length < 3) return str;
    return "rgba(" + parts[0] + "," + parts[1] + "," + parts[2] + "," + alpha + ")";
  }

  // Invalidate cache on theme toggle and immediately redraw current charts.
  document.addEventListener("themechange", () => {
    _cssVarCache = null;
    if (sectionFromHash(location.hash) === "admin-stress") loadStress();
  });

  // Generic single-metric canvas renderer.
  // - yMax: number (fixed scale) | "auto" (round peak up to a nice value)
  // - tickStep: number | undefined — Y-axis grid step. If omitted for fixed
  //   yMax, defaults to yMax/10 (10 divisions). For "auto" yMax, derived from
  //   niceMaxAndStep.
  // - warnThreshold: number | null — draws red warning band above this Y value
  // - fill: rgba string | null — soft fill under the line
  function drawMetricCanvas(opts) {
    const canvas = document.getElementById(opts.canvasId);
    if (!canvas) return;
    const valueEl = document.getElementById(opts.valueId);
    const samples = opts.samples;
    // Overlay series (peer-instance lines): each is {color, points:[{ts,v}]}.
    // Drawn dashed so a peer is distinguishable from the solid self line
    // even when its palette color lands near the primary color.
    const overlays = opts.overlays || [];

    // Match canvas backing resolution to the CSS pixel box × devicePixelRatio.
    // Without this, the 1200×220 backing gets stretched by the browser when
    // the rendered width is larger — text glyphs smear horizontally.
    const cssW = canvas.clientWidth || canvas.width;
    const cssH = canvas.clientHeight || canvas.height;
    const dpr = window.devicePixelRatio || 1;
    const targetW = Math.max(1, Math.round(cssW * dpr));
    const targetH = Math.max(1, Math.round(cssH * dpr));
    if (canvas.width !== targetW || canvas.height !== targetH) {
      canvas.width = targetW;
      canvas.height = targetH;
    }
    const ctx = canvas.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    if (valueEl) valueEl.textContent = opts.emptyHint || "—";
    if (samples.length === 0 && overlays.length === 0) {
      ctx.clearRect(0, 0, cssW, cssH);
      ctx.fillStyle = cssVar("--text3") || "#888";
      ctx.font = "12px sans-serif";
      ctx.textAlign = "left";
      ctx.fillText(opts.emptyHint || "—", 12, 24);
      return;
    }

    const latest = samples[samples.length - 1];
    if (latest && valueEl) {
      valueEl.textContent = opts.formatValue(opts.accessor(latest));
    }

    const values = samples.map(opts.accessor);
    const overlayPeaks = overlays.flatMap((o) => o.points.map((p) => p.v));
    const peak = Math.max(0.0001, ...values, ...overlayPeaks);

    let yMax, tickStep;
    if (typeof opts.yMax === "number") {
      yMax = opts.yMax;
      tickStep = opts.tickStep || yMax / 10;
    } else {
      const floor = opts.yMinFloor || 0;
      const r = niceMaxAndStep(Math.max(floor, peak), 5);
      yMax = r.max;
      tickStep = r.step;
    }

    const padLeft = 52;
    const padRight = 14;
    const padTop = 12;
    const padBot = 34;
    const plotW = cssW - padLeft - padRight;
    const plotH = cssH - padTop - padBot;

    ctx.clearRect(0, 0, cssW, cssH);

    const yFor = (v) => {
      const clamped = Math.min(Math.max(v, 0), yMax);
      return padTop + plotH - (clamped / yMax) * plotH;
    };

    // X-axis maps by sample.ts (real time), not array index. Without this,
    // any time the sampler misses a tick (heavy load → tokio interval Skip
    // behavior drops a few cycles) the chart pretends the gap doesn't
    // exist — points stay equidistant on screen even though wall-clock
    // spacing is uneven, which makes recent data look artificially sparse
    // next to dense early-history data. Using ts preserves the true rhythm.
    // Range spans self + overlays so a peer with longer history than the
    // local buffer still fits the plot instead of drawing off-canvas.
    const overlayTss = overlays.flatMap((o) => o.points.map((p) => p.ts));
    const tMin = Math.min(samples[0] ? samples[0].ts : Infinity, ...overlayTss);
    const tMax = Math.max(
      samples.length ? samples[samples.length - 1].ts : -Infinity,
      ...overlayTss,
    );
    const tRange = Math.max(1, tMax - tMin);
    const xForTs = (t) => padLeft + (plotW * (t - tMin)) / tRange;
    const xFor = (i) => xForTs(samples[i].ts);

    // Y-axis: horizontal grid lines + tick labels (0, step, 2*step, ..., yMax).
    // Colors resolve via cssVar so they follow the active theme.
    const tickColor = cssVar("--text2") || "#555";
    const gridColor = cssVar("--border") || "rgba(127,127,127,0.25)";
    ctx.font = "11px sans-serif";
    ctx.textAlign = "right";
    for (let v = 0; v <= yMax + 1e-6; v += tickStep) {
      const y = yFor(v);
      ctx.strokeStyle = gridColor;
      ctx.setLineDash([]);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(padLeft, y);
      ctx.lineTo(padLeft + plotW, y);
      ctx.stroke();
      ctx.fillStyle = tickColor;
      ctx.fillText(
        typeof opts.formatY === "function" ? opts.formatY(v) : String(Math.round(v)),
        padLeft - 6,
        y + 3,
      );
    }

    // X-axis: vertical grid lines + HH:MM labels at a nice time step.
    // Step is chosen so ~4-7 ticks land across the visible range. Aligned
    // to step boundaries (e.g. every 5 min) so labels read as clock faces
    // rather than arbitrary offsets.
    const tStep = niceTimeStep(tRange, 5);
    const firstTick = Math.ceil(tMin / tStep) * tStep;
    ctx.textAlign = "center";
    for (let t = firstTick; t <= tMax; t += tStep) {
      const x = xForTs(t);
      if (x < padLeft - 0.5 || x > padLeft + plotW + 0.5) continue;
      ctx.strokeStyle = gridColor;
      ctx.setLineDash([]);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(x, padTop);
      ctx.lineTo(x, padTop + plotH);
      ctx.stroke();
      ctx.fillStyle = tickColor;
      ctx.fillText(formatTs(t), x, padTop + plotH + 14);
    }

    // Warning band (CPU > 80% etc) — fill above threshold with translucent red.
    if (opts.warnThreshold != null && opts.warnThreshold < yMax) {
      const warnY = yFor(opts.warnThreshold);
      ctx.fillStyle = "rgba(239, 68, 68, 0.18)";
      ctx.fillRect(padLeft, padTop, plotW, warnY - padTop);
      // Dashed threshold line + label.
      ctx.strokeStyle = "rgba(239, 68, 68, 0.7)";
      ctx.setLineDash([4, 3]);
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(padLeft, warnY);
      ctx.lineTo(padLeft + plotW, warnY);
      ctx.stroke();
      ctx.setLineDash([]);
      ctx.fillStyle = "rgba(239, 68, 68, 0.9)";
      ctx.font = "11px sans-serif";
      ctx.textAlign = "left";
      ctx.fillText(
        typeof opts.formatY === "function" ? opts.formatY(opts.warnThreshold) : opts.warnThreshold,
        padLeft + 4,
        warnY - 3,
      );
    }

    // Soft fill under the line (optional) — vertical fade, strongest at the
    // line's ceiling and transparent at the baseline.
    if (opts.fill) {
      ctx.beginPath();
      values.forEach((v, i) => {
        const x = xFor(i);
        const y = yFor(v);
        if (i === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      });
      ctx.lineTo(xFor(values.length - 1), padTop + plotH);
      ctx.lineTo(xFor(0), padTop + plotH);
      ctx.closePath();
      const grad = ctx.createLinearGradient(0, padTop, 0, padTop + plotH);
      grad.addColorStop(0, opts.fill);
      grad.addColorStop(1, fadeRgba(opts.fill, 0));
      ctx.fillStyle = grad;
      ctx.fill();
    }

    // Main line.
    ctx.beginPath();
    values.forEach((v, i) => {
      const x = xFor(i);
      const y = yFor(v);
      if (i === 0) ctx.moveTo(x, y);
      else ctx.lineTo(x, y);
    });
    ctx.strokeStyle = opts.color;
    ctx.lineWidth = 1.6;
    ctx.setLineDash([]);
    ctx.stroke();

    // Peer overlays: coarser resolution (1/min MAX vs 1Hz), dashed so the
    // self line stays the visual anchor. yFor clamps to [0, yMax] so a
    // peer spike above the local peak can't draw outside the plot.
    overlays.forEach((o) => {
      if (!o.points || o.points.length === 0) return;
      ctx.beginPath();
      o.points.forEach((p, i) => {
        const x = xForTs(p.ts);
        const y = yFor(p.v);
        if (i === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      });
      ctx.strokeStyle = o.color;
      ctx.lineWidth = 1.4;
      ctx.setLineDash([5, 3]);
      ctx.stroke();
      ctx.setLineDash([]);
    });
  }

  // 24h per-deployment aggregates — populated on page load and Refresh button
  // only; the 3s setInterval auto-poll does NOT touch this. renderInflightTable
  // reads from this cache so the table shows the last on-demand snapshot.
  let deployment24hSummary = {};

  async function loadDeployment24hSummary() {
    try {
      const data = await api("/admin/stats/deployments/summary");
      if (data && data.error) {
        console.error("loadDeployment24hSummary backend error:", data.error);
        deployment24hSummary = { __error: data.error };
      } else {
        const map = {};
        (data.deployments || []).forEach((d) => { map[d.deployment_id] = d; });
        deployment24hSummary = map;
        renderStatsSummary();
      }
      loadInflight();
    } catch (err) {
      console.error("loadDeployment24hSummary error:", err);
      deployment24hSummary = { __error: String(err.message || err) };
      loadInflight();
    }
  }

  async function loadInflight() {
    try {
      const [data, vis] = await Promise.all([api("/admin/stats/inflight"), getModelVisibility()]);
      lastInflightData = data;
      lastInflightVis = vis;
      renderInflightTable(data, vis);
      renderStatsSummary();
    } catch (err) {
      console.error("loadInflight error:", err);
    }
  }

  // Deterministic muted hue per instance id — peer badges stay visually
  // trackable across rows without any extra state.
  function peerColor(id) {
    var palette = ["#d97706", "#0f766e", "#7c3aed", "#b91c1c", "#1d4ed8", "#be185d", "#4d7c0f", "#9333ea"];
    var h = 0;
    for (var i = 0; i < id.length; i++) h = (h * 31 + id.charCodeAt(i)) >>> 0;
    return palette[h % palette.length];
  }

  // Instance id → rounded-rect chip, border tinted with the instance's
  // deterministic theme color (same peerColor everywhere: stats, stress,
  // analytics, logs, sidebar — one instance, one color).
  function instanceChip(id, extra) {
    if (!id) return "";
    // Long ids ellipsize at the CSS level; the native title keeps the full
    // id hoverable unless the caller already provides a richer tooltip.
    var attrs = extra || "";
    if (attrs.indexOf("title=") === -1) attrs += ' title="' + esc(id) + '"';
    return '<span class="inst-chip" style="--ib:' + peerColor(id) + '"' + attrs + '>' + esc(id) + "</span>";
  }

  // Peer expansion is collapsed by default (this instance's row then shows
  // the cluster Σ sums). Module-level so it survives both the 3s auto-poll
  // re-renders and standalone toggle re-renders.
  let inflightExpanded = {};
  // deployment ids that currently have peer rows + last fetched payload,
  // consumed by the toggle-all button and ▸/▾ delegation for instant
  // re-render (no refetch).
  let inflightPeerDeps = [];
  let lastInflightData = null;
  let lastInflightVis = null;

  function renderInflightTable(data, visMap) {
    const wrap = document.getElementById("inflight-table-wrap");
    var deployments = data.deployments || [];
    var peers = data.peers || {};
    var selfId = data.self_instance_id || "";
    var peerIds = Object.keys(peers).sort();
    var localDeps = {};
    deployments.forEach(function (d) { localDeps[d.deployment_id] = true; });

    // Deployments known only to peer instances (not configured here) render
    // as a trailing "-" model group.
    var remoteOnlyIds = [];
    var remoteSeen = {};
    peerIds.forEach(function (pid) {
      var fl = (peers[pid] && peers[pid].inflight) || {};
      Object.keys(fl).forEach(function (depId) {
        if (!localDeps[depId] && !remoteSeen[depId]) {
          remoteSeen[depId] = true;
          remoteOnlyIds.push(depId);
        }
      });
    });
    remoteOnlyIds.sort();

    if (!deployments.length && !remoteOnlyIds.length) {
      var emptyMsg = t("stats.inflight.no_inflight");
      if (deployment24hSummary && deployment24hSummary.__error) {
        emptyMsg += ' <span style="color:#c00">' + t("stats.inflight.24h_load_failed", { error: esc(String(deployment24hSummary.__error)) }) + "</span>";
      }
      wrap.innerHTML = "<p>" + emptyMsg + "</p>";
      return;
    }

    var errorBanner = "";
    if (deployment24hSummary && deployment24hSummary.__error) {
      errorBanner = '<p style="color:#c00;margin:0 0 6px">' + t("stats.inflight.24h_load_failed", { error: esc(String(deployment24hSummary.__error)) }) + "</p>";
    }

    // Peer snapshots carry counters only (no per-user detail, by design).
    function peerStat(pid, depId) {
      var p = peers[pid];
      return p && p.inflight && p.inflight[depId];
    }
    function peerIdsFor(depId) {
      return peerIds.filter(function (pid) { return peerStat(pid, depId); });
    }
    function peerBadgeHtml(pid) {
      return instanceChip(pid, ' data-inst="' + esc(pid) + '"');
    }
    function fmtInflightDisplay(s) {
      return {
        reqs: s.in_reqs_max > 0 ? s.in_reqs + " / " + s.in_reqs_max : String(s.in_reqs),
        ctx: s.in_context_max > 0
          ? s.in_context.toLocaleString() + " / " + s.in_context_max.toLocaleString()
          : s.in_context.toLocaleString(),
      };
    }
    // Σ cluster-sum cell: deliberately unlike the configured-capacity
    // "num / max" form so a sum can't be misread as "the cap isn't applied".
    // Denominator = per-instance cap × instance count.
    function fmtSumCell(v, max, nInst, title) {
      var maxSum = max > 0 ? max * nInst : 0;
      return '<span class="sum-cell" title="' + title + '"><span class="sum-sigma">Σ</span>' +
        v.toLocaleString() + (maxSum > 0 ? " / " + maxSum.toLocaleString() : "") + "</span>";
    }
    // All instances (self + peers) summed for one deployment.
    function clusterSums(d, pids) {
      var fc = d.fc_queue, reqs = d.in_reqs, ctx = d.in_context, peerReqs = 0;
      var reqsMax = d.in_reqs_max || 0;
      var allPeersHaveReqsMax = d.in_reqs_max > 0;
      pids.forEach(function (pid) {
        var s = peerStat(pid, d.deployment_id);
        fc += s.fc_queue; reqs += s.in_reqs; ctx += s.in_context; peerReqs += s.in_reqs;
        if (s.in_reqs_max > 0) {
          reqsMax += s.in_reqs_max;
        } else {
          allPeersHaveReqsMax = false;
        }
      });
      return {
        fc: fc,
        reqs: reqs,
        ctx: ctx,
        selfReqs: d.in_reqs,
        peerReqs: peerReqs,
        reqsMax: reqsMax,
        allPeersHaveReqsMax: allPeersHaveReqsMax,
      };
    }
    // Peer row: badge-only leading cell (deployment id is already on the
    // self row above); the 24h columns are cluster-global aggregates and
    // cannot be split per instance.
    function peerRowHtml(pid, depId, grp, modelTd) {
      var s = peerStat(pid, depId);
      var disp = fmtInflightDisplay(s);
      return (
        '<tr class="' + grp + ' peer-row" data-inst="' + esc(pid) + '">' +
        modelTd +
        '<td class="inst-id">' + peerBadgeHtml(pid) + "</td>" +
        "<td class=\"num\">" + s.fc_queue + "</td>" +
        "<td class=\"num\">" + disp.reqs + "</td>" +
        "<td class=\"num\">" + disp.ctx + "</td>" +
        "<td class=\"num\">-</td>" +
        "<td class=\"num\">-</td>" +
        "<td class=\"num\">-</td>" +
        "<td class=\"num\">-</td>" +
        "<td class=\"num\">-</td>" +
        "</tr>"
      );
    }

    var legend = "";
    if (peerIds.length) {
      // Identity chips live in the topbar now — the legend only explains the
      // data semantics: which rows are live vs snapshot.
      legend =
        '<div class="inflight-legend">' +
        t("stats.inflight.legend.self_live") +
        '<span class="legend-sep"></span>' +
        t("stats.inflight.legend.peer_snapshot", { count: peerIds.length }) +
        "</div>";
    }

    // Rows arrive model-sorted from the backend (alphabetical model, then
    // deployment_id), so same-model instances are consecutive. Grouped-table
    // layout (AWS/GCP-console style): the model identity cell uses rowspan
    // to span all of that model's rows, and each deployment id gets its own
    // column — block = model, row = deployment. Zebra alternates by GROUP
    // (the merged cell can't follow per-row striping): one model block
    // shares one shade, adjacent blocks alternate.
    //
    // rowspan counts every row of the group — peer rows only while that
    // deployment is expanded. The ×N marker stays local-deployments-only —
    // peers don't add backend instances, they are other views of the same
    // deployments.
    var localModelCounts = {};
    var groupCounts = {};
    inflightPeerDeps = [];
    deployments.forEach(function (d) {
      localModelCounts[d.model] = (localModelCounts[d.model] || 0) + 1;
      if (peerIdsFor(d.deployment_id).length) inflightPeerDeps.push(d.deployment_id);
      groupCounts[d.model] = (groupCounts[d.model] || 0) + 1 +
        (inflightExpanded[d.deployment_id] ? peerIdsFor(d.deployment_id).length : 0);
    });

    var rows = [];
    var prevModel = null;
    var groupIndex = -1;
    deployments.forEach(function (d) {
      var disp = fmtInflightDisplay(d);

      // FC QUEUE tooltip — show queued key aliases (VIP first).
      var fcQueueHtml = String(d.fc_queue);
      if (d.fc_queue > 0 && d.queued_keys && d.queued_keys.length > 0) {
        var items = d.queued_keys.map(function (k) {
          var vipTag = k.is_vip ? "★ " : "";
          return vipTag + esc(k.key_alias || "?");
        });
        fcQueueHtml = '<span class="cell-tip" data-tip="' + items.join("&#10;").replace(/"/g, "&quot;") + '">' + d.fc_queue + '</span>';
      }

      // IN-MODEL REQS tooltip — show per-key request counts.
      var reqsHtml = disp.reqs;
      if (d.in_reqs > 0 && d.key_stats && d.key_stats.length > 0) {
        var reqItems = d.key_stats.map(function (k) {
          var vipTag = k.is_vip ? "★ " : "";
          return vipTag + esc(k.key_alias || "?") + ": " + k.request_count;
        });
        reqsHtml = '<span class="cell-tip" data-tip="' + reqItems.join("&#10;").replace(/"/g, "&quot;") + '">' + disp.reqs + '</span>';
      }

      var isGroupFirst = d.model !== prevModel;
      prevModel = d.model;
      if (isGroupFirst) groupIndex += 1;
      var grp = groupIndex % 2 === 0 ? "grp-a" : "grp-b";
      var modelTd = isGroupFirst
        ? '<td class="grp-model" rowspan="' + groupCounts[d.model] + '">' +
          renderDeployCell(d.model, null, localModelCounts[d.model],
            visMap ? visibilityBadgeFor(visMap[d.model]) : "") +
          "</td>"
        : "";

      // ▸/▾ toggle in front of the deployment id (only when peers exist).
      var pids = peerIdsFor(d.deployment_id);
      var isOpen = !!inflightExpanded[d.deployment_id] && pids.length > 0;
      var toggle = pids.length
        ? '<span class="peer-toggle" data-dep="' + esc(d.deployment_id) + '" title="' +
          (isOpen ? t("stats.inflight.toggle_collapse")
                  : t("stats.inflight.toggle_expand", { n: pids.length })) +
          '">' + (isOpen ? "▾" : "▸") + "</span>"
        : "";

      // Collapsed: numeric cells show cluster sums (Σ form; denominator =
      // per-instance cap × instance count; hover shows the self/peer
      // breakdown). Expanded: this instance's own value / cap, with peer
      // detail rows below.
      var fcCell = fcQueueHtml, reqsCell = reqsHtml, ctxCell = disp.ctx;
      if (pids.length && !isOpen) {
        var sums = clusterSums(d, pids);
        var n = pids.length + 1;
        fcCell = fmtSumCell(sums.fc, 0, 0, t("stats.inflight.sum_total", { n: n }));
        var reqsMaxTotal = d.inflight_scope === "cluster" && d.in_reqs_configured_max > 0
          ? (sums.allPeersHaveReqsMax ? sums.reqsMax : Math.max(d.in_reqs_configured_max, n))
          : (d.in_reqs_max > 0 ? d.in_reqs_max * n : 0);
        reqsCell = fmtSumCell(sums.reqs, reqsMaxTotal, 1,
          t("stats.inflight.sum_breakdown", { n: n, self: sums.selfReqs, peers: sums.peerReqs }));
        ctxCell = fmtSumCell(sums.ctx, d.in_context_max, n, t("stats.inflight.sum_ctx", { n: n }));
      }

      // 24h aggregates — read from cache populated on page load / Refresh button.
      var s = d.deployment_id ? deployment24hSummary[d.deployment_id] : null;
      function fmtInt(v) { return (v == null) ? "-" : Math.round(v).toLocaleString(); }
      function fmtToken(v) { return (v == null) ? "-" : Math.round(v).toLocaleString(); }
      function fmtTtft(v) { return (v == null) ? "-" : Math.round(v) + "ms"; }

      rows.push(
        "<tr class=\"" + grp + (isGroupFirst ? " grp-start" : "") + " self-row\">" +
        modelTd +
        "<td class=\"inst-id\">" + toggle + esc(d.deployment_id) + "</td>" +
        "<td class=\"num\">" + fcCell + "</td>" +
        "<td class=\"num\">" + reqsCell + "</td>" +
        "<td class=\"num\">" + ctxCell + "</td>" +
        "<td class=\"num\">" + fmtInt(s ? s.total_requests : null) + "</td>" +
        "<td class=\"num\">" + fmtToken(s ? s.avg_input_tokens : null) + "</td>" +
        "<td class=\"num\">" + fmtToken(s ? s.avg_output_tokens : null) + "</td>" +
        "<td class=\"num\">" + fmtTtft(s ? s.avg_ttft_ms : null) + "</td>" +
        "<td class=\"num\">" + fmtPrefixHit(s ? s.prefix_hit_rate : null) + "</td>" +
        "</tr>"
      );
      if (isOpen) {
        pids.forEach(function (pid) {
          rows.push(peerRowHtml(pid, d.deployment_id, grp, ""));
        });
      }
    });

    // Trailing "-" group: deployments this instance doesn't know, seen only
    // through peer snapshots. Header row carries the deployment id; there is
    // no self row, so peer badge rows always render below it.
    if (remoteOnlyIds.length) {
      groupIndex += 1;
      var grpR = groupIndex % 2 === 0 ? "grp-a" : "grp-b";
      var remoteFirst = true;
      remoteOnlyIds.forEach(function (depId) {
        var pidsR = peerIdsFor(depId);
        rows.push(
          '<tr class="' + grpR + (remoteFirst ? " grp-start" : "") + ' self-row">' +
          '<td class="grp-model" rowspan="' + (pidsR.length + 1) + '">' +
          renderDeployCell("-", null, 0) +
          "</td>" +
          '<td class="inst-id">' + esc(depId) +
          ' <span class="remote-only-label">' + t("stats.inflight.remote_only") + "</span></td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "<td class=\"num\">-</td>" +
          "</tr>"
        );
        remoteFirst = false;
        pidsR.forEach(function (pid) {
          rows.push(peerRowHtml(pid, depId, grpR, ""));
        });
      });
    }

    wrap.innerHTML =
      errorBanner +
      legend +
      '<table class="data-table"><thead><tr>' +
      "<th>" + t("stats.inflight.col.model") + "</th><th>" + t("stats.inflight.col.deployment") + "</th><th class=\"num\">" + t("stats.inflight.col.fc_queue") + "</th><th class=\"num\">" + t("stats.inflight.col.in_reqs") + "</th><th class=\"num\">" + t("stats.inflight.col.in_context") + "</th>" +
      "<th class=\"num\">" + t("stats.inflight.col.24h_reqs") + "</th><th class=\"num\">" + t("stats.inflight.col.avg_in") + "</th><th class=\"num\">" + t("stats.inflight.col.avg_out") + "</th><th class=\"num\">" + t("stats.inflight.col.avg_ttft") + "</th><th class=\"num\">" + t("stats.inflight.col.prefix_hit_rate") + "</th>" +
      "</tr></thead><tbody>" +
      rows.join("") +
      "</tbody></table>";

    // Master expand/collapse button: hidden with no peers; label flips to
    // "collapse all" once nothing is left collapsed.
    var btnAll = document.getElementById("btn-toggle-inflight-peers");
    if (btnAll) {
      var anyCollapsed = inflightPeerDeps.some(function (dep) { return !inflightExpanded[dep]; });
      btnAll.style.display = peerIds.length ? "" : "none";
      btnAll.textContent = anyCollapsed ? t("stats.inflight.expand_all") : t("stats.inflight.collapse_all");
    }
  }

  function startInflightPoll() {
    stopInflightPoll();
    inflightTimer = setInterval(() => {
      loadInflight();
      // Only poll stats that are in 1h mode — non-1h ranges are DB-backed and
      // would be needlessly re-queried every 3s otherwise.
      if (rangeState.rate.range === "1h") loadRequestRateStats();
    }, 3000);
  }

  function stopInflightPoll() {
    if (inflightTimer) {
      clearInterval(inflightTimer);
      inflightTimer = null;
    }
  }

  // 2 decimals normally; near-zero traffic ("0.00" with real requests in the
  // window) is meaningless, so fall back to 3 decimals there.
  function fmtRps(v) {
    var s = v.toFixed(2);
    if (s === "0.00" && v > 0) s = v.toFixed(3);
    return s;
  }

  // Chart-card head meta: "Σ requests · avg RPS" for the selected window.
  function rbCardMeta(totalReq, windowSecs) {
    var avg = windowSecs ? t("stats.rate.avg_rps", { v: fmtRps(totalReq / windowSecs) }) : "";
    return '<div class="rb-chart-card__meta">'
      + '<b>' + formatNumber(totalReq) + '</b> ' + esc(t("stats.rate.window_reqs"))
      + (avg ? '<span class="rb-meta-sep"></span>' + esc(avg) : '')
      + '</div>';
  }

  // ── Range controls (Agent Statistics + Request Rate) ─────
  // Each stats chart remembers its own range + custom-window. Only `range=1h`
  // is served from the in-memory tracker; everything else hits the DB and is
  // excluded from the 3-second polling loop.
  const rangeState = {
    agent: { range: "1h", from: null, to: null },
    rate:  { range: "1h", from: null, to: null },
    kvc:   { range: "1h", from: null, to: null },
  };

  function buildStatsUrl(base, target) {
    const s = rangeState[target];
    if (s.range === "custom" && s.from && s.to) {
      return `${base}?range=custom&from=${encodeURIComponent(s.from)}&to=${encodeURIComponent(s.to)}`;
    }
    return `${base}?range=${s.range}`;
  }

  function bindRangeControls() {
    document.querySelectorAll(".range-controls").forEach((controls) => {
      const target = controls.dataset.target;
      controls.querySelectorAll(".btn-range").forEach((btn) => {
        btn.addEventListener("click", () => onRangePick(controls, target, btn.dataset.range));
      });
      const apply = controls.querySelector(".range-apply");
      if (apply) apply.addEventListener("click", () => onRangeApply(controls, target));
    });
  }

  function onRangePick(controls, target, range) {
    const custom = controls.querySelector(".range-custom");
    const note = controls.querySelector(".range-note");
    if (range === "custom") {
      if (!custom) return; // target doesn't support custom range (e.g. stress)
      custom.classList.remove("hidden");
      // Pre-fill inputs with last-1h window if empty (local time, matching datetime-local format).
      const fromInput = controls.querySelector(".range-from");
      const toInput = controls.querySelector(".range-to");
      if (!fromInput.value || !toInput.value) {
        const now = new Date();
        const earlier = new Date(now.getTime() - 60 * 60 * 1000);
        fromInput.value = toLocalDatetimeLocal(earlier);
        toInput.value = toLocalDatetimeLocal(now);
      }
      return;
    }
    if (custom) custom.classList.add("hidden");
    if (note) note.classList.add("hidden");
    controls.querySelectorAll(".btn-range").forEach((b) => {
      b.classList.toggle("active", b.dataset.range === range);
    });
    rangeState[target] = { range, from: null, to: null };
    if (target === "agent") loadAgentStats();
    else if (target === "kvc") loadKvcCalibration();
    else loadRequestRateStats();
  }

  function onRangeApply(controls, target) {
    const fromInput = controls.querySelector(".range-from").value;
    const toInput = controls.querySelector(".range-to").value;
    const note = controls.querySelector(".range-note");
    if (!fromInput || !toInput) {
      if (note) { note.textContent = t("range.pick_both"); note.classList.remove("hidden"); }
      return;
    }
    const fromMs = new Date(fromInput).getTime();
    const toMs = new Date(toInput).getTime();
    if (!(fromMs > 0 && toMs > 0) || toMs <= fromMs) {
      if (note) { note.textContent = t("range.to_after_from"); note.classList.remove("hidden"); }
      return;
    }
    if (note) note.classList.add("hidden");
    rangeState[target] = {
      range: "custom",
      from: new Date(fromMs).toISOString(),
      to: new Date(toMs).toISOString(),
    };
    controls.querySelectorAll(".btn-range").forEach((b) => {
      b.classList.toggle("active", b.dataset.range === "custom");
    });
    if (target === "agent") loadAgentStats();
    else if (target === "kvc") loadKvcCalibration();
    else loadRequestRateStats();
  }

  function toLocalDatetimeLocal(d) {
    const pad = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }

  // Show ~12 evenly-spaced x-axis labels regardless of bucket count; last bucket is always labeled.
  function shouldShowLabel(events, idx) {
    if (idx === events.length - 1) return true;
    const stride = Math.max(1, Math.ceil(events.length / 12));
    return idx % stride === 0;
  }

  // Format a bucket start timestamp for the x-axis. Backend sends UTC ISO 8601;
  // Date() converts it to the viewer's local timezone, which is what they expect.
  // Bucket size picks the granularity: ≤1h = "HH:MM", longer = "MM-DD HH:MM".
  function formatBucketLabel(isoTs, bucketSecs) {
    const d = new Date(isoTs);
    if (isNaN(d.getTime())) return "?";
    const pad = (n) => String(n).padStart(2, "0");
    const hhmm = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
    if (!bucketSecs || bucketSecs <= 3600) return hhmm;
    return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${hhmm}`;
  }

  // ── Request Rate Charts ──────────────────────────────────
  async function loadRequestRateStats() {
    try {
      const [data, vis] = await Promise.all([api(buildStatsUrl("/admin/stats/request_rate", "rate")), getModelVisibility()]);
      renderRequestRateCharts(data.charts || [], data.window, vis);
    } catch (err) {
      console.error("loadRequestRateStats error:", err);
    }
  }

  // ── Stats summary strip (real-time totals above the fold) ──
  // Two data sources, both already fetched for this page:
  //   - lastInflightData (3s poll) → cluster-wide 在途/上下文/流控 totals
  //   - deployment24hSummary cache → 24h request total + token-weighted hit rate
  // Pure client-side aggregation; whichever loader lands last re-renders.
  function inflightClusterTotals() {
    var out = { reqs: 0, ctx: 0, fc: 0, has: false };
    if (!lastInflightData) return out;
    out.has = true;
    (lastInflightData.deployments || []).forEach(function (d) {
      out.reqs += d.in_reqs || 0; out.ctx += d.in_context || 0; out.fc += d.fc_queue || 0;
    });
    var peers = lastInflightData.peers || {};
    Object.keys(peers).forEach(function (pid) {
      var fl = (peers[pid] && peers[pid].inflight) || {};
      Object.keys(fl).forEach(function (depId) {
        var s = fl[depId]; if (!s) return;
        out.reqs += s.in_reqs || 0; out.ctx += s.in_context || 0; out.fc += s.fc_queue || 0;
      });
    });
    return out;
  }

  // Token-weighted cluster prefix hit rate: sum cached_tokens over sum of
  // the same requests' input_tokens (per-deployment sums come pre-filtered
  // to requests that actually reported cache usage).
  function prefixHit24h() {
    var cached = 0, input = 0;
    Object.keys(deployment24hSummary).forEach(function (id) {
      var s = deployment24hSummary[id];
      if (!s) return;
      cached += s.sum_cached_tokens || 0;
      input += s.sum_cache_input_tokens || 0;
    });
    return input > 0 ? (cached / input) * 100 : null;
  }

  function renderStatsSummary() {
    var wrap = document.getElementById("stats-summary-wrap");
    if (!wrap) return;
    var infl = inflightClusterTotals();
    var total24 = 0;
    Object.keys(deployment24hSummary).forEach(function (id) {
      var s = deployment24hSummary[id];
      if (s && s.total_requests) total24 += s.total_requests;
    });
    var hit = prefixHit24h();
    var fmtInt = function (v, has) { return has ? Math.round(v).toLocaleString() : "—"; };
    var cards = [
      {
        key: "inflight", value: fmtInt(infl.reqs, infl.has),
        icon: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M1.5 8h3l2-4 3 8 2-4h3"/></svg>',
      },
      {
        key: "inctx", value: fmtInt(infl.ctx, infl.has),
        icon: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="8" cy="4" rx="5.5" ry="2.2"/><path d="M2.5 4v8c0 1.2 2.5 2.2 5.5 2.2s5.5-1 5.5-2.2V4"/><path d="M2.5 8c0 1.2 2.5 2.2 5.5 2.2s5.5-1 5.5-2.2"/></svg>',
      },
      {
        key: "fc", value: fmtInt(infl.fc, infl.has),
        icon: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M3 2h10M3 14h10M5 2c0 4 6 4 6 6s-6 2-6 6"/></svg>',
      },
      {
        key: "req24", value: Object.keys(deployment24hSummary).some(function (id) { return deployment24hSummary[id] && deployment24hSummary[id].total_requests != null; })
          ? total24.toLocaleString() : "—",
        icon: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M2 14V9M6 14V4M10 14V7M14 14V2"/></svg>',
      },
      {
        key: "hit24", value: hit == null ? "—" : hit.toFixed(1) + "%",
        icon: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M13 2.5v4h-4"/><path d="M13 6.5a5.5 5.5 0 10.5 3"/></svg>',
      },
    ];
    wrap.innerHTML = cards.map(function (c) {
      return '<div class="sm-card">'
        + '<div class="sm-card-top"><span>' + esc(t("stats.summary." + c.key)) + '</span>'
        + '<i class="sm-ic">' + c.icon + '</i></div>'
        + '<div class="sm-value">' + c.value + '</div>'
        + '<div class="sm-foot">' + esc(t("stats.summary." + c.key + "_foot")) + '</div>'
        + '</div>';
    }).join("");
  }

  function renderRequestRateCharts(charts, window, visMap) {
    const wrap = document.getElementById("request-rate-wrap");
    if (!wrap) return;
    setRangeWindowNote("rate", window && window.from, window && window.to);
    renderStatsSummary();
    if (!charts.length) { wrap.innerHTML = "<p>" + t("common.no_records") + "</p>"; return; }

    // Window duration for RPS math — prefer explicit from/to; fall back to
    // bucket length × bucket count (custom windows may end mid-bucket).
    var windowSecs = null;
    if (window && window.from && window.to) {
      var wa = new Date(window.from).getTime(), wb = new Date(window.to).getTime();
      if (!isNaN(wa) && !isNaN(wb) && wb > wa) windowSecs = (wb - wa) / 1000;
    }
    if (!windowSecs && window && window.bucket_secs && charts.length) {
      var ev0 = (charts[0].events || []).length;
      if (ev0) windowSecs = window.bucket_secs * ev0;
    }

    var html = "";
    charts.forEach(function (chart) {
      var events = chart.events || [];
      if (!events.length) return;
      var isTotal = chart.deployment_id === "_total" || chart.model === "ALL";
      var label = isTotal
        ? t("stats.rate.all_models")
        : esc(chart.model) + visibilityBadgeFor(visMap ? visMap[chart.model] : null);
      // Fixed segment order from the backend (alphabetical deployment_id).
      var segmentOrder = chart.deployments || [];

      if (isTotal) {
        // No segments — render a single-color bar chart.
        var counts = events.map(function (e) { return e.count || 0; });
        var maxCount = Math.max(1, ...counts);
        var peak = Math.max(0, ...counts);
        var totalReq = counts.reduce(function (s, v) { return s + v; }, 0);
        var bars = events.map(function (e, idx) {
          var count = counts[idx];
          var pct = (count / maxCount) * 100;
          var showLabel = shouldShowLabel(events, idx);
          var lbl = formatBucketLabel(e.ts, window ? window.bucket_secs : 0);
          var title = lbl + ": " + t("stats.rebalance.req_count", { n: count });
          return '<div class="rb-bar-col" title="' + esc(title) + '">' +
            '<div class="rb-bar-value' + (count === 0 ? " rb-bar-value-zero" : "") + (count === peak && peak > 0 ? " rb-bar-value-peak" : "") + '">' + count + '</div>' +
            '<div class="rb-bar' + (count === peak && peak > 0 ? " rb-bar-peak" : "") + '" style="height:' + Math.max(pct, 1) + '%"></div>' +
            '<div class="rb-bar-label' + (showLabel ? "" : " rb-label-hidden") + '">' + esc(lbl) + '</div>' +
            '</div>';
        }).join("");
        html += '<div class="rb-chart-card rb-chart-card--single">' +
          '<div class="rb-chart-card__head"><div class="rb-chart-card__label">' + label + '</div>' +
          rbCardMeta(totalReq, windowSecs) + '</div>' +
          '<div class="rebalance-chart">' +
          '<div class="rb-y-axis"><span>' + maxCount + '</span><span>' + Math.round(maxCount / 2) + '</span><span>0</span></div>' +
          '<div class="rb-bars">' + bars + '</div>' +
          '</div></div>';
      } else {
        // Per-model stacked bar: each bucket is a column; segments stack from
        // bottom (first in segmentOrder) upward. Bar height is the bucket's
        // total relative to the model's max bucket total — so visually taller
        // = busier bucket. Segment height within a bar = count / bucketTotal.
        var bucketTotals = events.map(function (e) {
          return (e.segments || []).reduce(function (s, seg) { return s + (seg.count || 0); }, 0);
        });
        var maxTotal = Math.max(1, ...bucketTotals);

        var bars = events.map(function (e, idx) {
          var segs = e.segments || [];
          var total = bucketTotals[idx];
          var heightPct = (total / maxTotal) * 100;
          var showLabel = shouldShowLabel(events, idx);
          var lbl = formatBucketLabel(e.ts, window ? window.bucket_secs : 0);

          // Tooltip: bucket label, total, then per-deployment lines in the
          // FIXED segment order (not sorted by count — order matches the
          // colored stack so the user can map a color to its deployment).
          var tipLines = [lbl + " · total " + total];
          segmentOrder.forEach(function (depId) {
            var seg = segs.find(function (s) { return s.deployment_id === depId; });
            var c = seg ? (seg.count || 0) : 0;
            var share = total > 0 ? (c / total * 100) : 0;
            tipLines.push(depId + " — " + c + " (" + share.toFixed(1) + "%)");
          });
          var title = esc(tipLines.join("&#10;"));

          // Stack segments bottom-up: reverse so first in order sits at bottom.
          var stackHtml = segmentOrder.slice().reverse().map(function (depId) {
            var seg = segs.find(function (s) { return s.deployment_id === depId; });
            var c = seg ? (seg.count || 0) : 0;
            var segPct = total > 0 ? (c / total * 100) : 0;
            var color = deploymentColor(segmentOrder.indexOf(depId));
            // 0-count segments still render a 1px sliver so the stack ordering
            // is visually consistent across buckets.
            var segHeight = c === 0 ? "1px" : (segPct + "%");
            return '<div class="rb-bar-seg" style="height:' + segHeight + ';background:' + color + '"></div>';
          }).join("");

          return '<div class="rb-bar-col" title="' + title + '">' +
            '<div class="rb-bar-value' + (total === 0 ? " rb-bar-value-zero" : "") + '">' + total + '</div>' +
            '<div class="rb-bar rb-bar-stacked" style="height:' + Math.max(heightPct, 1) + '%">' + stackHtml + '</div>' +
            '<div class="rb-bar-label' + (showLabel ? "" : " rb-label-hidden") + '">' + esc(lbl) + '</div>' +
            '</div>';
        }).join("");

        html += '<div class="rb-chart-card rb-chart-card--stacked">' +
          '<div class="rb-chart-card__head"><div class="rb-chart-card__label">' + label + '</div>' +
          rbCardMeta(bucketTotals.reduce(function (s, v) { return s + v; }, 0), windowSecs) + '</div>' +
          '<div class="rebalance-chart">' +
          '<div class="rb-y-axis"><span>' + maxTotal + '</span><span>' + Math.round(maxTotal / 2) + '</span><span>0</span></div>' +
          '<div class="rb-bars">' + bars + '</div>' +
          '</div>' +
          '<div class="rb-legend">' +
            segmentOrder.map(function (depId) {
              return '<span class="rb-legend-item">' +
                '<span class="rb-legend-swatch" style="background:' + deploymentColor(segmentOrder.indexOf(depId)) + '"></span>' +
                esc(depId) +
              '</span>';
            }).join("") +
          '</div>' +
          '</div>';
      }
    });

    wrap.innerHTML = html || ("<p>" + t("common.no_records") + "</p>");
  }

  // ── KVC Scheduler Stats (global counters, lifetime cumulative) ──
  async function loadKvcStats() {
    try {
      const data = await api("/admin/stats/kvc-scheduler");
      renderKvcStats(data || {});
    } catch (err) {
      console.error("loadKvcStats error:", err);
    }
  }

  function renderKvcStats(data) {
    const wrap = document.getElementById("kvc-stats-wrap");
    if (!wrap) return;
    const total = Number(data.total || 0);
    const affinity = Number(data.affinity || 0);
    const cold = Number(data.cold || 0);
    const lowest = Number(data.lowest_load || 0);
    const rebalance = Number(data.rebalance || 0);
    if (!total) {
      wrap.innerHTML = '<p class="muted">' + t("debug.kvc_stats.no_data") + '</p>';
      return;
    }
    const fallback = cold + lowest;
    const cell = (label, val, cls) =>
      '<div class="kcs-cell' + (cls ? " " + cls : "") + '">' +
        '<div class="kcs-value">' + val.toLocaleString() + '</div>' +
        '<div class="kcs-label">' + esc(label) + '</div>' +
      '</div>';
    wrap.innerHTML =
      '<div class="kcs-grid">' +
        cell(t("debug.kvc_stats.total"), total) +
        cell(t("debug.kvc_stats.fallback"), fallback, "kcs-warn") +
        cell(t("debug.kvc_stats.rebalance"), rebalance, "kcs-warn") +
      '</div>' +
      '<p class="kcs-breakdown">' + t("debug.kvc_stats.breakdown", {
        affinity: affinity.toLocaleString(),
        cold: cold.toLocaleString(),
        lowest: lowest.toLocaleString(),
        fallback: fallback.toLocaleString(),
      }) + '</p>';
  }

  // ── KVC Index (trie memory snapshot, debug pane) ─────────────────
  async function loadKvcIndex() {
    const wrap = document.getElementById("kvc-index-wrap");
    if (!wrap) return; // pane not rendered
    try {
      const data = await api("/admin/stats/kvc-index");
      renderKvcIndex(data || {});
    } catch (err) {
      console.error("loadKvcIndex error:", err);
      wrap.innerHTML = '<p class="muted">' + esc(String(err.message || err)) + "</p>";
    }
  }

  function renderKvcIndex(data) {
    const wrap = document.getElementById("kvc-index-wrap");
    if (!wrap) return;
    if (!data.enabled) {
      wrap.innerHTML = '<p class="muted">' + t("debug.kvc_index.disabled") + "</p>";
      return;
    }
    const blocks = Number(data.blocks || 0);
    const maxBlocks = Number(data.max_blocks || 0);
    const nodes = Number(data.nodes || 0);
    const shells = Number(data.shells || 0);
    const models = Array.isArray(data.models) ? data.models : [];
    const fillPct = maxBlocks > 0 ? Math.min(100, (blocks / maxBlocks) * 100) : 0;
    const fillCls = fillPct >= 90 ? " danger" : fillPct >= 70 ? " warn" : "";
    const shellPct = nodes > 0 ? (shells / nodes) * 100 : 0;
    const sub = (html) => '<div class="kcs-label" style="margin-top:2px">' + html + "</div>";

    const fillCard =
      '<div class="kcs-cell">' +
        '<div class="kcs-value">' + fillPct.toFixed(1) + "%</div>" +
        '<div class="kcs-label">' + esc(t("debug.kvc_index.fill")) + "</div>" +
        '<div class="progress-bar" style="margin-top:8px">' +
          '<div class="progress-fill' + fillCls + '" style="width:' + fillPct.toFixed(1) + '%"></div>' +
        "</div>" +
        sub(t("debug.kvc_index.fill_sub", {
          blocks: blocks.toLocaleString(),
          max: maxBlocks.toLocaleString(),
        })) +
      "</div>";

    const since = data.sweep_ever_ran
      ? fmtSweepAge(Number(data.sweep_since_last_ms || 0))
      : t("debug.kvc_index.sweep_never");
    const ttl = data.ttl_secs != null ? data.ttl_secs + " s" : "–";
    const metaLine =
      '<p class="kcs-breakdown">' + esc(t("debug.kvc_index.meta", {
        bs: Number(data.block_size || 0).toLocaleString(),
        ttl: ttl,
        tpending: Number(data.ttl_pending || 0).toLocaleString(),
        shells: shells.toLocaleString(),
        pct: shellPct.toFixed(1) + "%",
        runs: Number(data.sweep_attempts || 0).toLocaleString(),
        since: since,
        spending: data.sweep_pending ? t("common.yes") : t("common.no"),
      })) + "</p>";

    let modelsHtml = "";
    if (models.length) {
      const rows = models.map(function (m) {
        const b = Number(m.blocks || 0);
        const share = blocks > 0 ? ((b / blocks) * 100).toFixed(1) + "%" : "–";
        return "<tr><td>" + esc(String(m.model || "")) + "</td><td>" +
          b.toLocaleString() + "</td><td>" + share + "</td></tr>";
      }).join("");
      modelsHtml =
        '<div class="section-header" style="margin-top:1.5rem">' +
          '<h3 data-i18n="debug.kvc_index.models_title">' + esc(t("debug.kvc_index.models_title")) + "</h3>" +
        "</div>" +
        '<table class="data-table"><thead><tr>' +
          "<th>" + esc(t("debug.kvc_index.model_col")) + "</th>" +
          "<th>" + esc(t("debug.kvc_index.blocks_col")) + "</th>" +
          "<th>" + esc(t("debug.kvc_index.share_col")) + "</th>" +
        "</tr></thead><tbody>" + rows + "</tbody></table>";
    }

    const emptyNote = blocks === 0
      ? '<p class="muted" style="margin-top:8px">' + esc(t("debug.kvc_index.no_data")) + "</p>"
      : "";

    wrap.innerHTML =
      '<div class="kcs-grid">' + fillCard + "</div>" +
      metaLine + emptyNote + modelsHtml;
  }

  function fmtSweepAge(ms) {
    if (ms < 1000) return ms + " ms";
    const s = ms / 1000;
    if (s < 90) return Math.round(s) + " s";
    if (s < 5400) return (s / 60).toFixed(1) + " min";
    return (s / 3600).toFixed(1) + " h";
  }

  // ── Rollback Stats (debug pane) ─────────────────────────────
  async function loadRollbackStats() {
    try {
      const data = await api("/admin/stats/rollback");
      renderRollbackStats(data || {});
    } catch (err) {
      console.error("loadRollbackStats error:", err);
    }
  }

  function renderRollbackStats(data) {
    const wrap = document.getElementById("rollback-stats-wrap");
    if (!wrap) return;
    // Chain vocabulary (rollback-design.md §6.1). All counters are
    // process-lifetime; pools the chain never ran on count nothing.
    const n = (k) => Number(data[k] || 0);
    const triggers = n("triggers");
    const s1Sel = n("s1_selected"), s1NoCand = n("s1_no_candidate");
    const s1Ok = n("s1_success"), s1Err = n("s1_error"), s1Guard = n("s1_guard_error");
    const s2Sel = n("s2_selected"), s2Unset = n("s2_unset"), s2Perm = n("s2_permission_denied"), s2NoT = n("s2_no_target"), s2Gate = n("s2_gate_skipped");
    const s2Ok = n("s2_success"), s2Err = n("s2_error"), s2Guard = n("s2_guard_error");
    // 取消终态（客户端断开 drop 链 future，Drop 兜底计数）——不变式③的
    // 第四个终态桶（2026-12-01）。
    const s1Canc = n("s1_cancelled"), s2Canc = n("s2_cancelled");
    const p400 = n("passthrough_400"), direct = n("affinity_direct");
    // 链外 400 透传：inert 池（链未武装）上的直拒——不计入未救回分类
    // （那是链失败的拆分），单列一行（review 2026-12-01）。
    const p400Inert = n("passthrough_400_inert");
    const models = data.models || {};

    const cell = (label, val, cls) =>
      '<div class="kcs-cell' + (cls ? " " + cls : "") + '">' +
        '<div class="kcs-value">' + val + '</div>' +
        '<div class="kcs-label">' + esc(label) + '</div>' +
      '</div>';

    // ── 全局概览:触发/成功/失败 大数字 + 明细两跳 + 页脚自检 ──
    const chainOk = s1Ok + s2Ok;
    const chainFail = triggers - chainOk;
    const ctxFail = p400; // 上下文模式命中 → 400（请求超出模型上下文限制）
    const otherFail = Math.max(0, chainFail - ctxFail); // 其余:超时/连接/5xx/非上下文4xx
    const s2Entered = s2Sel + s2Unset + s2Perm + s2NoT + s2Gate;
    const inv1ok = triggers === s1Sel + s1NoCand;
    const inv2ok = s1Err + s1NoCand === s2Entered;

    let html = '<div class="kcs-grid">' +
      cell(t("debug.rollback.triggers"), triggers.toLocaleString()) +
      cell(t("debug.rollback.chain_ok"), chainOk.toLocaleString(), "kcs-highlight") +
      cell(t("debug.rollback.chain_fail"), chainFail.toLocaleString(), "kcs-dim") +
      cell(t("debug.rollback.flowctl_total"), s1Guard.toLocaleString(), "kcs-dim") +
    '</div>';

    html += '<div class="rb-tree-section">' + t("debug.rollback.card_title") + '</div>';
    html += '<div class="rb-tree rb-chain-card">';
    // stage1 row
    html += '<div class="rb-chain-row">' +
      '<span class="rb-chain-label">' + esc(t("debug.rollback.s1_label")) + '</span>' +
      '<span class="rb-chain-vals">' +
        '<span class="rb-chain-ok">' + esc(t("debug.rollback.rescued", { n: s1Ok.toLocaleString() })) + '</span>' +
        (s1Err > 0 ? ' · <span class="rb-chain-fail">' + esc(t("debug.rollback.retry_failed", { n: s1Err.toLocaleString() })) + '</span>' : '') +
        (s1Guard > 0 ? ' · <span class="rb-chain-fail">' + esc(t("debug.rollback.flowctl_blocked", { n: s1Guard.toLocaleString() })) + '</span>' : '') +
        (s1NoCand > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.no_peer", { n: s1NoCand.toLocaleString() })) + '</span>' : '') +
        (s1Canc > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.cancelled", { n: s1Canc.toLocaleString() })) + '</span>' : '') +
      '</span>' +
    '</div>';
    // stage2 row
    html += '<div class="rb-chain-row">' +
      '<span class="rb-chain-label">' + esc(t("debug.rollback.s2_label")) + '</span>' +
      '<span class="rb-chain-vals">' +
        '<span class="rb-chain-ok">' + esc(t("debug.rollback.rescued", { n: s2Ok.toLocaleString() })) + '</span>' +
        (s2Err > 0 ? ' · <span class="rb-chain-fail">' + esc(t("debug.rollback.retry_failed", { n: s2Err.toLocaleString() })) + '</span>' : '') +
        (s2Guard > 0 ? ' · <span class="rb-chain-fail">' + esc(t("debug.rollback.flowctl_blocked", { n: s2Guard.toLocaleString() })) + '</span>' : '') +
        (s2Unset > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.target_unset", { n: s2Unset.toLocaleString() })) + '</span>' : '') +
        (s2Perm > 0 ? ' · <span class="rb-chain-fail">' + esc(t("debug.rollback.perm_denied", { n: s2Perm.toLocaleString() })) + '</span>' : '') +
        (s2NoT > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.target_empty", { n: s2NoT.toLocaleString() })) + '</span>' : '') +
        (s2Gate > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.gate_skipped", { n: s2Gate.toLocaleString() })) + '</span>' : '') +
        (s2Canc > 0 ? ' · <span class="rb-chain-skip">' + esc(t("debug.rollback.cancelled", { n: s2Canc.toLocaleString() })) + '</span>' : '') +
      '</span>' +
    '</div>';
    // failure breakdown row (only when there are failures) — now a true
    // partition of CHAIN failures: ctxFail = passthrough_400 (chain-only
    // counter), otherFail = the rest.
    if (chainFail > 0) {
      html += '<div class="rb-chain-row">' +
        '<span class="rb-chain-label">' + esc(t("debug.rollback.fail_label")) + '</span>' +
        '<span class="rb-chain-vals">' +
          (ctxFail > 0 ? '<span class="rb-chain-fail">' + esc(t("debug.rollback.ctx_exceeded", { n: ctxFail.toLocaleString() })) + '</span>' : '') +
          (ctxFail > 0 && otherFail > 0 ? ' · ' : '') +
          (otherFail > 0 ? '<span class="rb-chain-fail">' + esc(t("debug.rollback.upstream_error", { n: otherFail.toLocaleString() })) + '</span>' : '') +
        '</span>' +
      '</div>';
    }
    // 链外直拒 400 透传（inert 池，不经链）——单列，避免被读成链失败的一部分
    if (p400Inert > 0) {
      html += '<div class="rb-chain-row">' +
        '<span class="rb-chain-label">' + esc(t("debug.rollback.inert_label")) + '</span>' +
        '<span class="rb-chain-vals">' +
          '<span class="rb-chain-skip">' + esc(t("debug.rollback.inert_passthrough", { n: p400Inert.toLocaleString() })) + '</span>' +
        '</span>' +
      '</div>';
    }
    html += '</div>';

    // 页脚自检(数字可信标记,不是业务指标)
    html += '<p class="kcs-breakdown">' + (inv1ok ? "✓" : "✗") + " " + t("debug.rollback.inv1") + '</p>';
    html += '<p class="kcs-breakdown">' + (inv2ok ? "✓" : "✗") + " " + t("debug.rollback.inv2") + '</p>';

    // ── per-model 树:模型为节点,事件为子行,错误码/部署边嵌套(同原机制) ──
    html += '<div class="rb-tree-section">' + t("debug.rollback.decision_tree") + '</div>';
    html += '<div class="rb-tree">';
    // Grouped event structure: 4 stages (入口 → 同模型 → 跨模型 → 结果).
    // Group headers are always visible (NOT collapsible); individual events
    // are collapsible (click to expand error codes + deploy edges).
    const EVENT_GROUPS = [
      { key: "entry",   events: ["trigger"] },
      { key: "same",    events: ["s1_no_candidate", "s1_selected", "s1_success", "s1_error", "s1_guard_error", "s1_cancelled"] },
      { key: "cross",   events: ["s2_unset", "s2_permission_denied", "s2_no_target", "s2_gate_skipped", "s2_selected", "s2_success", "s2_error", "s2_guard_error", "s2_cancelled"] },
      { key: "outcome", events: ["passthrough_400", "passthrough_400_inert", "affinity_direct"] },
    ];
    const groupLabel = (g) => t("debug.rb.group." + g);
    const eventLabel = (ev) => t("debug.rb.event." + ev);
    const modelEntries = Object.entries(models)
      .map(([m, st]) => {
        const events = st.events || {};
        const total = Number(events.trigger || 0);
        const ok = Number(events.s1_success || 0) + Number(events.s2_success || 0);
        const guard = Number(events.s1_guard_error || 0) + Number(events.s2_guard_error || 0);
        const fail = total - ok;
        const cross = Number(events.s2_selected || 0);
        // 链外直拒事件（inert 池的 400 透传）——没有 trigger/救回，但必须在
        // 树里可见：模型节点过滤原只看链事件，链外-only 模型被整个滤掉
        // （全局卡片有数、决策分解找不到——2026-12-01 修正）。
        const inert = Number(events.passthrough_400_inert || 0);
        return { m, st, total, ok, guard, fail, cross, inert, avg: st.avg_retry_ms };
      })
      .filter(e => e.total > 0 || e.ok > 0 || e.inert > 0)
      .sort((a, b) => b.total - a.total);
    if (modelEntries.length) {
      for (const e of modelEntries) {
        const events = e.st.events || {};
        let headSuffix = "";
        if (e.avg != null) {
          headSuffix += ' <span class="rb-tree-avg">' + esc(t("debug.rollback.avg_ms", { ms: e.avg })) + '</span>';
        }
        if (e.cross > 0) {
          headSuffix += ' <span class="rb-tree-avg">' + esc(t("debug.rollback.cross_tag", { n: e.cross })) + '</span>';
        }
        if (e.inert > 0) {
          headSuffix += ' <span class="rb-tree-avg">' + esc(t("debug.rollback.inert_tag", { n: e.inert })) + '</span>';
        }
        html += '<div class="rb-tree-node">' +
          '<div class="rb-tree-head" onclick="this.parentElement.classList.toggle(\'rb-open\')">' +
            '<span class="rb-tree-arrow">' + (e.total > 0 ? '▸' : '·') + '</span>' +
            '<span class="rb-tree-label">' + esc(e.m) + headSuffix + '</span>' +
            '<span class="rb-tree-count">' + esc(t("debug.rollback.model_summary", {
              n: e.total.toLocaleString(), ok: e.ok.toLocaleString(),
              fail: e.fail.toLocaleString(), guard: e.guard.toLocaleString(),
            })) + '</span>' +
          '</div><div class="rb-tree-children">';
        // Grouped events: group header (not collapsible) → collapsible event rows
        for (const grp of EVENT_GROUPS) {
          // Check if any event in this group has data
          const grpEvents = grp.events.filter(ev => Number(events[ev] || 0) > 0);
          if (grpEvents.length === 0) continue;
          // Group header (always visible)
          html += '<div class="rb-tree-group-label">' + esc(groupLabel(grp.key)) + '</div>';
          // Event rows (collapsible — click to expand codes/edges)
          for (const ev of grp.events) {
          const v = Number(events[ev] || 0);
          if (v <= 0) continue;
          html += '<div class="rb-tree-child rb-tree-evt">' +
            '<span class="rb-tree-arrow">' + '▸' + '</span>' +
            '<span class="rb-tree-model">' + esc(eventLabel(ev)) + '</span>' +
            '<span class="rb-tree-val">' + v.toLocaleString() + '</span>' +
          '</div><div class="rb-tree-evt-children">';
          const prefix = ev + ':';
          const parseDeploys = () => Object.entries(e.st.deploys || {})
            .filter(([k, dv]) => k.startsWith(prefix) && dv > 0)
            .map(([k, dv]) => {
              const rest = k.slice(prefix.length);
              const bar = rest.indexOf('|');
              return bar < 0 ? [rest, '', dv] : [rest.slice(0, bar), rest.slice(bar + 1), dv];
            });
          const edgeRows = parseDeploys();
          const codes = Object.entries(e.st.error_codes || {})
            .filter(([k, cv]) => k.startsWith(prefix) && cv > 0)
            .map(([k, cv]) => [k.slice(prefix.length), cv])
            .sort((a, b) => b[1] - a[1]);
          const renderedCodes = new Set(codes.map(([c]) => c));
          for (const [code, cv] of codes) {
            html += '<div class="rb-tree-child rb-tree-sub">' +
              '<span class="rb-tree-model">' + esc(code) + '</span>' +
              '<span class="rb-tree-val">' + cv + '</span>' +
            '</div>';
            const nested = edgeRows.filter(([c]) => c === code).sort((a, b) => b[2] - a[2]);
            for (const [, edge, dv] of nested) {
              html += '<div class="rb-tree-child rb-tree-sub rb-tree-edge">' +
                '<span class="rb-tree-model mono">' + esc(edge) + '</span>' +
                '<span class="rb-tree-val">' + dv + '</span>' +
              '</div>';
            }
          }
          const topEdges = edgeRows.filter(([c]) => !renderedCodes.has(c)).sort((a, b) => b[2] - a[2]);
          for (const [, edge, dv] of topEdges) {
            html += '<div class="rb-tree-child rb-tree-sub">' +
              '<span class="rb-tree-model mono rb-tree-deploy">' + esc(edge) + '</span>' +
              '<span class="rb-tree-val">' + dv + '</span>' +
            '</div>';
          }
          // Close event children
          html += '</div>';
          }
        }
        html += '</div></div>';
      }
    } else {
      html += '<div class="rb-tree-child rb-tree-sub"><span class="rb-tree-model" style="color:var(--text3)">no per-model data</span></div>';
    }
    html += '</div>';

    // ── Pool States:三能力标签(design §6.2)。树头 = 模型 + 三标签,
    // 展开 = 实例字段行(字段名:值 同构追加,含模型级 rollback_target
    // ——同池各行同值);不可用原因走 tooltip(§7 场景清单)。运行数字
    // 由上面的运行时统计区承载,本面板不混排。 ──
    const pools = data.pools || [];
    if (pools.length) {
      const fmtCtx = (v) => v == null ? null
        : (v >= 1000000 && v % 1000000 === 0) ? (v / 1000000) + "M"
        : v >= 1000 ? Math.round(v / 1000) + "K"
        : String(v);
      const s1Text = (p) => p.stage1 && p.stage1.ok ? t("debug.rb.stage1_ok")
        : t("debug.rb.stage1_single");
      // Label states (design §6.2, stage1 B-extension): ✓ full (declared
      // ≥2) / ◐ undeclared-fallback (multi-instance, ≤1 declared — one
      // plain-ordered undeclared retry) / ⚠ cross-only (single-instance
      // pool, target named inline) / ✗ single. "Undeclared" alone is no
      // longer a ✗ — the fallback covers it.
      const ctxText = (p) => {
        if (!p.context) return { label: "—", tip: "" };
        const c = p.context;
        const rescue = c.pool_rescue || (c.ok ? "full" : "none");
        if (rescue === "full") return { label: t("debug.rb.ctx_ok"), tip: t("debug.rb.ctx_tip_ok") };
        if (rescue === "fallback") return { label: t("debug.rb.ctx_fallback"), tip: t("debug.rb.ctx_tip_fallback") };
        if (c.cross_ok) {
          const target = targetsText(p);
          return {
            label: t("debug.rb.ctx_cross", { target }),
            tip: t("debug.rb.ctx_tip_cross", { target }) + "\n" + targetsTip(p),
          };
        }
        return { label: t("debug.rb.ctx_single"), tip: t("debug.rb.ctx_tip_single") };
      };
      // Tiered target display: ≤2 → all inline; >2 → first 2 + "+N"
      // (tree head stays compact; tooltip carries the full list).
      const targetsText = (p) => {
        const list = p.rollback_targets || (p.rollback_target ? [p.rollback_target] : []);
        if (list.length === 0) return "?";
        if (list.length <= 2) return list.join("|");
        return list.slice(0, 2).join("|") + " +" + (list.length - 2);
      };
      // Tooltip: full list with index numbers (one per line).
      const targetsTip = (p) => {
        const list = p.rollback_targets || (p.rollback_target ? [p.rollback_target] : []);
        if (list.length === 0) return t("debug.rb.ctx_tip_none");
        return t("debug.rb.targets_tip", { n: list.length }) + "\n" +
          list.map((t, i) => (i + 1) + ". " + t).join("\n");
      };
      const s2Text = (p) => {
        if (!p.stage2) return "stage2 —";
        const target = targetsText(p);
        if (p.stage2.ok) {
          return p.stage2.plain
            ? t("debug.rb.s2_plain", { target })
            : t("debug.rb.s2_ok", { target });
        }
        switch (p.stage2.reason) {
          case "unset": return t("debug.rb.s2_unset");
          case "no_instances": return t("debug.rb.s2_noinst");
          case "gone": return t("debug.rb.s2_gone");
          case "no_db": return t("debug.rb.s2_nodb");
          default: return "stage2 ✗";
        }
      };
      html += '<div class="rb-tree-section">' + t("debug.rollback.pools_title") + '</div>';
      html += '<div class="rb-tree">';
      for (const p of pools) {
        const ctx = ctxText(p);
        const deps = p.deployments || [];
        const targetsList = p.rollback_targets || (p.rollback_target ? [p.rollback_target] : []);
        const target = targetsList.length ? targetsList.join(", ") : null;
        const cls = (p.stage1 && p.stage1.ok) ? "rb-state-on" : "rb-state-dim";
        html += '<div class="rb-tree-node">' +
          '<div class="rb-tree-head" onclick="this.parentElement.classList.toggle(\'rb-open\')">' +
            '<span class="rb-tree-arrow">' + (deps.length ? '▸' : '·') + '</span>' +
            '<span class="rb-tree-label">' + esc(p.model) +
              ' <span class="rb-state ' + cls + '">' + esc(s1Text(p)) + '</span>' +
              ' <span class="rb-state ' + (p.context && (p.context.pool_rescue === "full" || p.context.pool_rescue === "fallback") ? 'rb-state-on' : 'rb-state-dim') + '" title="' + esc(ctx.label) + ' — ' + esc(ctx.tip) + '">' + esc(ctx.label) + '</span>' +
              ' <span class="rb-state ' + (p.stage2 && p.stage2.ok ? 'rb-state-on' : 'rb-state-dim') + '">' + esc(s2Text(p)) + '</span></span>' +
          '</div><div class="rb-tree-children">';
        for (const d of deps) {
          const val = fmtCtx(d.max_context_tokens);
          // 字段名:值 —— 维测形态;rollback_target 为模型级单值(U12),
          // 同池各行同值,未配显示 —
          html += '<div class="rb-tree-child">' +
            '<span class="rb-tree-model mono">' + esc(d.deployment_id || "-") +
              (d.enabled === false ? ' <span class="badge badge-blocked">' + esc(t("debug.rollback.disabled")) + '</span>' : '') + '</span>' +
            '<span class="rb-tree-val">' +
              (val != null
                ? '<span class="rb-field-name">max_context_tokens</span> ' + esc(val)
                : '<span class="muted">max_context_tokens —</span>') +
              (target != null
                ? ' · <span class="rb-field-name">rollback_targets</span> ' + esc(target)
                : ' · <span class="rb-field-name">rollback_targets</span> <span class="muted">—</span>') +
            '</span>' +
          '</div>';
        }
        html += '</div></div>';
      }
      html += '</div>';
    }

    wrap.innerHTML = html;

    // Delegated click handler for collapsible event rows in the decision tree.
    // Each .rb-tree-evt row toggles its sibling .rb-tree-evt-children.
    if (typeof wrap.querySelectorAll === 'function') {
      wrap.querySelectorAll('.rb-tree-evt').forEach((el) => {
        el.addEventListener('click', () => {
          el.classList.toggle('rb-evt-open');
          const children = el.nextElementSibling;
          if (children && children.classList.contains('rb-tree-evt-children')) {
            children.classList.toggle('rb-evt-children-open');
          }
        });
      });
    }

  }

  // 维测④的后端调用:POST /admin/stats/rollback/self-test(零副作用)。
  window._rbSelfTest = async () => {
    const body = document.getElementById("rb-st-body");
    const statusEl = document.getElementById("rb-st-status");
    const out = document.getElementById("rb-st-result");
    if (!body || !out) return;
    try {
      const d = await api("/admin/stats/rollback/self-test", {
        method: "POST", skipConfirm: true,
        body: JSON.stringify({ status: Number(statusEl.value) || 400, body: body.value }),
      });
      if (d.matched) {
        out.innerHTML = '<span style="color:var(--primary)">✓ ' + esc(t("debug.rollback.selftest_matched", {
          req: d.requested_tokens == null ? "?" : d.requested_tokens,
          max: d.max_tokens == null ? "?" : d.max_tokens,
        })) + '</span>';
      } else {
        out.innerHTML = '<span style="color:var(--danger)">✗ ' + esc(t("debug.rollback.selftest_unmatched")) + '</span>';
      }
      out.title = t("debug.rollback.selftest_code_title", { code: d.code || "-" });
    } catch (err) {
      out.textContent = err.message;
    }
  };

  // ── KVC Hit Calibration (predicted trie hit vs actual cached_tokens) ──
  // Loads every block on the KVC AWARE pane. Called on pane entry and
  // on language re-render while the pane is visible; nothing is polled.
  function loadKvcAwarePane() {
    loadKvcStats();
    loadKvcIndex();
    loadRebalanceMoves();
    loadKvcCalibration();
    loadKvcDfx();
  }

  async function loadKvcCalibration() {
    const wrap = document.getElementById("kvc-calib-wrap");
    if (!wrap) return; // pane not rendered
    wrap.innerHTML = '<p class="loading">' + t("common.loading") + '</p>';
    try {
      const data = await api(buildStatsUrl("/admin/stats/kvc-calibration", "kvc"));
      renderKvcCalibration(data || {});
    } catch (err) {
      console.error("loadKvcCalibration error:", err);
    }
  }

  function renderKvcCalibration(data) {
    const wrap = document.getElementById("kvc-calib-wrap");
    if (!wrap) return;
    const summary = data.summary || {};
    const n = Number(summary.n || 0);
    setRangeWindowNote("kvc", data.window && data.window.from, data.window && data.window.to);
    if (!n) {
      wrap.innerHTML = '<p class="muted">' + t("debug.calib.no_data") + '</p>';
      return;
    }

    const predRatio = Number(summary.avg_pred_ratio || 0);
    const actualRatio = Number(summary.avg_actual_ratio || 0);
    const delta = actualRatio - predRatio;
    const overN = Number(summary.over_n || 0);
    const underN = Number(summary.under_n || 0);
    const diagN = Number(summary.diag_n || 0);
    const excluded = Number(data.excluded || 0);
    const pct = (x) => (x * 100).toFixed(1) + "%";

    const card = (label, value, hint, cls) =>
      '<div class="agent-summary-card">' +
        '<div class="agent-summary-label">' + esc(label) + '</div>' +
        '<div class="agent-summary-value' + (cls ? " " + cls : "") + '">' + value + '</div>' +
        (hint ? '<div class="calib-card-hint">' + hint + '</div>' : '') +
      '</div>';
    const deltaPt = (delta >= 0 ? "+" : "") + (delta * 100).toFixed(1) + "pt";
    const deltaCls = Math.abs(delta) <= 0.10 ? "calib-ok" : "calib-warn";
    const summaryHtml =
      '<div class="agent-summary">' +
        card(t("debug.calib.requests"), n.toLocaleString(),
             excluded ? t("debug.calib.excluded_hint", { n: excluded.toLocaleString() }) : "") +
        card(t("debug.calib.pred_avg"), pct(predRatio)) +
        card(t("debug.calib.actual_avg"), pct(actualRatio)) +
        card(t("debug.calib.delta"), deltaPt, null, deltaCls) +
        card(t("debug.calib.in_band"), pct(diagN / n)) +
        card(t("debug.calib.over_under"), pct(overN / n) + " / " + pct(underN / n)) +
      '</div>';

    // Joint grid → heatmap. x = pred_bin, y = actual_bin (top = high actual).
    const grid = data.grid || [];
    const cellN = new Map(); // key: actual_bin*10 + pred_bin
    let maxN = 0;
    const predMarg = new Array(10).fill(0);
    const actualMarg = new Array(10).fill(0);
    grid.forEach((c) => {
      const cnt = Number(c.n || 0);
      if (!cnt) return;
      const pb = Math.min(9, Math.max(0, Number(c.pred_bin)));
      const ab = Math.min(9, Math.max(0, Number(c.actual_bin)));
      cellN.set(ab * 10 + pb, (cellN.get(ab * 10 + pb) || 0) + cnt);
      predMarg[pb] += cnt;
      actualMarg[ab] += cnt;
      if (cnt > maxN) maxN = cnt;
    });

    const binLabel = (b) => (b < 9 ? b * 10 + "–" + (b * 10 + 10) + "%" : "90%+");
    const heatCells = [];
    for (let ab = 9; ab >= 0; ab--) {
      const yLabel = '<div class="calib-ylabel">' + ab * 10 + "%" + '</div>';
      const rowCells = [];
      for (let pb = 0; pb < 10; pb++) {
        const cnt = cellN.get(ab * 10 + pb) || 0;
        let style = "";
        let cls = "calib-cell";
        if (cnt > 0) {
          const alpha = 0.08 + 0.92 * (Math.log(1 + cnt) / Math.log(1 + maxN));
          style = ' style="background:rgba(56,132,255,' + alpha.toFixed(3) + ')"';
        }
        if (ab === pb) cls += " calib-diag";
        rowCells.push('<div class="' + cls + '"' + style +
          ' title="pred ' + binLabel(pb) + ' × actual ' + binLabel(ab) + ': ' +
          cnt.toLocaleString() + '"></div>');
      }
      heatCells.push(yLabel + rowCells.join(""));
    }
    heatCells.push('<div class="calib-corner"></div>');
    for (let pb = 0; pb < 10; pb++) {
      heatCells.push('<div class="calib-xlabel">' + pb * 10 + (pb === 9 ? "%+" : "%") + '</div>');
    }
    const heatHtml =
      '<div class="section-header" style="margin-top:1.5rem"><h3 data-i18n="debug.calib.heat_title">' +
      esc(t("debug.calib.heat_title")) + '</h3></div>' +
      '<p class="calib-hint">' + esc(t("debug.calib.heat_hint")) + '</p>' +
      '<div class="calib-heat">' + heatCells.join("") + '</div>' +
      '<div class="calib-axis-note"><span>' + esc(t("debug.calib.y_axis")) +
      ' ↑</span><span>' + esc(t("debug.calib.x_axis")) + ' →</span></div>';

    // Marginals → paired histogram (share of requests per 10% bin).
    const maxMarg = Math.max(1, ...predMarg, ...actualMarg);
    const histPairs = predMarg.map((p, i) => {
      const a = actualMarg[i];
      const pPct = (p / maxMarg) * 100;
      const aPct = (a / maxMarg) * 100;
      return '<div class="calib-hist-pair" title="' + esc(t("debug.calib.legend_pred")) + ' ' + binLabel(i) + ': ' +
        p.toLocaleString() + ' (' + pct(p / n) + ') / ' + esc(t("debug.calib.legend_actual")) + ': ' +
        a.toLocaleString() + ' (' + pct(a / n) + ')">' +
        '<div class="calib-bar calib-bar-pred" style="height:' + Math.max(pPct, p > 0 ? 1.5 : 0) + '%"></div>' +
        '<div class="calib-bar calib-bar-actual" style="height:' + Math.max(aPct, a > 0 ? 1.5 : 0) + '%"></div>' +
      '</div>';
    }).join("");
    const histXlabels = predMarg.map((p, i) =>
      '<div class="calib-xlabel">' + i * 10 + (i === 9 ? "%+" : "%") + '</div>'
    ).join("");
    const histHtml =
      '<div class="section-header" style="margin-top:1.5rem"><h3 data-i18n="debug.calib.hist_title">' +
      esc(t("debug.calib.hist_title")) + '</h3></div>' +
      '<p class="calib-hint">' + esc(t("debug.calib.hist_hint")) + '</p>' +
      '<div class="calib-hist-plot">' + histPairs + '</div>' +
      '<div class="calib-hist-xlabels">' + histXlabels + '</div>' +
      '<div class="calib-legend">' +
        '<span class="calib-swatch calib-swatch-pred"></span>' + esc(t("debug.calib.legend_pred")) +
        '<span class="calib-swatch calib-swatch-actual"></span>' + esc(t("debug.calib.legend_actual")) +
      '</div>';

    wrap.innerHTML =
      summaryHtml + heatHtml + histHtml +
      '<p class="calib-caveat">' + esc(t("debug.calib.caveat")) + '</p>';
  }

  // ── Rebalance Moves (per deployment, lifetime cumulative) ──
  async function loadRebalanceMoves() {
    try {
      const data = await api("/admin/stats/rebalance-moves");
      renderRebalanceMovesChart(data.moves || []);
    } catch (err) {
      console.error("loadRebalanceMoves error:", err);
    }
  }

  function renderRebalanceMovesChart(moves) {
    const wrap = document.getElementById("rebalance-moves-wrap");
    if (!wrap) return;
    if (!moves.length) { wrap.innerHTML = "<p>" + t("debug.rebalance_moves.no_data") + "</p>"; return; }

    moves.sort((a, b) => a.deployment_id.localeCompare(b.deployment_id));

    const maxCount = Math.max(1, ...moves.flatMap((m) => [m.in_count, m.out_count]));
    const cols = moves.map((m) => {
      const outPct = (m.out_count / maxCount) * 100;
      const inPct = (m.in_count / maxCount) * 100;
      const title = esc(m.deployment_id) + " — " +
        t("debug.rebalance_moves.out") + ": " + m.out_count + ", " +
        t("debug.rebalance_moves.in") + ": " + m.in_count;
      return '<div class="rbm-col" title="' + title + '">' +
        '<div class="rbm-bars">' +
        '<div class="rbm-bar rbm-bar-out" style="height:' + Math.max(outPct, 1) + '%"></div>' +
        '<div class="rbm-bar rbm-bar-in"  style="height:' + Math.max(inPct, 1) + '%"></div>' +
        '</div>' +
        '<div class="rbm-label">' + esc(m.deployment_id) + '</div>' +
        '</div>';
    }).join("");

    wrap.innerHTML =
      '<div class="rebalance-moves-chart">' +
      '<div class="rbm-y-axis"><span>' + maxCount + '</span><span>0</span></div>' +
      '<div class="rbm-cols">' + cols + '</div>' +
      '</div>' +
      '<div class="rbm-legend">' +
      '<span class="rbm-legend-item"><span class="rbm-swatch rbm-bar-out"></span>' + t("debug.rebalance_moves.out") + '</span>' +
      '<span class="rbm-legend-item"><span class="rbm-swatch rbm-bar-in"></span>'  + t("debug.rebalance_moves.in")  + '</span>' +
      '</div>';
  }

  // ── Audit Log Stats (dropped counter) ───────────────────
  async function loadAuditLogStats() {
    try {
      const data = await api("/admin/stats/audit-log");
      renderAuditLogStats(data || {});
    } catch (err) {
      console.error("loadAuditLogStats error:", err);
    }
  }

  function renderAuditLogStats(data) {
    const wrap = document.getElementById("audit-log-stats-wrap");
    if (!wrap) return;

    if (!data.db_configured) {
      wrap.innerHTML = '<p class="muted">' + t("debug.audit_log.no_db") + '</p>';
      return;
    }

    const dropped = Number(data.dropped || 0);
    const tone = dropped === 0 ? "ok" : (dropped < 1000 ? "warn" : "bad");
    wrap.innerHTML =
      '<div class="audit-log-stats">' +
        '<div class="als-row als-' + tone + '">' +
          '<span class="als-label">' + t("debug.audit_log.dropped") + '</span>' +
          '<span class="als-value">' + dropped.toLocaleString() + '</span>' +
        '</div>' +
        '<p class="als-hint">' + t("debug.audit_log.hint") + '</p>' +
      '</div>';
  }

  // ── Debug sub-tabs (Overview / Anomalies) ─────────────────
  let debugSubtabsSetup = false;
  let anomalyDim = "key_hash";
  let anomalyRange = "1d";
  let anomalyControlsSetup = false;

  function setupDebugSubtabs() {
    if (debugSubtabsSetup) return;
    debugSubtabsSetup = true;
    const tabs = document.querySelectorAll(".debug-subtab");
    tabs.forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.subtab;
        tabs.forEach((b) => b.classList.toggle("active", b === btn));
        document.querySelectorAll(".debug-pane").forEach((p) => {
          p.classList.toggle("active", p.dataset.pane === target);
        });
        // Start the trace poll only while the trace pane is visible —
        // avoids unnecessary background requests when the user is on
        // Overview / Anomalies. The KVC AWARE pane loads on entry;
        // nothing there is polled.
        if (target === "trace") startTracePanePoll();
        else stopTracePanePoll();
        if (target === "kvc") loadKvcAwarePane();
        if (target === "rollback") loadRollbackStats();
      });
    });
  }

  function setupAnomalyControls() {
    if (anomalyControlsSetup) return;
    anomalyControlsSetup = true;
    const dimSel = document.getElementById("anomaly-dim");
    if (dimSel) {
      dimSel.addEventListener("change", () => {
        anomalyDim = dimSel.value;
      });
    }
    document.querySelectorAll("[data-anomaly-range]").forEach((btn) => {
      btn.addEventListener("click", () => {
        anomalyRange = btn.dataset.anomalyRange;
        document.querySelectorAll("[data-anomaly-range]").forEach((b) =>
          b.classList.toggle("active", b === btn)
        );
      });
    });
    const refreshBtn = document.getElementById("btn-anomaly-refresh");
    if (refreshBtn) {
      refreshBtn.addEventListener("click", loadAnomalies);
    }
  }

  // ── Debug sub-tab: OTEL Trace ──────────────────────────────────
  // Polls /admin/trace/snapshot every 2s while the trace pane is visible.
  // Mirrors the OTLp status poll pattern in the config page but with a
  // faster cadence (snapshot has live duration values worth refreshing).
  let tracePaneSetup = false;
  let tracePaneTimer = null;
  const TRACE_POLL_INTERVAL_MS = 2000;

  function setupTracePane() {
    if (tracePaneSetup) return;
    tracePaneSetup = true;
    const refreshBtn = document.getElementById("btn-trace-refresh");
    if (refreshBtn) refreshBtn.addEventListener("click", loadTraceSnapshot);
    // If the user lands on the trace pane directly (rare but possible via
    // a bookmarked hash), kick off the poll.
    const activeTab = document.querySelector(".debug-subtab.active");
    if (activeTab && activeTab.dataset.subtab === "trace") startTracePanePoll();
  }

  function startTracePanePoll() {
    if (tracePaneTimer) return;
    loadTraceSnapshot();
    tracePaneTimer = setInterval(loadTraceSnapshot, TRACE_POLL_INTERVAL_MS);
  }

  function stopTracePanePoll() {
    if (tracePaneTimer) {
      clearInterval(tracePaneTimer);
      tracePaneTimer = null;
    }
  }

  async function loadTraceSnapshot() {
    const wrap = document.getElementById("trace-recent-wrap");
    if (!wrap) return; // pane not rendered
    try {
      const [snap, otlpStatus] = await Promise.all([
        api("/admin/trace/snapshot"),
        api("/admin/trace/otlp-status", { method: "GET" }).catch(() => null),
      ]);
      if (!snap) return;
      // Update counters
      const set = (k, v) => {
        const el = document.querySelector(`[data-trace-counter="${k}"]`);
        if (el) el.textContent = String(v);
      };
      const activeCount = snap.active ? snap.active.length : 0;
      const recentCount = snap.recent ? snap.recent.length : 0;
      set("active", activeCount);
      set("total_finalized", snap.total_spans_finalized || 0);
      set("total_error", snap.total_spans_error || 0);
      set("recent", recentCount);
      // Merge active + recent, dedupe by request_id, sort by start_time desc,
      // cap at 100. (Active spans and finalized spans share request_id space,
      // so dedupe avoids double-listing a span that finalized between polls.)
      const seen = new Set();
      const merged = [];
      const pushIfNew = (s) => {
        if (!s || !s.request_id) return;
        if (seen.has(s.request_id)) return;
        seen.add(s.request_id);
        merged.push(s);
      };
      (snap.active || []).forEach(pushIfNew);
      (snap.recent || []).forEach(pushIfNew);
      merged.sort((a, b) =>
        (b.start_time_unix_nano || 0) - (a.start_time_unix_nano || 0)
      );
      const capped = merged.slice(0, 100);
      renderTraceRecent(capped);
      // OTLP indicator
      const ind = document.getElementById("trace-otlp-indicator");
      if (ind && otlpStatus) {
        if (otlpStatus.status === "online") {
          otlpPingSetState(ind, "ok", t("config.tip.otlp_status_online"));
        } else if (otlpStatus.status === "offline") {
          const ep = otlpStatus.endpoint ? ` · ${otlpStatus.endpoint}` : "";
          otlpPingSetState(ind, "fail", `${t("config.tip.otlp_status_offline")}${ep}`);
        } else {
          otlpPingSetState(ind, "unknown", t("config.tip.otlp_status_disabled"));
        }
      }
    } catch (err) {
      // Don't toast — the poll will retry in 2s. Just log to console.
      console.warn("trace snapshot load failed:", err.message);
    }
  }

  function traceFormatTime(unixNanos) {
    if (!unixNanos) return "—";
    const ms = Math.floor(unixNanos / 1e6);
    const d = new Date(ms);
    const pad = (n) => String(n).padStart(2, "0");
    return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  }

  function traceFormatDuration(ms) {
    if (ms < 1) return "0 ms";
    if (ms < 1000) return `${ms.toFixed(0)} ms`;
    return `${(ms / 1000).toFixed(2)} s`;
  }

  // Render a primitive (string/int/bool) attribute value as HTML.
  // Used for the simple scalar attributes (boom-gateway.request.id,
  // boom-gateway.time_in_queue, boom-gateway.user.id).
  function traceScalarToHtml(v) {
    if (v === null || v === undefined) return "—";
    if (typeof v === "string") return esc(v);
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    // Fall-back for unexpected object on a scalar slot.
    try {
      return `<pre class="trace-attr-json">${esc(JSON.stringify(v, null, 2))}</pre>`;
    } catch (_) {
      return esc(String(v));
    }
  }

  // Truncate a long string to N chars with an ellipsis. Used for message
  // content previews in the OTel-semantic body renderer.
  function traceTruncate(s, n) {
    if (typeof s !== "string") s = String(s ?? "");
    return s.length > n ? s.slice(0, n) + "…" : s;
  }

  // Render an OpenAI-style llm_request body as a compact summary following
  // OTel GenAI semantic conventions: model + messages[] (role + content
  // preview) + key params (temperature / max_tokens / stream). Falls back to
  // a raw JSON pre when the shape doesn't match expectations.
  function traceLlmRequestToHtml(body) {
    if (!body || typeof body !== "object") {
      return `<span class="muted">—</span>`;
    }
    const model = body.model ? esc(String(body.model)) : "<span class='muted'>—</span>";
    const msgs = Array.isArray(body.messages) ? body.messages : [];
    const msgRows = msgs.map((m, i) => {
      const role = (m && m.role) ? esc(String(m.role)) : "—";
      let content = (m && (m.content ?? m.text)) ?? "";
      if (Array.isArray(content)) {
        // OpenAI vision/tool-call content is an array of typed parts.
        content = content
          .map((p) => (p && (p.text || p.type)) ? (p.text || `[${p.type}]`) : "")
          .filter(Boolean)
          .join(" / ");
      }
      content = traceTruncate(content, 400);
      return `<tr><td class="ta-key"><code>${i}</code></td><td class="ta-val"><code>${role}</code></td><td class="ta-val">${esc(content)}</td></tr>`;
    }).join("");
    const params = [];
    if (body.temperature !== undefined) params.push(`temperature=${body.temperature}`);
    if (body.max_tokens !== undefined) params.push(`max_tokens=${body.max_tokens}`);
    if (body.stream !== undefined) params.push(`stream=${body.stream}`);
    const paramsHtml = params.length
      ? `<div class="trace-body-params"><code>${esc(params.join(" · "))}</code></div>`
      : "";
    return `<div class="trace-body-summary">
      <div class="trace-body-row"><span class="tb-label">model</span><code>${model}</code></div>
      ${paramsHtml}
      <table class="trace-attr-table trace-body-messages">
        <thead><tr><th>#</th><th>role</th><th>content (preview)</th></tr></thead>
        <tbody>${msgRows || `<tr><td colspan="3" class="muted">—</td></tr>`}</tbody>
      </table>
    </div>`;
  }

  // Render an OpenAI-style llm_response body: choices[0].message.content +
  // usage tokens + finish_reason. Falls back to raw JSON on shape mismatch.
  function traceLlmResponseToHtml(body) {
    if (!body || typeof body !== "object") {
      return `<span class="muted">—</span>`;
    }
    const choices = Array.isArray(body.choices) ? body.choices : [];
    const choiceRows = choices.map((c, i) => {
      const msg = (c && c.message) || {};
      const role = msg.role ? esc(String(msg.role)) : "—";
      let content = msg.content ?? "";
      if (Array.isArray(content)) {
        content = content
          .map((p) => (p && (p.text || p.type)) ? (p.text || `[${p.type}]`) : "")
          .filter(Boolean)
          .join(" / ");
      }
      content = traceTruncate(content, 600);
      const finish = (c && c.finish_reason) ? esc(String(c.finish_reason)) : "—";
      return `<tr><td class="ta-key"><code>${i}</code></td><td class="ta-val"><code>${role}</code></td><td class="ta-val">${esc(content)}</td><td class="ta-val"><code>${finish}</code></td></tr>`;
    }).join("");
    const usage = body.usage || {};
    const usageRows = [];
    if (usage.prompt_tokens !== undefined) usageRows.push(`<span class="tb-label">prompt</span><code>${esc(String(usage.prompt_tokens))}</code>`);
    if (usage.completion_tokens !== undefined) usageRows.push(`<span class="tb-label">completion</span><code>${esc(String(usage.completion_tokens))}</code>`);
    if (usage.total_tokens !== undefined) usageRows.push(`<span class="tb-label">total</span><code>${esc(String(usage.total_tokens))}</code>`);
    const usageHtml = usageRows.length
      ? `<div class="trace-body-usage">${usageRows.join(" · ")}</div>`
      : "";
    return `<div class="trace-body-summary">
      <table class="trace-attr-table trace-body-choices">
        <thead><tr><th>#</th><th>role</th><th>content (preview)</th><th>finish</th></tr></thead>
        <tbody>${choiceRows || `<tr><td colspan="4" class="muted">—</td></tr>`}</tbody>
      </table>
      ${usageHtml}
    </div>`;
  }

  // Render one attribute value. For the LLM body attributes, dispatch to the
  // OTel-semantic renderers above; for other attributes, use the scalar
  // renderer (objects that aren't recognized bodies fall through to a JSON
  // pre for inspection).
  function traceAttrToHtml(key, v) {
    if (v === null || v === undefined) return "—";
    if (key === "boom-gateway.llm_request") return traceLlmRequestToHtml(v);
    if (key === "boom-gateway.llm_response") return traceLlmResponseToHtml(v);
    if (typeof v === "string") return esc(v);
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    // Unknown object — pretty-print for inspection.
    try {
      return `<pre class="trace-attr-json">${esc(JSON.stringify(v, null, 2))}</pre>`;
    } catch (_) {
      return esc(String(v));
    }
  }

  function renderTraceRecent(spans) {
    const wrap = document.getElementById("trace-recent-wrap");
    if (!wrap) return;
    if (!spans.length) {
      wrap.innerHTML = `<p class="muted">${t("debug.trace.empty")}</p>`;
      return;
    }
    // Already sorted + capped by the caller; one row per span + a details row.
    const rows = spans.map((s) => {
      const startNs = s.start_time_unix_nano || 0;
      const endNs = s.end_time_unix_nano || 0;
      const isActive = !endNs;
      const durationMs = isActive && startNs
        ? Date.now() - startNs / 1e6
        : endNs ? (endNs - startNs) / 1e6 : 0;
      const errCell = s.error_message
        ? `<span class="error-msg">${esc(s.error_message)}</span>`
        : (s.status === "error" ? '<span class="error-msg">—</span>' : "");
      const durAttrs = isActive
        ? `data-live-duration data-start-ns="${startNs}"`
        : "";
      return `<tr>
        <td>${traceFormatTime(startNs)}</td>
        <td><code>${esc(s.request_id || "")}</code></td>
        <td>${esc(s.model || "")}</td>
        <td><code>${esc(s.api_path || "")}</code></td>
        <td>${s.is_stream ? "●" : ""}</td>
        <td>${esc(s.status || "unset")}</td>
        <td ${durAttrs}>${traceFormatDuration(durationMs)}</td>
        <td>${errCell}</td>
      </tr>
      <tr class="trace-detail-row">
        <td colspan="8">
          <details>
            <summary>${t("debug.trace.expand_attributes")} (${(s.attributes || []).length})</summary>
            <table class="trace-attr-table">
              ${(s.attributes || []).map(([k, v]) =>
                `<tr><td class="ta-key"><code>${esc(k)}</code></td><td class="ta-val">${traceAttrToHtml(k, v)}</td></tr>`
              ).join("")}
            </table>
          </details>
        </td>
      </tr>`;
    }).join("");
    wrap.innerHTML = `<table class="data-table trace-table">
      <thead><tr>
        <th>${t("debug.trace.col_start")}</th>
        <th>${t("debug.trace.col_request_id")}</th>
        <th>${t("debug.trace.col_model")}</th>
        <th>${t("debug.trace.col_api")}</th>
        <th>${t("debug.trace.col_stream")}</th>
        <th>${t("debug.trace.col_status")}</th>
        <th>${t("debug.trace.col_duration")}</th>
        <th>${t("debug.trace.col_error")}</th>
      </tr></thead>
      <tbody>${rows}</tbody>
    </table>`;
  }

  async function loadAnomalies() {
    const wrap = document.getElementById("anomaly-results-wrap");
    if (!wrap) return;
    wrap.innerHTML = '<p class="loading">' + t("common.loading") + '</p>';
    const url = `/admin/debug/anomalies?range=${encodeURIComponent(anomalyRange)}&dim=${encodeURIComponent(anomalyDim)}`;
    try {
      const data = await api(url);
      renderAnomalies(data, wrap);
    } catch (err) {
      const hint = (err.message || "").includes("timeout") ? t("debug.anomalies.timeout_hint") : "";
      wrap.innerHTML = '<p class="error-msg">' + t("common.error_prefix", { message: esc(err.message || "") }) + (hint ? '<br>' + hint : "") + '</p>';
    }
  }

  function renderAnomalies(data, wrap) {
    if (data.error) {
      const hint = data.timeout_hint ? t("debug.anomalies.timeout_hint") : "";
      wrap.innerHTML = '<p class="error-msg">' + esc(data.error) + (hint ? '<br>' + hint : "") + '</p>';
      return;
    }

    const centers = data.centers || {};
    const dimLabel = {
      key_hash: t("debug.anomalies.dim.key"),
      model: t("debug.anomalies.dim.model"),
      deployment_id: t("debug.anomalies.dim.deployment"),
      team_id: t("debug.anomalies.dim.team"),
    }[data.dim] || data.dim;

    const fmt = (v, digits = 2) => (v === null || v === undefined) ? "—" : Number(v).toFixed(digits);

    const cards = [
      { key: "duration_ms", label: t("debug.anomalies.metric.duration"), c: centers.duration_ms },
      { key: "ttft_ms", label: t("debug.anomalies.metric.ttft"), c: centers.ttft_ms },
      { key: "queue_wait_ms", label: t("debug.anomalies.metric.queue"), c: centers.queue_wait_ms },
      { key: "input_tokens", label: t("debug.anomalies.metric.input_tokens"), c: centers.input_tokens },
      { key: "hit_rate", label: t("debug.anomalies.metric.hit_rate"), c: centers.hit_rate },
    ];

    const cardsHtml = cards.map((m) => {
      if (!m.c) return "";
      if (m.key === "hit_rate") {
        return '' +
          '<div class="anomaly-metric-card">' +
            '<h4>' + esc(m.label) + '</h4>' +
            '<div class="row"><span class="label">P25</span><span class="value">' + fmt(m.c.p25, 3) + '</span></div>' +
            '<div class="row"><span class="label">P75</span><span class="value">' + fmt(m.c.p75, 3) + '</span></div>' +
            '<div class="row"><span class="label">IQR</span><span class="value">' + fmt(m.c.iqr, 3) + '</span></div>' +
            '<div class="fences">[' + fmt(m.c.lower, 3) + ", " + fmt(m.c.upper, 3) + ']</div>' +
          '</div>';
      }
      return '' +
        '<div class="anomaly-metric-card">' +
          '<h4>' + esc(m.label) + '</h4>' +
          '<div class="row"><span class="label">P25</span><span class="value">' + fmt(m.c.p25, 0) + '</span></div>' +
          '<div class="row"><span class="label">P75</span><span class="value">' + fmt(m.c.p75, 0) + '</span></div>' +
          '<div class="row"><span class="label">IQR</span><span class="value">' + fmt(m.c.iqr, 0) + '</span></div>' +
          '<div class="fences">[' + fmt(m.c.lower, 0) + ", " + fmt(m.c.upper, 0) + ']</div>' +
        '</div>';
    }).join("");

    // Err rate card (avg + threshold).
    const errCard = centers.err_rate
      ? '<div class="anomaly-metric-card">' +
          '<h4>' + t("debug.anomalies.metric.err_rate") + '</h4>' +
          '<div class="row"><span class="label">avg</span><span class="value">' + fmt(centers.err_rate.avg, 4) + '</span></div>' +
          '<div class="row"><span class="label">threshold</span><span class="value">' + fmt(centers.err_rate.threshold, 4) + '</span></div>' +
        '</div>'
      : "";

    const outliers = data.outliers || [];
    const metricLabel = {
      duration_ms: t("debug.anomalies.metric.duration"),
      ttft_ms: t("debug.anomalies.metric.ttft"),
      queue_wait_ms: t("debug.anomalies.metric.queue"),
      input_tokens: t("debug.anomalies.metric.input_tokens"),
      hit_rate: t("debug.anomalies.metric.hit_rate"),
      err_rate: t("debug.anomalies.metric.err_rate"),
    };
    const metricDigits = { duration_ms: 1, ttft_ms: 1, queue_wait_ms: 1, input_tokens: 0, hit_rate: 3, err_rate: 4 };

    let outliersHtml;
    if (outliers.length === 0) {
      outliersHtml = '<p class="muted">' + t("debug.anomalies.empty") + '</p>';
    } else {
      // Backend already sorts by total severity desc — worst offenders on top.
      const rows = outliers.map((o) => {
        const chips = Object.entries(o.metrics || {}).map(([k, m]) => {
          const d = m.direction === "high" ? "high" : "low";
          const lbl = metricLabel[k] || k;
          const digits = metricDigits[k] !== undefined ? metricDigits[k] : 2;
          const sev = (typeof m.severity === "number" && m.severity > 0)
            ? ' <span class="metric-sev">×' + m.severity.toFixed(1) + ' IQR</span>'
            : "";
          return '<span class="metric-chip ' + d + '">' +
                   esc(lbl) + " " + fmt(m.value, digits) + sev +
                 '</span>';
        }).join("");
        const totalSev = (typeof o.severity === "number") ? o.severity : 0;
        const rawKey = o.group_key || "";
        const alias = o.alias && o.alias !== rawKey ? o.alias : "";
        const groupCell = alias
          ? '<span class="group-alias">' + esc(alias) + '</span>' +
            '<span class="group-raw" title="' + esc(rawKey) + '">' + esc(rawKey) + '</span>'
          : esc(rawKey);
        return '<tr>' +
          '<td>' + groupCell + '</td>' +
          '<td>' + Number(o.req_count || 0).toLocaleString() + '</td>' +
          '<td>' + chips + '</td>' +
          '<td class="sev-cell">' + totalSev.toFixed(2) + '</td>' +
        '</tr>';
      }).join("");
      outliersHtml =
        '<table class="anomaly-table">' +
          '<thead><tr>' +
            '<th>' + dimLabel + '</th>' +
            '<th>' + t("debug.anomalies.col.req_count") + '</th>' +
            '<th>' + t("debug.anomalies.col.metric") + '</th>' +
            '<th>' + t("debug.anomalies.col.severity") + '</th>' +
          '</tr></thead>' +
          '<tbody>' + rows + '</tbody>' +
        '</table>';
    }

    const summary = (data.total_groups != null && data.total_outliers != null)
      ? '<p class="muted">' + data.total_outliers + ' / ' + data.total_groups + ' ' + dimLabel + ' flagged</p>'
      : "";

    const scatterHtml = renderAnomalyScatter(outliers, dimLabel);

    wrap.innerHTML =
      '<div class="anomaly-metric-cards">' + cardsHtml + errCard + '</div>' +
      summary +
      scatterHtml +
      outliersHtml;
  }

  // Render SVG scatter: X = req_count (log10), Y = severity (log10).
  // Top-right = high-traffic + severe = real anomaly. Points colored by
  // metric_count (green=1, yellow=2-3, red=4+). Hover shows alias + raw.
  function renderAnomalyScatter(outliers, dimLabel) {
    if (!outliers || outliers.length === 0) {
      return '<p class="muted">' + t("debug.anomalies.scatter.empty") + '</p>';
    }
    const W = 800, H = 320;
    const padL = 60, padR = 20, padT = 20, padB = 50;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;

    // Pull req_count + severity per outlier. X uses log10 (req_count ranges
    // 10 to 10000+); Y stays linear — severity typically sits in 0.1-5 range
    // and log10 would compress the倍数 gap between barely-flagged (×0.5 IQR)
    // and severe (×3 IQR) into <1 unit, hiding the very thing we want to show.
    const pts = outliers.map((o) => ({
      x: Math.log10(Math.max(1, Number(o.req_count) || 1)),
      y: Math.max(0, Number(o.severity) || 0),
      alias: (o.alias && o.alias !== o.group_key) ? o.alias : (o.group_key || ""),
      raw: o.group_key || "",
      req_count: Number(o.req_count) || 0,
      severity: Number(o.severity) || 0,
      metric_count: Number(o.metric_count) || 1,
    }));

    // X range — log10(req_count). Floor at log10(1)=0 so points never go off-axis.
    const xMax = Math.max(1, ...pts.map((p) => p.x));
    const xMin = 0;
    // Y range — linear severity. Floor at 0 so 0-severity groups sit on X axis.
    // Top = max severity with a little headroom (×1.1) so top point isn't clipped.
    const yMaxRaw = Math.max(0, ...pts.map((p) => p.y));
    const yMax = yMaxRaw * 1.1 || 1;
    const yMin = 0;
    const sx = (x) => padL + ((x - xMin) / (xMax - xMin || 1)) * plotW;
    const sy = (y) => padT + plotH - ((y - yMin) / (yMax - yMin || 1)) * plotH;

    // Quadrant divider at midpoint — left=low traffic, top=high severity.
    const midX = padL + plotW / 2;
    const midY = padT + plotH / 2;
    // Top-right quadrant highlight = real anomaly zone.
    const quadrantRect =
      '<rect x="' + midX + '" y="' + padT + '" width="' + (padL + plotW - midX) + '" height="' + (midY - padT) + '" ' +
        'fill="rgba(192,57,43,0.06)" stroke="rgba(192,57,43,0.18)" stroke-dasharray="4 4"/>';

    // Axes with tick labels. Y ticks at 0, yMax/2, yMax; X ticks at
    // 10^k for k in [0, ceil(log10(max req))] — labels show raw req_count.
    const yTicks = [0, yMax / 2, yMax].map((v) => {
      const yp = sy(v);
      return '<line x1="' + padL + '" y1="' + yp + '" x2="' + (padL + plotW) + '" y2="' + yp + '" stroke="var(--border, #eee)" stroke-dasharray="2 2"/>' +
             '<text x="' + (padL - 6) + '" y="' + (yp + 3) + '" text-anchor="end" font-size="10" fill="var(--text3)">' + v.toFixed(1) + '</text>';
    }).join("");
    const xTickMax = Math.ceil(xMax);
    const xTicksArr = [];
    for (let k = 0; k <= xTickMax; k++) {
      const xv = k;
      const xp = sx(xv);
      const label = (Math.pow(10, k)).toLocaleString();
      xTicksArr.push('<line x1="' + xp + '" y1="' + (padT + plotH) + '" x2="' + xp + '" y2="' + (padT + plotH + 4) + '" stroke="var(--border, #ccc)"/>' +
                     '<text x="' + xp + '" y="' + (padT + plotH + 16) + '" text-anchor="middle" font-size="10" fill="var(--text3)">' + label + '</text>');
    }
    const xTicks = xTicksArr.join("");
    const axisX =
      '<line x1="' + padL + '" y1="' + (padT + plotH) + '" x2="' + (padL + plotW) + '" y2="' + (padT + plotH) + '" stroke="var(--border, #ccc)"/>' +
      xTicks +
      '<text x="' + (padL + plotW / 2) + '" y="' + (H - 8) + '" text-anchor="middle" font-size="11" fill="var(--text3)">' + esc(t("debug.anomalies.scatter.x_label")) + '</text>';
    const axisY =
      '<line x1="' + padL + '" y1="' + padT + '" x2="' + padL + '" y2="' + (padT + plotH) + '" stroke="var(--border, #ccc)"/>' +
      yTicks +
      '<text x="14" y="' + (padT + plotH / 2) + '" text-anchor="middle" font-size="11" fill="var(--text3)" transform="rotate(-90 14 ' + (padT + plotH / 2) + ')">' + esc(t("debug.anomalies.scatter.y_label")) + '</text>';

    // Points — color by metric_count
    const colorFor = (mc) => mc >= 4 ? "var(--danger)" : mc >= 2 ? "var(--warn)" : "var(--info)";
    const points = pts.map((p) => {
      const cx = sx(p.x).toFixed(2);
      const cy = sy(p.y).toFixed(2);
      const color = colorFor(p.metric_count);
      const tip = esc(p.alias + " | req=" + p.req_count.toLocaleString() + " | sev=" + p.severity.toFixed(2) + " | " + p.metric_count + " metrics");
      const label = '<title>' + tip + '</title>';
      const labelText = p.alias.length > 14 ? p.alias.slice(0, 13) + "…" : p.alias;
      const labelSvg = '<text x="' + (parseFloat(cx) + 8) + '" y="' + (parseFloat(cy) + 4) + '" font-size="10" fill="var(--text3)">' + esc(labelText) + '</text>';
      return '<circle cx="' + cx + '" cy="' + cy + '" r="5" fill="' + color + '" fill-opacity="0.7" stroke="' + color + '">' + label + '</circle>' + labelSvg;
    }).join("");

    return '<div class="anomaly-scatter">' +
      '<h4>' + esc(t("debug.anomalies.scatter.title")) + '</h4>' +
      '<svg viewBox="0 0 ' + W + ' ' + H + '" preserveAspectRatio="xMidYMid meet" class="anomaly-scatter-svg">' +
        quadrantRect +
        axisX +
        axisY +
        points +
      '</svg>' +
      '<div class="anomaly-scatter-legend">' +
        '<span><svg width="10" height="10"><circle cx="5" cy="5" r="4" fill="var(--info)"/></svg> 1 metric</span>' +
        '<span><svg width="10" height="10"><circle cx="5" cy="5" r="4" fill="var(--warn)"/></svg> 2-3 metrics</span>' +
        '<span><svg width="10" height="10"><circle cx="5" cy="5" r="4" fill="var(--danger)"/></svg> 4+ metrics</span>' +
        '<span class="anomaly-scatter-quadrant">' + esc(t("debug.anomalies.explainer.scatter")) + '</span>' +
      '</div>' +
    '</div>';
  }


  // ── Agent Statistics (anthropic share stacked bar) ───────
  async function loadAgentStats() {
    try {
      const data = await api(buildStatsUrl("/admin/stats/agents", "agent"));
      renderAgentStats(data || {});
    } catch (err) {
      console.error("loadAgentStats error:", err);
    }
  }

  function renderAgentStats(data) {
    const wrap = document.getElementById("agent-stats-wrap");
    if (!wrap) return;

    const events = data.events || [];
    const summary = data.summary || {
      total: 0, anthropic: 0, ratio: 0,
      input_tokens_total: 0, input_tokens_anthropic: 0, input_token_ratio: 0,
      output_tokens_total: 0, output_tokens_anthropic: 0, output_token_ratio: 0,
    };
    const window = data.window || null;
    setRangeWindowNote("agent", window && window.from, window && window.to);
    const rangeLabel = rangeState.agent.range === "custom" ? "custom" : rangeState.agent.range;

    const ratioPct = (summary.ratio * 100).toFixed(1);
    const inputRatioPct = (summary.input_token_ratio * 100).toFixed(1);
    const outputRatioPct = (summary.output_token_ratio * 100).toFixed(1);

    // Five summary cards — Requests (Total / Anthropic / Ratio) + Tokens (Input / Output anthropic share).
    const summaryHtml =
      '<div class="agent-summary">' +
        '<div class="agent-summary-card">' +
          '<div class="agent-summary-label">' + t("stats.agent.summary.total") + ' (' + esc(rangeLabel) + ')</div>' +
          '<div class="agent-summary-value">' + summary.total.toLocaleString() + '</div>' +
        '</div>' +
        '<div class="agent-summary-card">' +
          '<div class="agent-summary-label">' + t("stats.agent.summary.anthropic") + '</div>' +
          '<div class="agent-summary-value" style="color:var(--success)">' + summary.anthropic.toLocaleString() + '</div>' +
        '</div>' +
        '<div class="agent-summary-card">' +
          '<div class="agent-summary-label">' + t("stats.agent.summary.share") + '</div>' +
          '<div class="agent-summary-value" style="color:var(--success)">' + ratioPct + '%</div>' +
        '</div>' +
        '<div class="agent-summary-card">' +
          '<div class="agent-summary-label">' + t("stats.agent.summary.input_anthropic") + '</div>' +
          '<div class="agent-summary-value" style="color:var(--success)">' + summary.input_tokens_anthropic.toLocaleString() +
            ' <span style="font-size:0.7em;color:#6b7280">/ ' + summary.input_tokens_total.toLocaleString() + ' (' + inputRatioPct + '%)</span></div>' +
        '</div>' +
        '<div class="agent-summary-card">' +
          '<div class="agent-summary-label">' + t("stats.agent.summary.output_anthropic") + '</div>' +
          '<div class="agent-summary-value" style="color:var(--success)">' + summary.output_tokens_anthropic.toLocaleString() +
            ' <span style="font-size:0.7em;color:#6b7280">/ ' + summary.output_tokens_total.toLocaleString() + ' (' + outputRatioPct + '%)</span></div>' +
        '</div>' +
      '</div>';

    if (!events.length || summary.total === 0) {
      wrap.innerHTML = summaryHtml + '<p class="loading" style="margin-top:1rem">' + t("common.no_records") + '</p>';
      return;
    }

    const bucketSecs = window ? window.bucket_secs : 0;
    const requestChart = renderAgentBarChart(events, "total", "anthropic", t("stats.agent.chart.requests"), bucketSecs, (v) => v.toLocaleString());
    const inputChart = renderAgentBarChart(events, "input_tokens_total", "input_tokens_anthropic", t("stats.agent.chart.input_tokens"), bucketSecs, (v) => v.toLocaleString());
    const outputChart = renderAgentBarChart(events, "output_tokens_total", "output_tokens_anthropic", t("stats.agent.chart.output_tokens"), bucketSecs, (v) => v.toLocaleString());

    const legendHtml =
      '<div class="agent-legend">' +
        '<span class="agent-legend-item"><span class="agent-legend-swatch agent-legend-anthropic"></span>Anthropic (/v1/messages)</span>' +
        '<span class="agent-legend-item"><span class="agent-legend-swatch agent-legend-other"></span>Other (/v1/chat/completions, etc.)</span>' +
      '</div>';

    wrap.innerHTML = summaryHtml +
      '<div style="margin-top:1rem"><div style="font-weight:600;margin-bottom:0.25rem">' + t("stats.agent.chart.requests") + '</div>' + requestChart + '</div>' +
      '<div style="margin-top:1.5rem"><div style="font-weight:600;margin-bottom:0.25rem">' + t("stats.agent.chart.input_tokens") + '</div>' + inputChart + '</div>' +
      '<div style="margin-top:1.5rem"><div style="font-weight:600;margin-bottom:0.25rem">' + t("stats.agent.chart.output_tokens") + '</div>' + outputChart + '</div>' +
      legendHtml;
  }

  // Render one stacked-bar chart (green anthropic segment over gray other segment).
  // `totalKey` / `anthropicKey` select which fields to read from each event.
  // `fmt` formats the raw number for the bar value label and tooltip.
  function renderAgentBarChart(events, totalKey, anthropicKey, label, bucketSecs, fmt) {
    const maxTotal = Math.max(1, ...events.map((e) => Number(e[totalKey] || 0)));
    const bars = events.map((e, idx) => {
      const total = Number(e[totalKey] || 0);
      const anthropic = Number(e[anthropicKey] || 0);
      const other = total - anthropic;
      const totalPct = (total / maxTotal) * 100;
      const anthropicPctOfTotal = total > 0 ? (anthropic / total) * 100 : 0;
      const showLabel = shouldShowLabel(events, idx);
      const lbl = formatBucketLabel(e.ts, bucketSecs);
      const ratioTxt = total > 0 ? ((anthropic / total) * 100).toFixed(0) : "0";
      const title =
        lbl + " — " + label + ": " + fmt(total) +
        ", anthropic: " + fmt(anthropic) + " (" + ratioTxt + "%), other: " + fmt(other);
      return '<div class="rb-bar-col" title="' + esc(title) + '">' +
        '<div class="rb-bar-value' + (total === 0 ? " rb-bar-value-zero" : "") + '">' + fmt(total) + '</div>' +
        '<div class="agent-bar" style="height:' + Math.max(totalPct, 1) + '%">' +
          (other > 0 ? '<div class="agent-bar-other" style="flex: ' + (100 - anthropicPctOfTotal) + '"></div>' : '') +
          (anthropic > 0 ? '<div class="agent-bar-anthropic" style="flex: ' + anthropicPctOfTotal + '"></div>' : '') +
        '</div>' +
        '<div class="rb-bar-label' + (showLabel ? "" : " rb-label-hidden") + '">' +
          esc(lbl) +
        '</div>' +
      '</div>';
    }).join("");

    return '<div class="rebalance-chart">' +
      '<div class="rb-y-axis"><span>' + fmt(maxTotal) + '</span><span>0</span></div>' +
      '<div class="rb-bars">' + bars + '</div>' +
    '</div>';
  }

  // ── User Dashboard ────────────────────────────────────

  let userLogsPage = 1;

  function onUserRoute() {
    const hash = location.hash || "#/dashboard";
    document.querySelectorAll("#page-dashboard .nav-link").forEach((a) => {
      a.classList.toggle("active", a.getAttribute("href") === hash);
    });
    document.querySelectorAll("#page-dashboard .section").forEach((s) => {
      s.classList.toggle("active", s.id === userSectionFromHash(hash));
    });
    const section = userSectionFromHash(hash);
    if (section === "user-logs") loadUserLogs();
    else if (section === "user-chat") initChatPage();
  }

  function userSectionFromHash(hash) {
    if (hash.includes("/dashboard/chat")) return "user-chat";
    if (hash.includes("/dashboard/logs")) return "user-logs";
    return "user-overview";
  }

  // ── User: Chat ───────────────────────────────────────
  const CHAT_KEY_STORAGE = "boom_chat_api_key";
  const CHAT_PROMPT_STORAGE = "boom_chat_system_prompt";
  const CHAT_TEMPERATURE_STORAGE = "boom_chat_temperature";
  const CHAT_MAX_TOKENS_STORAGE = "boom_chat_max_tokens";
  const CHAT_TOOL_FILTER_STORAGE = "boom_chat_tool_filter";
  const DEFAULT_TEMPERATURE = 0.7;
  const DEFAULT_MAX_TOKENS = 32768;
  let chatModelsLoaded = false;
  let chatHistory = []; // [{role, content}]
  let chatQueueTimer = null;
  let chatAbort = null;
  let chatFirstTokenArrived = false;

  function getChatKey() { return sessionStorage.getItem(CHAT_KEY_STORAGE); }

  // Per-key chat history in localStorage. Keyed by a short prefix of the API
  // key so different keys' histories don't bleed into each other. Never sent
  // to the server.
  function chatHistoryStorageKey() {
    const k = getChatKey() || "anon";
    return "boom_chat_history_" + k.slice(0, 12);
  }
  function loadChatHistory() {
    try {
      const raw = localStorage.getItem(chatHistoryStorageKey());
      if (!raw) return [];
      const arr = JSON.parse(raw);
      return Array.isArray(arr) ? arr.filter((m) => m && m.role && typeof m.content === "string") : [];
    } catch { return []; }
  }
  function saveChatHistory() {
    try {
      localStorage.setItem(chatHistoryStorageKey(), JSON.stringify(chatHistory));
    } catch {} // quota exceeded etc — silently drop
  }
  function clearChatHistory() {
    chatHistory = [];
    try { localStorage.removeItem(chatHistoryStorageKey()); } catch {}
  }
  function getChatPrompt() { return localStorage.getItem(CHAT_PROMPT_STORAGE) || ""; }
  function getChatTemperature() {
    const v = parseFloat(localStorage.getItem(CHAT_TEMPERATURE_STORAGE));
    return Number.isFinite(v) ? v : DEFAULT_TEMPERATURE;
  }
  function getChatMaxTokens() {
    const v = parseInt(localStorage.getItem(CHAT_MAX_TOKENS_STORAGE), 10);
    return Number.isFinite(v) && v > 0 ? v : DEFAULT_MAX_TOKENS;
  }
  function getChatToolFilter() {
    const v = localStorage.getItem(CHAT_TOOL_FILTER_STORAGE);
    return v === null ? true : v === "1"; // default ON
  }

  function initChatPage() {
    const sendBtn = document.getElementById("chat-send-btn");
    const input = document.getElementById("chat-input");
    const settingsBtn = document.getElementById("chat-settings-btn");
    if (!sendBtn.dataset.wired) {
      sendBtn.dataset.wired = "1";
      sendBtn.addEventListener("click", sendChatMessage);
      input.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.shiftKey) {
          e.preventDefault();
          sendChatMessage();
        }
      });
      settingsBtn.addEventListener("click", showChatSettingsModal);
      // Auto-grow textarea.
      input.addEventListener("input", () => {
        input.style.height = "auto";
        input.style.height = Math.min(input.scrollHeight, 160) + "px";
      });
    }
    if (!chatModelsLoaded) loadChatModels();
    // Load persisted history from localStorage (per-key).
    if (chatHistory.length === 0) chatHistory = loadChatHistory();
    loadChatPlan();
    renderChatHistory();
    updateParamChip();
  }

  async function loadChatModels() {
    const sel = document.getElementById("chat-model");
    if (!sel) return;
    const key = getChatKey();
    if (!key) {
      sel.innerHTML = `<option value="">${t("chat.no_key")}</option>`;
      return;
    }
    try {
      const res = await fetch("/v1/models", { headers: { Authorization: "Bearer " + key } });
      if (res.status === 401) { showLogin(); return; }
      if (!res.ok) throw new Error("HTTP " + res.status);
      const data = await res.json();
      const names = (data.data || []).map((m) => m.id);
      const prev = sel.value;
      sel.innerHTML = names.length
        ? names.map((n) => `<option value="${esc(n)}">${esc(n)}</option>`).join("")
        : `<option value="">${t("chat.no_models")}</option>`;
      if (prev && names.includes(prev)) sel.value = prev;
      else if (names.length) sel.value = names[0];
      chatModelsLoaded = true;
    } catch (err) {
      sel.innerHTML = `<option value="">${t("chat.models_failed", { error: esc(String(err.message || err)) })}</option>`;
    }
  }

  // ── Plan + Usage card ─────────────────────────────────
  async function loadChatPlan() {
    const el = document.getElementById("chat-plan-bar");
    if (!el) return;
    try {
      const [plan, usage] = await Promise.all([api("/user/plan"), api("/user/usage")]);
      const planName = plan.plan_name || t("chat.no_plan");
      const concUsed = usage.concurrency || 0;
      const concLimit = plan.concurrency_limit;
      const windows = (usage.windows || []).slice().sort((a, b) => a.window_secs - b.window_secs);
      // RPM is the 60s window if present.
      const rpmWindow = windows.find((w) => w.window_secs === 60);

      const fmtLimit = (l) => (l == null || l === 0 ? "∞" : String(l));
      const pct = (u, l) => (l == null || l === 0 ? 0 : Math.min(100, Math.round((u / l) * 100)));

      // Concurrency meter.
      const concHtml = meterHtml(
        t("chat.concurrency"),
        `${concUsed} / ${fmtLimit(concLimit)}`,
        pct(concUsed, concLimit)
      );
      // RPM meter (60s counts dim — backend folds plan.rpm_limit into the
      // 60s window's counts limit. Old code read rpmWindow.count / plan.rpm_limit
      // which no longer exist; both come from dims.counts now.
      const rpmCounts = rpmWindow && rpmWindow.dims && rpmWindow.dims.counts;
      const rpmUsed = rpmCounts ? Number(rpmCounts.current || 0) : 0;
      const rpmLimit = rpmCounts ? Number(rpmCounts.limit || 0) : null;
      const rpmHtml = meterHtml(
        "RPM",
        `${rpmUsed} / ${fmtLimit(rpmLimit)}`,
        pct(rpmUsed, rpmLimit)
      );
      // Other windows (skip 60s — already shown as RPM). Each window may have
      // multiple dims (counts/tokens/costs); show the configured one. If
      // multiple, render them stacked — but for the chat meter strip we pick
      // the most informative one per window (tokens > costs > counts).
      const otherWindows = windows.filter((w) => w.window_secs !== 60);
      const otherHtml = otherWindows.map((w) => {
        const label = formatDuration(w.window_secs);
        const dims = w.dims || {};
        // Prefer tokens for TPM-style windows, then costs, then counts.
        const dimKey = dims.tokens ? "tokens"
                     : dims.costs  ? "costs"
                     : dims.counts ? "counts"
                     : null;
        if (!dimKey) return "";
        const d = dims[dimKey];
        let used, limit;
        if (dimKey === "costs") {
          used = Number(d.current_micros || 0);
          limit = Number(d.limit_micros || 0);
          const valTxt = "¥" + (d.current || "0") + " / " + (limit > 0 ? "¥" + (d.limit || "0") : "∞");
          return meterHtml(label, valTxt, pct(used, limit));
        }
        used = Number(d.current || 0);
        limit = Number(d.limit || 0);
        return meterHtml(label, `${used} / ${fmtLimit(limit)}`, pct(used, limit));
      }).join("");

      el.innerHTML = `
        <div class="chat-plan-head">
          <span class="chat-plan-label">${t("chat.plan_label")}</span>
          <span class="chat-plan-name">${esc(planName)}</span>
        </div>
        <div class="chat-plan-meters">${concHtml}${rpmHtml}${otherHtml}</div>
      `;
      el.classList.remove("hidden");
    } catch {
      el.innerHTML = `<span class="chat-plan-error">${t("chat.plan_load_failed")}</span>`;
      el.classList.remove("hidden");
    }
  }

  function meterHtml(label, valueText, percent) {
    const tone = percent >= 90 ? "danger" : (percent >= 70 ? "warn" : "ok");
    return `
      <div class="chat-meter">
        <div class="chat-meter-head"><span class="chat-meter-label">${esc(label)}</span><span class="chat-meter-value">${esc(valueText)}</span></div>
        <div class="chat-meter-track"><div class="chat-meter-fill tone-${tone}" style="width:${percent}%"></div></div>
      </div>`;
  }

  function updateParamChip() {
    const el = document.getElementById("chat-param-chip");
    if (!el) return;
    const temp = getChatTemperature();
    const mt = getChatMaxTokens();
    const tempStr = Number.isInteger(temp) ? String(temp) : temp.toFixed(2).replace(/0$/, "");
    el.textContent = `T=${tempStr} · max=${mt >= 1024 ? (mt / 1024) + "k" : mt}`;
    el.title = t("chat.param_chip_tip");
  }

  function renderChatHistory() {
    const box = document.getElementById("chat-messages");
    if (!box) return;
    if (chatHistory.length === 0) {
      box.innerHTML = `<p class="chat-empty">${t("chat.empty")}</p>`;
      return;
    }
    box.innerHTML = chatHistory.map((m) => chatBubbleHtml(m.role, m.content)).join("");
    box.scrollTop = box.scrollHeight;
  }

  function chatBubbleHtml(role, content) {
    const cls = role === "user" ? "chat-bubble-user" : "chat-bubble-assistant";
    const aligned = role === "user" ? "chat-row-user" : "chat-row-assistant";
    const shown = role === "assistant" ? renderAssistantContent(content) : esc(content);
    return `<div class="${aligned}"><div class="chat-bubble ${cls}">${shown}</div></div>`;
  }

  // Render assistant content based on the tool-filter toggle:
  //   - ON  : strip tool-call tags entirely (filterToolTags).
  //   - OFF : keep them but wrap in a muted .chat-tool-block so they read as
  //           dimmed metadata, like Claude Code / Cursor style.
  function renderAssistantContent(raw) {
    if (!raw) return "";
    return getChatToolFilter() ? esc(filterToolTags(raw)) : highlightToolTags(raw);
  }

  // Stream-time variant: same rendering rules, but during streaming an opening
  // tag may not yet have its closer. When filter is ON we strip the partial
  // opener so it never flashes; when OFF we still dim it (it'll be rewrapped
  // cleanly once the closer arrives).
  function renderStreamContent(buf) {
    if (getChatToolFilter()) {
      return esc(filterToolTags(buf));
    }
    return highlightToolTags(buf);
  }

  // Escape, then wrap tool-call tag blocks in a muted span. Operates on the
  // escaped string so no raw HTML from the model ever reaches the DOM.
  function highlightToolTags(raw) {
    const e = esc(raw || "");
    const wrap = (s) => '<span class="chat-tool-block">' + s + "</span>";
    return e
      .replace(/&lt;tool&gt;[\s\S]*?&lt;\/tool&gt;/gi, wrap)
      .replace(/&lt;function_calls&gt;[\s\S]*?&lt;\/function_calls&gt;/gi, wrap)
      .replace(/&lt;antml:invoke[\s\S]*?&lt;\/antml:invoke&gt;/gi, wrap)
      .replace(/&lt;antml:parameter[\s\S]*?&lt;\/antml:parameter&gt;/gi, wrap)
      .replace(/(&lt;\/?antml:[^&]*?&gt;)/gi, wrap)
      // Unclosed opener at end-of-buffer (streaming): dim it too.
      .replace(/&lt;tool(\s[^&]*?)?&gt;[^&]*$/gi, wrap)
      .replace(/&lt;function_calls(\s[^&]*?)?&gt;[^&]*$/gi, wrap)
      .replace(/&lt;antml:invoke(\s[^&]*?)?&gt;[^&]*$/gi, wrap)
      .replace(/&lt;antml:parameter(\s[^&]*?)?&gt;[^&]*$/gi, wrap)
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  async function sendChatMessage() {
    const input = document.getElementById("chat-input");
    const sendBtn = document.getElementById("chat-send-btn");
    const sendLabel = sendBtn.querySelector("span");
    const text = (input.value || "").trim();
    if (!text) return;
    const key = getChatKey();
    if (!key) { showLogin(); return; }
    const model = document.getElementById("chat-model").value;
    if (!model) { showToast(t("chat.no_model_selected")); return; }

    input.value = "";
    input.style.height = "";
    sendBtn.disabled = true;
    if (sendLabel) sendLabel.textContent = t("chat.sending");

    // Build messages: optional system prompt + history + new user message.
    const sysPrompt = getChatPrompt();
    const messages = [];
    if (sysPrompt) messages.push({ role: "system", content: sysPrompt });
    for (const m of chatHistory) messages.push(m);
    messages.push({ role: "user", content: text });
    chatHistory.push({ role: "user", content: text });
    chatHistory.push({ role: "assistant", content: "" });
    saveChatHistory();

    const body = {
      model,
      messages,
      stream: true,
      temperature: getChatTemperature(),
      max_tokens: getChatMaxTokens(),
    };

    const box = document.getElementById("chat-messages");
    if (box.querySelector(".chat-empty")) box.innerHTML = "";
    const row = document.createElement("div");
    row.className = "chat-row-user";
    row.innerHTML = `<div class="chat-bubble chat-bubble-user">${esc(text)}</div>`;
    box.appendChild(row);
    const aRow = document.createElement("div");
    aRow.className = "chat-row-assistant";
    const aBubble = document.createElement("div");
    aBubble.className = "chat-bubble chat-bubble-assistant";
    aBubble.innerHTML = `<span class="chat-cursor">▌</span>`;
    aRow.appendChild(aBubble);
    box.appendChild(aRow);
    box.scrollTop = box.scrollHeight;

    chatFirstTokenArrived = false;
    startQueuePolling(model);
    chatAbort = new AbortController();
    let buf = "";
    try {
      const res = await fetch("/v1/chat/completions", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: "Bearer " + key,
        },
        body: JSON.stringify(body),
        signal: chatAbort.signal,
      });
      if (!res.ok) {
        const errBody = await res.json().catch(() => ({}));
        throw new Error(errBody.error?.message || errBody.error || errBody.message || ("HTTP " + res.status));
      }
      if (!res.body) throw new Error("No response body");
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let acc = "";
      let done = false;
      while (!done) {
        const { value, done: rDone } = await reader.read();
        if (rDone) break;
        acc += decoder.decode(value, { stream: true });
        const lines = acc.split("\n");
        acc = lines.pop() || "";
        for (const raw of lines) {
          const line = raw.trim();
          if (!line || !line.startsWith("data:")) continue;
          const payload = line.slice(5).trim();
          if (payload === "[DONE]") { done = true; break; }
          try {
            const evt = JSON.parse(payload);
            const delta = evt.choices?.[0]?.delta?.content;
            if (delta) {
              if (!chatFirstTokenArrived) {
                chatFirstTokenArrived = true;
                stopQueuePolling();
              }
              buf += delta;
              // Re-render full buffer on each delta — tags can span chunks,
              // and when filter is OFF we want the dimmed style to apply live.
              aBubble.innerHTML = renderStreamContent(buf) + '<span class="chat-cursor">▌</span>';
              box.scrollTop = box.scrollHeight;
            }
          } catch {}
        }
      }
      // Stream ended — finalize. Store RAW in history (so toggling filter re-renders).
      chatHistory[chatHistory.length - 1].content = buf;
      aBubble.innerHTML = renderAssistantContent(buf);
    } catch (err) {
      if (err.name === "AbortError") {
        // Keep partial — finalize what we have.
        chatHistory[chatHistory.length - 1].content = buf;
        aBubble.innerHTML = renderAssistantContent(buf);
      } else {
        aBubble.classList.add("chat-bubble-error");
        aBubble.textContent = String(err.message || err);
        showToast(String(err.message || err));
        if (chatHistory.length && chatHistory[chatHistory.length - 1].content === "") {
          chatHistory.pop();
        }
      }
    } finally {
      stopQueuePolling();
      sendBtn.disabled = false;
      if (sendLabel) sendLabel.textContent = t("chat.send");
      saveChatHistory();
      loadChatPlan();
      chatAbort = null;
    }
  }

  function filterToolTags(s) {
    let r = s
      .replace(/<tool>[\s\S]*?<\/tool>/gi, "")
      .replace(/<function_calls>[\s\S]*?<\/function_calls>/gi, "")
      .replace(/<antml:invoke[\s\S]*?<\/antml:invoke>/gi, "")
      .replace(/<antml:parameter[\s\S]*?<\/antml:parameter>/gi, "")
      .replace(/<\/?antml:[^>]*>/gi, "");
    // During streaming, an opening tag may have arrived without its closer yet.
    // Strip from the last unclosed opener to end-of-buffer so partial tag text
    // never flashes in the bubble. Once the closer arrives, the rule above
    // removes the whole block cleanly.
    r = r.replace(/<tool(\s[^>]*)?>[^<>]*$/gi, "")
          .replace(/<function_calls(\s[^>]*)?>[^<>]*$/gi, "")
          .replace(/<antml:invoke(\s[^>]*)?>[^<>]*$/gi, "")
          .replace(/<antml:parameter(\s[^>]*)?>[^<>]*$/gi, "");
    return r.replace(/\n{3,}/g, "\n\n").trim();
  }

  function startQueuePolling(model) {
    stopQueuePolling();
    const el = document.getElementById("chat-queue-status");
    if (!el) return;
    el.classList.remove("hidden");
    const tick = async () => {
      try {
        const data = await api("/user/request-status");
        const reqs = (data.requests || []).filter((r) => r.model === model || !r.model);
        if (reqs.length === 0) {
          el.classList.add("hidden");
          return;
        }
        el.classList.remove("hidden");
        const r = reqs[0];
        if (r.status === "waiting") {
          el.innerHTML = `<span class="chat-queue-dot"></span>${esc(t("chat.queue_waiting", { ahead: r.ahead || 0, secs: (r.wait_time_secs || 0).toFixed(1) }))}`;
        } else {
          el.innerHTML = `<span class="chat-queue-dot dot-active"></span>${esc(t("chat.queue_processing", { parallel: r.parallel_count || 0, secs: (r.processing_secs || 0).toFixed(1) }))}`;
        }
      } catch {
        el.classList.add("hidden");
      }
    };
    tick();
    chatQueueTimer = setInterval(tick, 500);
  }

  function stopQueuePolling() {
    if (chatQueueTimer) { clearInterval(chatQueueTimer); chatQueueTimer = null; }
    const el = document.getElementById("chat-queue-status");
    if (el) el.classList.add("hidden");
  }

  // ── Settings modal (system prompt + temperature + max_tokens + tool filter) ─
  function showChatSettingsModal() {
    const currentPrompt = getChatPrompt();
    const currentTemp = getChatTemperature();
    const currentMax = getChatMaxTokens();
    const currentFilter = getChatToolFilter();
    showModal(`
      <h3>${t("chat.settings_title")}</h3>

      <div class="chat-settings-section">
        <label class="chat-settings-label" for="chat-prompt-input">${t("chat.system_prompt_title")}</label>
        <p class="modal-hint">${t("chat.system_prompt_hint")}</p>
        <textarea id="chat-prompt-input" rows="5" placeholder="${esc(t("chat.system_prompt_placeholder"))}">${esc(currentPrompt)}</textarea>
      </div>

      <div class="chat-settings-section">
        <label class="chat-settings-label" for="chat-temp-input">${t("chat.temperature_label")}</label>
        <p class="modal-hint">${t("chat.temperature_hint")}</p>
        <div class="chat-slider-row">
          <input type="range" id="chat-temp-slider" min="0" max="2" step="0.05" value="${currentTemp}">
          <input type="number" id="chat-temp-input" class="chat-num-input" min="0" max="2" step="0.05" value="${currentTemp}">
        </div>
      </div>

      <div class="chat-settings-section">
        <label class="chat-settings-label" for="chat-max-input">${t("chat.max_tokens_label")}</label>
        <p class="modal-hint">${t("chat.max_tokens_hint")}</p>
        <div class="chat-slider-row">
          <input type="range" id="chat-max-slider" min="1024" max="131072" step="1024" value="${currentMax}">
          <input type="number" id="chat-max-input" class="chat-num-input" min="1024" max="131072" step="1024" value="${currentMax}">
        </div>
      </div>

      <div class="chat-settings-section">
        <label class="chat-settings-toggle">
          <input type="checkbox" id="chat-filter-checkbox" ${currentFilter ? "checked" : ""}>
          <span class="chat-toggle-track"><span class="chat-toggle-thumb"></span></span>
          <span class="chat-toggle-label">
            <strong>${t("chat.tool_filter_label")}</strong>
            <span class="modal-hint">${t("chat.tool_filter_hint")}</span>
          </span>
        </label>
      </div>

      <div class="chat-settings-section chat-settings-danger">
        <label class="chat-settings-label">${t("chat.history_label")}</label>
        <p class="modal-hint">${t("chat.history_hint")}</p>
        <button class="btn-danger" id="chat-clear-history-btn">${t("chat.clear_history")}</button>
      </div>

      <div class="modal-actions">
        <button class="btn-danger" id="chat-reset-btn">${t("chat.settings_reset")}</button>
        <button class="btn-secondary" id="chat-cancel-btn">${t("action.cancel")}</button>
        <button class="btn-primary" id="chat-save-btn">${t("chat.settings_save")}</button>
      </div>
    `);
    // Wire slider ↔ number input sync.
    const tempSlider = document.getElementById("chat-temp-slider");
    const tempInput = document.getElementById("chat-temp-input");
    tempSlider.addEventListener("input", () => { tempInput.value = tempSlider.value; });
    tempInput.addEventListener("input", () => {
      const v = parseFloat(tempInput.value);
      if (Number.isFinite(v)) tempSlider.value = Math.max(0, Math.min(2, v));
    });
    const maxSlider = document.getElementById("chat-max-slider");
    const maxInput = document.getElementById("chat-max-input");
    maxSlider.addEventListener("input", () => { maxInput.value = maxSlider.value; });
    maxInput.addEventListener("input", () => {
      const v = parseInt(maxInput.value, 10);
      if (Number.isFinite(v) && v > 0) maxSlider.value = Math.max(1024, Math.min(131072, v));
    });

    document.getElementById("chat-cancel-btn").addEventListener("click", hideModal);
    document.getElementById("chat-save-btn").addEventListener("click", () => {
      const prompt = document.getElementById("chat-prompt-input").value;
      if (prompt && prompt.trim()) localStorage.setItem(CHAT_PROMPT_STORAGE, prompt);
      else localStorage.removeItem(CHAT_PROMPT_STORAGE);
      const temp = parseFloat(tempInput.value);
      if (Number.isFinite(temp) && temp >= 0 && temp <= 2) {
        localStorage.setItem(CHAT_TEMPERATURE_STORAGE, String(temp));
      }
      const max = parseInt(maxInput.value, 10);
      if (Number.isFinite(max) && max > 0) {
        localStorage.setItem(CHAT_MAX_TOKENS_STORAGE, String(max));
      }
      const filter = document.getElementById("chat-filter-checkbox").checked;
      localStorage.setItem(CHAT_TOOL_FILTER_STORAGE, filter ? "1" : "0");
      hideModal();
      updateParamChip();
      // Re-render existing assistant bubbles since filter toggle changes display.
      renderChatHistory();
      showToast(t("chat.settings_saved"));
    });
    document.getElementById("chat-reset-btn").addEventListener("click", () => {
      localStorage.removeItem(CHAT_PROMPT_STORAGE);
      localStorage.removeItem(CHAT_TEMPERATURE_STORAGE);
      localStorage.removeItem(CHAT_MAX_TOKENS_STORAGE);
      localStorage.removeItem(CHAT_TOOL_FILTER_STORAGE);
      document.getElementById("chat-prompt-input").value = "";
      tempSlider.value = DEFAULT_TEMPERATURE; tempInput.value = DEFAULT_TEMPERATURE;
      maxSlider.value = DEFAULT_MAX_TOKENS; maxInput.value = DEFAULT_MAX_TOKENS;
      document.getElementById("chat-filter-checkbox").checked = true;
      showToast(t("chat.settings_reset_done"));
    });
    document.getElementById("chat-clear-history-btn").addEventListener("click", () => {
      if (!confirm(t("chat.confirm_clear_history"))) return;
      clearChatHistory();
      renderChatHistory();
      hideModal();
      showToast(t("chat.history_cleared"));
    });
  }


  async function loadUserLogs(page) {
    if (page !== undefined) userLogsPage = page;
    const wrap = document.getElementById("user-logs-table-wrap");
    if (!wrap) return;
    try {
      const data = await api(`/user/logs?page=${userLogsPage}&per_page=50`);
      renderUserLogsTable(data.logs || []);
      renderUserLogsPagination(data);
    } catch (err) {
      wrap.innerHTML = `<p class="error-msg">${t("logs.failed", { message: esc(err.message) })}</p>`;
    }
  }

  function renderUserLogsTable(logs) {
    const wrap = document.getElementById("user-logs-table-wrap");
    if (logs.length === 0) {
      wrap.innerHTML = "<p>" + t("logs.user_empty") + "</p>";
      return;
    }
    wrap.innerHTML = `<table>
      <tr><th>${t("logs.col.time")}</th><th>${t("logs.col.ip")}</th><th>${t("logs.col.model")}</th><th>${t("logs.col.path")}</th><th>${t("logs.col.status")}</th><th>${t("logs.col.stream")}</th><th class="num">${t("logs.col.in_out")}</th><th class="num">${t("logs.col.prefix_hit_rate")}</th><th class="num">${t("logs.col.duration")}</th><th class="num">${t("logs.col.queue_wait")}</th><th>${t("logs.col.error")}</th></tr>
      ${logs.map((l) => {
        // Prefix hit rate = cached_tokens / input_tokens * 100, truncated to
        // 1 decimal and capped at 99.9 (no rounding to 100%). "-" if missing.
        var pct = (l.cached_tokens != null && l.input_tokens > 0)
          ? fmtPrefixHit(l.cached_tokens / l.input_tokens * 100)
          : "-";
        var kvCell = '<span class="mono">' + esc(pct) + "</span>";
        var inOutCell = (l.input_tokens != null || l.output_tokens != null)
          ? formatNumber(l.input_tokens) + " / " + formatNumber(l.output_tokens)
          : "- / -";
        return `<tr>
        <td class="mono">${formatTimestamp(l.created_at)}</td>
        <td class="mono">${esc(l.client_ip || "-")}</td>
        <td class="mono">${esc(l.model)}</td>
        <td class="mono">${esc(l.api_path)}</td>
        <td>${l.status_code >= 400 ? '<span style="color:var(--danger)">' + l.status_code + '</span>' : l.status_code}</td>
        <td>${l.is_stream ? t("common.yes") : t("common.no")}</td>
        <td class="mono num">${inOutCell}</td>
        <td class="mono num">${kvCell}</td>
        <td class="num">${l.duration_ms != null ? l.duration_ms + "ms" : "-"}</td>
        <td class="num">${l.queue_wait_ms != null ? l.queue_wait_ms + "ms" : "-"}</td>
        <td>${l.error_message ? '<span style="color:var(--danger)" title="' + esc(l.error_message) + '">' + esc((l.error_type || "").substring(0, 20)) + '</span>' : "-"}</td>
      </tr>`}).join("")}
    </table>`;
  }

  function renderUserLogsPagination(data) {
    const el = document.getElementById("user-logs-pagination");
    if (!el) return;
    // total is a bounded exact count (min(real, 50k)); append "+" when the
    // cap was hit. has_next (row probe) still enables ">" beyond the cap.
    const suffix = data.total_capped ? "+" : "";
    const pages = Math.ceil((data.total || 0) / (data.per_page || 50));
    if (pages <= 1 && !data.has_next) { el.innerHTML = ""; return; }
    el.innerHTML = `
      <button ${data.page <= 1 ? "disabled" : ""} onclick="window._loadUserLogsPage(${data.page - 1})">&lt;</button>
      <span>${t("common.page_of", { page: data.page, total: Math.max(1, pages) + suffix, count: data.total + suffix, unit: t("logs.title") })}</span>
      <button ${!data.has_next ? "disabled" : ""} onclick="window._loadUserLogsPage(${data.page + 1})">&gt;</button>
    `;
  }

  window._loadUserLogsPage = (p) => loadUserLogs(p);
  async function loadUserData() {
    // Each panel is fetched independently so a single failing endpoint
    // (e.g. /user/usage throwing on a stale limiter state) doesn't strand
    // the other two panels in their initial "Loading..." state.
    try {
      const plan = await api("/user/plan");
      renderPlan(plan);
    } catch (err) {
      console.error("Failed to load user plan:", err);
      const el = document.getElementById("plan-info");
      if (el) el.innerHTML = '<p class="error">' + esc(String(err)) + '</p>';
    }
    try {
      const usage = await api("/user/usage");
      renderUsage(usage);
    } catch (err) {
      console.error("Failed to load user usage:", err);
      const el = document.getElementById("usage-info");
      if (el) el.innerHTML = '<p class="error">' + esc(String(err)) + '</p>';
    }
    try {
      const keyInfo = await api("/user/key-info");
      renderTokenInfo(keyInfo);
      renderKeyInfo(keyInfo);
    } catch (err) {
      console.error("Failed to load key info:", err);
      const el = document.getElementById("key-info");
      if (el) el.innerHTML = '<p class="error">' + esc(String(err)) + '</p>';
      const tEl = document.getElementById("token-info");
      if (tEl) tEl.innerHTML = '<p class="error">' + esc(String(err)) + '</p>';
    }
  }

  function renderPlan(plan) {
    const el = document.getElementById("plan-info");
    if (!plan.plan_name) {
      // Backend distinguishes "no assignment row" (None → falls back to
      // default_plan at runtime, surfaced above as plan_name=...default's
      // name) from "explicit no-plan" (Some(None) → opts out of plan-based
      // limits, no default fallback). Show a distinct label for the latter
      // so users know they actively chose no plan, not "default applied".
      const label = plan.is_explicit_no_plan
        ? t("keys.plan.no_plan")
        : t("plans.using_default");
      el.innerHTML = "<p>" + label + "</p>";
      return;
    }
    const limits = [];
    if (plan.concurrency_limit) limits.push(t("plan.limits.concurrency", { n: plan.concurrency_limit }));
    if (plan.total_token_limit) limits.push(t("plan.limits.total_token", { n: plan.total_token_limit }));
    if (plan.total_cost_limit != null) limits.push(t("plan.limits.total_cost", { n: plan.total_cost_limit }));
    // RPM/TPM are no longer separate fields — the backend folds them into
    // window_limits' 60s counts / 60s tokens entries via effective_limits().
    // Rendering them here would either show "undefined 请求/1min" (field gone)
    // or duplicate the 60s line that the forEach below already emits.
    (plan.window_limits || []).forEach((raw) => {
      const w = normalizeWindowLimit(raw);
      if (!w) return;
      const parts = [];
      if (w.counts != null) parts.push(t("plan.dim.counts", { n: w.counts }));
      if (w.tokens != null) parts.push(t("plan.dim.tokens", { n: w.tokens }));
      if (w.costs != null) parts.push(t("plan.dim.costs", { n: w.costs }));
      if (parts.length) limits.push(t("plan.limits.window", { dims: parts.join(" / "), duration: formatDuration(w.window_secs) }));
    });
    el.innerHTML = `
      <div class="plan-card">
        <div class="plan-name-badge">${esc(plan.plan_name)}</div>
        <div class="plan-limits">${limits.map((l) => `<div class="plan-limit-row">${esc(l)}</div>`).join("") || `<div class="muted">${esc(t("common.unlimited"))}</div>`}</div>
      </div>
    `;
  }

  function renderUsage(usage) {
    const el = document.getElementById("usage-info");
    let html = '<div class="usage-grid">';

    // Concurrency card
    const concLimit = usage.concurrency_limit;
    const concCount = usage.concurrency || 0;
    if (concLimit != null) {
      const pct = concLimit > 0 ? Math.min(100, (concCount / concLimit) * 100) : 0;
      html += `<div class="usage-limit-card">
        <div class="usage-limit-title">${t("req.concurrency")}</div>
        <div class="usage-limit-count">${concCount} / ${concLimit}</div>
        <div class="progress-bar"><div class="progress-fill ${pct >= 90 ? "danger" : pct >= 70 ? "warn" : ""}" style="width:${pct}%"></div></div>
        <div class="usage-limit-reset">${t("req.simultaneous")}</div>
      </div>`;
    } else {
      html += `<div class="usage-limit-card">
        <div class="usage-limit-title">${t("req.concurrency")}</div>
        <div class="usage-limit-count">${concCount}</div>
        <div class="usage-limit-reset">${t("common.unlimited")}</div>
      </div>`;
    }

    // Window cards: one per window_secs. Each card holds multi-dim progress
    // bars (counts / tokens / costs — whichever the plan configured).
    if (!usage.windows || usage.windows.length === 0) {
      html += '<div class="usage-limit-card usage-limit-wide"><div class="usage-limit-title">' +
        t("req.rate_limits") + '</div><div class="usage-limit-reset">' +
        t("req.no_active_windows") + '</div></div>';
    } else {
      usage.windows.forEach((w) => {
        const isRpm = w.window_secs === 60;
        const label = isRpm ? "RPM (60s)" : t("plan.window_limit_label", { duration: formatDuration(w.window_secs) });
        const remaining = w.remaining_secs || 0;
        const dims = w.dims || {};
        const dimKeys = ["counts", "tokens", "costs"].filter((k) => dims[k]);
        if (dimKeys.length === 0) return; // nothing configured, skip

        let dimHtml = "";
        dimKeys.forEach((k) => {
          const d = dims[k];
          let cur, limit, display;
          if (k === "costs") {
            cur = Number(d.current_micros || 0);
            limit = Number(d.limit_micros || 0);
            display = "¥" + (d.current || "0") + " / " + (limit > 0 ? "¥" + (d.limit || "0") : t("common.unlimited"));
          } else {
            cur = Number(d.current || 0);
            limit = Number(d.limit || 0);
            display = formatNumber(cur) + " / " + (limit > 0 ? formatNumber(limit) : t("common.unlimited"));
          }
          const pct = limit > 0 ? Math.min(100, (cur / limit) * 100) : 0;
          const cls = pct >= 90 ? "danger" : pct >= 70 ? "warn" : "";
          dimHtml += `
            <div class="dim-row">
              <span class="dim-label">${esc(t("plan.dim." + k))}</span>
              <div class="progress-bar"><div class="progress-fill ${cls}" style="width:${pct}%"></div></div>
              <span class="dim-value">${esc(display)}</span>
            </div>`;
        });

        html += `<div class="usage-limit-card usage-limit-wide">
          <div class="usage-limit-title">${esc(label)}</div>
          ${dimHtml}
          <div class="usage-limit-reset">${t("req.resets_in", { time: formatCountdown(remaining) })}</div>
        </div>`;
      });
    }

    // Cumulative card (if plan has any total_*_limit or any cumulative usage > 0).
    const c = usage.cumulative || {};
    const hasCumLimit = c.total_token_limit != null || c.total_cost_limit != null;
    const hasCumUsage = (c.total_tokens || 0) > 0 || (c.total_cost_micros || 0) > 0;
    if (hasCumLimit || hasCumUsage) {
      let dimHtml = "";
      if (c.total_token_limit != null) {
        const cur = Number(c.total_tokens || 0);
        const limit = Number(c.total_token_limit);
        const pct = limit > 0 ? Math.min(100, (cur / limit) * 100) : 0;
        const cls = pct >= 90 ? "danger" : pct >= 70 ? "warn" : "";
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.total_tokens"))}</span>
            <div class="progress-bar"><div class="progress-fill ${cls}" style="width:${pct}%"></div></div>
            <span class="dim-value">${formatNumber(cur)} / ${formatNumber(limit)}</span>
          </div>`;
      } else if ((c.total_tokens || 0) > 0) {
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.total_tokens"))}</span>
            <div class="dim-value">${formatNumber(c.total_tokens)}</div>
          </div>`;
      }
      if (c.total_cost_limit != null) {
        const cur = Number(c.total_cost_micros || 0);
        const limitMicros = Math.round(Number(c.total_cost_limit) * 1_000_000);
        const pct = limitMicros > 0 ? Math.min(100, (cur / limitMicros) * 100) : 0;
        const cls = pct >= 90 ? "danger" : pct >= 70 ? "warn" : "";
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.total_cost"))}</span>
            <div class="progress-bar"><div class="progress-fill ${cls}" style="width:${pct}%"></div></div>
            <span class="dim-value">$${esc(c.total_cost || "0")} / $${esc(c.total_cost_limit)}</span>
          </div>`;
      } else if ((c.total_cost_micros || 0) > 0) {
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.total_cost"))}</span>
            <div class="dim-value">$${esc(c.total_cost || "0")}</div>
          </div>`;
      }
      // Cost breakdown (cached / non-cached / output). Only show when the
      // relevant component is non-zero — keeps the card minimal for fresh keys.
      if ((c.regular_input_cost_micros || 0) > 0) {
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.regular_input_cost"))}</span>
            <div class="dim-value">¥${esc(c.regular_input_cost || "0")}</div>
          </div>`;
      }
      if ((c.cached_input_cost_micros || 0) > 0) {
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.cached_input_cost"))}</span>
            <div class="dim-value">¥${esc(c.cached_input_cost || "0")}</div>
          </div>`;
      }
      if ((c.output_cost_micros || 0) > 0) {
        dimHtml += `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim.output_cost"))}</span>
            <div class="dim-value">¥${esc(c.output_cost || "0")}</div>
          </div>`;
      }
      if (dimHtml) {
        html += `<div class="usage-limit-card usage-limit-wide">
          <div class="usage-limit-title">${esc(t("plan.cumulative_title"))}</div>
          ${dimHtml}
        </div>`;
      }
    }

    html += '</div>';
    el.innerHTML = html;
  }

  function renderTokenInfo(info) {
    const el = document.getElementById("token-info");
    const input = info.total_input_tokens;
    const output = info.total_output_tokens;
    // If both are null the SpendLogs table doesn't exist — hide the card.
    if (input == null && output == null) {
      el.innerHTML = '<p style="color:var(--text3)">' + t("token.usage_unavailable") + '</p>';
      return;
    }
    const total = (input || 0) + (output || 0);
    const inputPct = total > 0 ? ((input || 0) / total * 100).toFixed(1) : 0;
    const outputPct = total > 0 ? ((output || 0) / total * 100).toFixed(1) : 0;
    el.innerHTML = `
      <div class="token-stats">
        <div class="token-stat">
          <div class="token-stat-label">${t("token.input")}</div>
          <div class="token-stat-value">${formatNumber(input || 0)}</div>
          <div class="token-stat-pct">${inputPct}%</div>
        </div>
        <div class="token-stat">
          <div class="token-stat-label">${t("token.output")}</div>
          <div class="token-stat-value">${formatNumber(output || 0)}</div>
          <div class="token-stat-pct">${outputPct}%</div>
        </div>
        <div class="token-stat token-stat-total">
          <div class="token-stat-label">${t("token.total")}</div>
          <div class="token-stat-value">${formatNumber(total)}</div>
        </div>
      </div>
    `;
  }

  function renderKeyInfo(info) {
    const el = document.getElementById("key-info");
    if (info.error) { el.innerHTML = `<p>${esc(info.error)}</p>`; return; }
    const rows = [
      [t("keyinfo.alias"), info.key_alias || "-"],
      [t("keyinfo.token"), info.token_prefix],
      [t("keyinfo.name"), info.key_name || "-"],
      [t("keyinfo.spend"), fmtCost(info.spend)],
      [t("keyinfo.max_budget"), info.max_budget != null ? fmtCost(info.max_budget) : t("common.unlimited")],
      [t("keyinfo.blocked"), info.blocked ? t("common.yes") : t("common.no")],
      [t("keyinfo.expires"), info.expires || t("common.never")],
      [t("keyinfo.created"), info.created_at || "-"],
    ];
    el.innerHTML = `<table>${rows.map(([k, v]) => `<tr><td>${esc(k)}</td><td>${esc(String(v))}</td></tr>`).join("")}</table>`;
  }

  function startUsageRefresh() {
    clearUsageRefresh();
    loadRequestStatus();
    usageRefreshTimer = setInterval(async () => {
      try {
        const usage = await api("/user/usage");
        renderUsage(usage);
      } catch {}
      loadRequestStatus();
    }, 5000);
  }

  function clearUsageRefresh() {
    if (usageRefreshTimer) { clearInterval(usageRefreshTimer); usageRefreshTimer = null; }
  }

  // ── Request Status (queue waiting info) ───────────────
  async function loadRequestStatus() {
    try {
      const data = await api("/user/request-status");
      renderRequestStatus(data.requests || []);
    } catch {
      const el = document.getElementById("request-status-info");
      if (el) el.innerHTML = '<p style="color:var(--text3)">' + t("user.usage.no_active") + '</p>';
    }
  }

  function renderRequestStatus(requests) {
    const el = document.getElementById("request-status-info");
    if (!el) return;
    if (requests.length === 0) {
      el.innerHTML = '<p style="color:var(--text3)">' + t("user.usage.no_active") + '</p>';
      return;
    }
    el.innerHTML = '<table class="data-table"><thead><tr>' +
      '<th>' + t("logs.col.model") + '</th><th>' + t("logs.col.status") + '</th><th>' + t("logs.col.detail") + '</th><th>' + t("logs.col.total_wait") + '</th>' +
      '</tr></thead><tbody>' +
      requests.map(function (r) {
        var statusBadge = r.status === "waiting"
          ? '<span class="badge badge-blocked">' + t("status.waiting") + '</span>'
          : '<span class="badge badge-active">' + t("status.processing") + '</span>';
        var detail;
        if (r.status === "waiting") {
          detail = t("req.waiting_detail", { ahead: (r.ahead || 0) });
        } else {
          var ps = (r.processing_secs || 0);
          var timeStr = ps < 60 ? ps.toFixed(1) + 's' : (ps / 60).toFixed(1) + 'min';
          detail = t("req.processing_detail", { time: timeStr, parallel: (r.parallel_count || 0) });
        }
        var waitStr = r.wait_time_secs < 60
          ? r.wait_time_secs.toFixed(1) + 's'
          : (r.wait_time_secs / 60).toFixed(1) + 'min';
        var vipTag = r.is_vip ? ' <span class="badge badge-vip" style="font-size:0.75em">VIP</span>' : '';
        return '<tr>' +
          '<td class="mono">' + esc(r.model) + vipTag + '</td>' +
          '<td>' + statusBadge + '</td>' +
          '<td>' + esc(detail) + '</td>' +
          '<td>' + waitStr + '</td>' +
          '</tr>';
      }).join('') +
      '</tbody></table>';
  }

  // ── Admin: Plans ──────────────────────────────────────
  async function loadPlans() {
    try {
      const data = await api("/admin/plans");
      const plans = data.plans || [];
      renderPlansSummary(plans);
      renderPlansTable(plans);
    } catch {}
  }

  // Totals strip above the plans table — same shape as the reference's
  // plan summary: count + Σ of the numeric cap columns.
  function renderPlansSummary(plans) {
    const wrap = document.getElementById("plans-summary-wrap");
    if (!wrap) return;
    const teamN = plans.filter((p) => p.type === "team").length;
    let tokens = 0, cost = 0;
    plans.forEach((p) => {
      if (p.total_token_limit != null && Number(p.total_token_limit) > 0) tokens += Number(p.total_token_limit);
      if (p.total_cost_limit != null && Number(p.total_cost_limit) > 0) cost += Number(p.total_cost_limit);
    });
    const fmtCompact = (v) =>
      v >= 1e9 ? (v / 1e9).toFixed(1) + "B" : v >= 1e6 ? (v / 1e6).toFixed(1) + "M" : v >= 1e3 ? (v / 1e3).toFixed(1) + "K" : String(v);
    const cards = [
      {
        key: "count", value: String(plans.length),
        foot: t("plans.summary.count_foot", { key: plans.length - teamN, team: teamN }),
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3 3 7.5v9L12 21l9-4.5v-9L12 3Z"/><path d="M3 7.5l9 4.5 9-4.5"/><path d="M12 12v9"/></svg>',
      },
      {
        key: "tokens", value: fmtCompact(tokens), title: tokens.toLocaleString(),
        foot: t("plans.summary.tokens_foot"),
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="6" rx="8" ry="3"/><path d="M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6"/><path d="M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3"/></svg>',
      },
      {
        key: "cost", value: "¥" + (cost >= 1e4 ? fmtCompact(cost) : cost.toLocaleString()),
        title: "¥" + cost.toLocaleString(),
        foot: t("plans.summary.cost_foot"),
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M20 12a8 8 0 1 1-16 0 8 8 0 0 1 16 0Z"/><path d="M8.5 6.5 12 12l3.5-5.5"/><path d="M8.5 12h7M8.5 15h7M12 12v6"/></svg>',
      },
    ];
    wrap.innerHTML = cards.map((c, i) =>
      '<section class="ps-card ps-card-' + ["blue", "violet", "orange"][i] + '">' +
        '<div class="ps-card-main"><span>' + esc(t("plans.summary." + c.key)) + '</span>' +
        '<strong title="' + esc(c.title || c.value) + '">' + esc(c.value) + "</strong></div>" +
        '<div class="ps-card-icon" aria-hidden="true">' + c.icon + "</div>" +
        "<small>" + esc(c.foot) + "</small>" +
      "</section>"
    ).join("");
  }

  function renderPlansTable(plans) {
    const wrap = document.getElementById("plans-table-wrap");
    if (plans.length === 0) { wrap.innerHTML = "<p>" + t("plans.empty") + "</p>"; return; }
    const fmtOptInt = (v) => (v == null ? "-" : Number(v).toLocaleString());
    const fmtOptCost = (v) => (v == null ? "-" : "¥" + String(v));
    const fmtSchedule = (slots) => {
      if (!Array.isArray(slots) || slots.length === 0) return "-";
      return slots.map((s) => esc(s.hours || "")).join(", ");
    };
    wrap.innerHTML = `<table>
      <tr>
        <th>${t("plans.col.name")}</th>
        <th>${t("plans.col.type")}</th>
        <th class="num">${t("plans.col.concurrent")}</th>
        <th class="num">${t("plans.col.rpm")}</th>
        <th class="num">${t("plans.col.tpm")}</th>
        <th>${t("plans.col.windows")}</th>
        <th class="num">${t("plans.col.total_token")}</th>
        <th class="num">${t("plans.col.total_cost")}</th>
        <th>${t("plans.col.member_plan")}</th>
        <th>${t("plans.col.schedule")}</th>
        <th>${t("plans.col.actions")}</th>
      </tr>
      ${plans.map((p) => {
        const wlSummary = (p.window_limits || [])
          .map((raw) => {
            const w = normalizeWindowLimit(raw);
            if (!w) return null;
            const dims = [];
            if (w.counts != null) dims.push(t("plan.dim.counts", { n: w.counts }));
            if (w.tokens != null) dims.push(t("plan.dim.tokens", { n: w.tokens }));
            if (w.costs != null) dims.push(t("plan.dim.costs", { n: w.costs }));
            return dims.length ? dims.join("/") + " / " + formatDuration(w.window_secs) : null;
          })
          .filter(Boolean)
          .join(", ");
        const typeLabel = p.type === "team" ? t("plans.type.team") : t("plans.type.key");
        return `<tr>
          <td><strong>${esc(p.name)}</strong></td>
          <td>${esc(typeLabel)}</td>
          <td class="num">${fmtOptInt(p.concurrency_limit)}</td>
          <td class="num">${fmtOptInt(p.rpm_limit)}</td>
          <td class="num">${fmtOptInt(p.tpm_limit)}</td>
          <td>${wlSummary || "-"}</td>
          <td class="num">${fmtOptInt(p.total_token_limit)}</td>
          <td class="num">${fmtOptCost(p.total_cost_limit)}</td>
          <td>${p.member_plan ? esc(p.member_plan) : "-"}</td>
          <td>${fmtSchedule(p.schedule)}</td>
          <td>
            <button class="btn-small" onclick="window._editPlan('${esc(p.name)}')">${t("action.edit")}</button>
            <button class="btn-danger" onclick="window._deletePlan('${esc(p.name)}')">${t("action.delete")}</button>
          </td>
        </tr>`;
      }).join("")}
    </table>`;
  }

  window._deletePlan = async (name) => {
    await api(`/admin/plans/${encodeURIComponent(name)}`, { method: "DELETE" });
    loadPlans();
  };


  // ── Admin: Keys ───────────────────────────────────────
  let keysPage = 1;
  let keysSearch = "";
  let keysSearchTimer = null;
  let keysVipOnly = false;
  let keysPlanFilter = "";  // "" = all, "unassigned"/"none" = follows default, "no_plan" = explicit no-plan, otherwise plan name
  let keysDataCache = [];
  let keysLoadToken = 0;

  function setupKeysSearch() {
    const el = document.getElementById("keys-search");
    if (el) {
      el.value = keysSearch;
      el.addEventListener("input", () => {
        clearTimeout(keysSearchTimer);
        keysSearchTimer = setTimeout(() => {
          keysSearch = el.value.trim();
          keysPage = 1;
          loadKeys();
        }, 300);
      });
    }
    // Plan filter dropdown: populated lazily on first focus / section show,
    // since plans may be added or removed via the Plans page.
    const planSel = document.getElementById("keys-plan-filter");
    if (planSel) {
      refreshKeysPlanFilterOptions(planSel);
      planSel.addEventListener("change", () => {
        keysPlanFilter = planSel.value;
        keysPage = 1;
        loadKeys();
      });
    }
  }

  // Rebuild the dropdown's <option> list. Preserves the current selection when
  // possible — falls back to "all" if the selected plan no longer exists.
  function refreshKeysPlanFilterOptions(sel) {
    getPlanNames().then((names) => {
      const opts = [`<option value="">${t("keys.plan_filter.all")}</option>`]
        .concat([`<option value="unassigned" ${keysPlanFilter === "unassigned" ? "selected" : ""}>${t("keys.plan_filter.unassigned")}</option>`])
        .concat([`<option value="no_plan" ${keysPlanFilter === "no_plan" ? "selected" : ""}>${t("keys.plan_filter.no_plan")}</option>`])
        .concat(names.map((n) => `<option value="${esc(n)}" ${keysPlanFilter === n ? "selected" : ""}>${esc(n)}</option>`));
      sel.innerHTML = opts.join("");
      // Drop stale selection (plan deleted on Plans page). Legacy "none" maps
      // to "unassigned" now — silently migrate.
      if (keysPlanFilter === "none") keysPlanFilter = "unassigned";
      const stillExists = keysPlanFilter === "" || keysPlanFilter === "unassigned" || keysPlanFilter === "no_plan" || names.includes(keysPlanFilter);
      if (!stillExists) {
        keysPlanFilter = "";
        sel.value = "";
        // Reload with the visible filter and invalidate any in-flight query
        // that still carries the removed plan.
        loadKeys(1);
      } else {
        sel.value = keysPlanFilter;
      }
    });
  }

  async function loadKeys(page) {
    if (page !== undefined) keysPage = page;
    const myToken = ++keysLoadToken;
    try {
      // Snapshot the query before awaiting the prompt-log request.
      let url = `/admin/keys?page=${keysPage}&per_page=50`;
      if (keysSearch) url += `&search=${encodeURIComponent(keysSearch)}`;
      if (keysVipOnly) url += "&vip_only=true";
      if (keysPlanFilter) url += `&plan=${encodeURIComponent(keysPlanFilter)}`;
      // Load prompt log excluded keys list.
      let excludedKeys = [];
      try {
        const plData = await api("/admin/prompt-log/status");
        excludedKeys = plData.excluded_keys || [];
      } catch { /* Prompt-log status is optional for listing keys. */ }
      if (myToken !== keysLoadToken) return;
      const data = await api(url);
      if (myToken !== keysLoadToken) return;
      // Summary is fleet-wide (backend computes it before search/VIP/plan
      // filters) — it must not flicker when the user narrows the table.
      // Publish the edit metadata and rows only for the latest load.
      window._promptLogExcludedKeys = excludedKeys;
      keysDataCache = data.keys || [];
      renderKeysSummary(data.summary);
      renderKeysTable(keysDataCache);
      renderKeysPagination(data);
    } catch (err) {
      if (myToken !== keysLoadToken) return;
      const wrap = document.getElementById("keys-table-wrap");
      if (wrap) wrap.innerHTML = `<p class="error-msg">${t("common.failed_to_load", { what: t("keys.title"), message: esc(err.message) })}</p>`;
      console.error("loadKeys error:", err);
    }
  }

  // Totals strip above the keys table — same ps-card shape as the plans
  // summary. Data comes from the backend `summary` object (fleet-wide, not
  // filtered-view totals).
  function renderKeysSummary(s) {
    const wrap = document.getElementById("keys-summary-wrap");
    if (!wrap) return;
    if (!s) { wrap.innerHTML = ""; return; }
    const fmtCompact = (v) =>
      v >= 1e9 ? (v / 1e9).toFixed(1) + "B" : v >= 1e6 ? (v / 1e6).toFixed(1) + "M" : v >= 1e3 ? (v / 1e3).toFixed(1) + "K" : String(v);
    const spend = Number(s.spend_sum || 0);
    const cards = [
      {
        key: "total", value: String(s.total ?? 0), title: String(s.total ?? 0),
        foot: t("keys.summary.total_foot", { active: s.active ?? 0, blocked: s.blocked ?? 0, expired: s.expired ?? 0, vip: s.vip ?? 0 }),
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M14 7a4 4 0 1 1-5.7 5.7L3.5 17.5v3h3l.8-.8v-2h2v-2h2l1-1A4 4 0 0 1 14 7Z"/></svg>',
      },
      {
        key: "spend", value: "¥" + (spend >= 1e4 ? fmtCompact(spend) : spend.toLocaleString(undefined, { maximumFractionDigits: 2 })),
        title: "¥" + spend.toLocaleString(undefined, { maximumFractionDigits: 2 }),
        foot: t("keys.summary.spend_foot"),
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M20 12a8 8 0 1 1-16 0 8 8 0 0 1 16 0Z"/><path d="M8.5 6.5 12 12l3.5-5.5"/><path d="M8.5 12h7M8.5 15h7M12 12v6"/></svg>',
      },
      {
        key: "limited", value: String(s.limited_now ?? 0), title: String(s.limited_now ?? 0),
        foot: t("keys.summary.limited_foot", { window: s.limited_by_window ?? 0, total: s.limited_by_total ?? 0, budget: s.limited_by_budget ?? 0 }),
        clickable: true,
        icon: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z"/><path d="M12 9v4M12 17h.01"/></svg>',
      },
    ];
    wrap.innerHTML = cards.map((c, i) => {
      const attrs = c.clickable
        ? ' role="button" tabindex="0" onclick="window._openLimitedKeysModal()" onkeydown="if(event.key===\'Enter\'||event.key===\' \'){event.preventDefault();window._openLimitedKeysModal();}"'
        : "";
      return '<section class="ps-card ps-card-' + ["blue", "violet", "orange"][i] + (c.clickable ? " ps-card-clickable" : "") + '"' + attrs + ">" +
        '<div class="ps-card-main"><span>' + esc(t("keys.summary." + c.key)) + '</span>' +
        '<strong title="' + esc(c.title || c.value) + '">' + esc(c.value) + "</strong></div>" +
        '<div class="ps-card-icon" aria-hidden="true">' + c.icon + "</div>" +
        "<small>" + esc(c.foot) + "</small>" +
      "</section>";
    }).join("");
  }

  // Render the plan cell for a key row. Three kinds:
  //   - "default" → no DB row; runtime follows default_plan. Show effective
  //                 plan name with a muted "(默认)" suffix badge.
  //   - "no_plan" → row with plan_name IS NULL; runtime does NOT fall back.
  //                 Show "无套餐" with a "兜底" badge.
  //   - "plan"    → explicit plan name. Show the name plain.
  function renderKeyPlanCell(k) {
    const kind = k.plan_assignment_kind || (k.plan_name ? "plan" : "default");
    if (kind === "no_plan") {
      return `<span class="badge badge-plan-no-plan">${t("keys.plan.no_plan")}</span> <span class="muted" style="font-size:11px">${t("keys.plan.fallback_hint")}</span>`;
    }
    if (kind === "default") {
      if (!k.plan_name) {
        // No default_plan configured either — effectively unbounded.
        return `<span class="muted">-</span>`;
      }
      return `${esc(k.plan_name)} <span class="badge badge-plan-default">${t("keys.plan.default_suffix")}</span>`;
    }
    return esc(k.plan_name || "-");
  }

  function renderKeysTable(keys) {
    const wrap = document.getElementById("keys-table-wrap");
    if (keys.length === 0) { wrap.innerHTML = "<p>" + t("keys.empty") + "</p>"; return; }
    const fmtTokens = (n) => {
      const v = Number(n) || 0;
      if (v >= 1e9) return (v / 1e9).toFixed(2) + "B";
      if (v >= 1e6) return (v / 1e6).toFixed(2) + "M";
      if (v >= 1e3) return (v / 1e3).toFixed(2) + "K";
      return String(v);
    };
    wrap.innerHTML = `<table>
      <tr><th>${t("keys.col.token")}</th><th>${t("keys.col.alias")}</th><th>${t("keys.col.user")}</th><th>${t("keys.col.plan")}</th><th class="num">${t("keys.col.usage")}</th><th class="num">${t("keys.col.spend")}</th><th class="num">${t("keys.col.budget")}</th><th>${t("keys.col.status")}</th><th>${t("keys.col.actions")}</th></tr>
      ${keys.map((k) => `<tr>
        <td class="mono">${esc(k.token_prefix)}</td>
        <td>${esc(k.key_alias || "-")}${k.key_prefix ? ' <span class="badge badge-prefix">' + esc(k.key_prefix) + "</span>" : ""}${k.tag ? ' <span class="badge badge-tag">' + esc(k.tag) + "</span>" : ""}</td>
        <td>${esc(k.user_id || "-")}</td>
        <td>${renderKeyPlanCell(k)}</td>
        <td class="num">${k.usage_count == null
              ? '<span class="mono">-/-/-</span>'
              : `<span class="mono">${k.usage_count}/${fmtTokens(k.usage_tokens)}/${fmtCost(k.usage_cost)}</span><br><span class="muted" style="font-size:11px">${esc(usageScopeLabel(k.usage_scope, k.usage_model, k.usage_window_secs))} · ${formatCountdown(k.usage_reset_secs || 0)}</span>`}</td>
        <td class="num">${fmtCost(k.spend)}</td>
        <td class="num">${k.max_budget > 0
              ? `<span title="${esc(k.budget_scope || "lifetime")}">${fmtCost(k.budget_period_spend != null ? k.budget_period_spend : k.spend)} / $${k.max_budget}</span>`
              : "-"}</td>
        <td>${k.blocked
              ? '<span style="color:var(--danger)">' + t("status.blocked") + '</span>'
              : (k.metadata && k.metadata.vip === true)
                ? '<span class="badge badge-vip">' + t("status.active_vip") + '</span>'
                : t("status.active")}</td>
        <td>
          <button class="btn-small" onclick="window._editKey('${esc(k.token_hash)}')">${t("action.edit")}</button>
          <button class="btn-small" onclick="window._resetKeyLimits('${esc(k.token_hash)}')">${t("action.reset_limits")}</button>
          ${k.blocked
            ? `<button class="btn-small" onclick="window._unblockKey('${esc(k.token_hash)}')">${t("action.unblock")}</button>`
            : `<button class="btn-danger" onclick="window._blockKey('${esc(k.token_hash)}')">${t("action.block")}</button>`}
          <button class="btn-danger btn-small" onclick="window._deleteKey('${esc(k.token_hash)}','${esc(k.key_alias || k.token_prefix || "")}')">${t("action.delete")}</button>
        </td>
      </tr>`).join("")}
    </table>`;
  }

  function renderKeysPagination(data) {
    const el = document.getElementById("keys-pagination");
    const pages = Math.ceil((data.total || 0) / (data.per_page || 50));
    if (pages <= 1) { el.innerHTML = ""; return; }
    el.innerHTML = `
      <button ${data.page <= 1 ? "disabled" : ""} onclick="window._loadKeysPage(${data.page - 1})">&lt;</button>
      <span>${t("common.page_of", { page: data.page, total: pages, count: data.total, unit: t("nav.keys") })}</span>
      <button ${data.page >= pages ? "disabled" : ""} onclick="window._loadKeysPage(${data.page + 1})">&gt;</button>
    `;
  }

  window._loadKeysPage = (p) => loadKeys(p);
  window._copyText = function(btn, text) {
    const done = function() { btn.textContent = t("toast.copied"); setTimeout(function() { btn.textContent = t("action.copy"); }, 2000); };
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(done).catch(function() {
        // Fallback for non-secure contexts.
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        try { document.execCommand("copy"); } catch (e) { /* ignore */ }
        document.body.removeChild(ta);
        done();
      });
    } else {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand("copy"); } catch (e) { /* ignore */ }
      document.body.removeChild(ta);
      done();
    }
  };
  window._editKey = async (tokenHash) => {
    const key = keysDataCache.find((k) => k.token_hash === tokenHash);
    if (!key) return;
    try {
      await showEditKeyModal(key);
    } catch (err) {
      console.error("showEditKeyModal failed:", err);
      alert(t("common.error_prefix", { message: err?.message || String(err) }));
    }
  };
  window._blockKey = async (hash) => {
    await api(`/admin/keys/${encodeURIComponent(hash)}/block`, { method: "POST" });
    loadKeys();
  };
  window._unblockKey = async (hash) => {
    await api(`/admin/keys/${encodeURIComponent(hash)}/unblock`, { method: "POST" });
    loadKeys();
  };
  window._resetKeyLimits = async (hash) => {
    try {
      const r = await api(`/admin/limits/reset/${encodeURIComponent(hash)}`, { method: "POST" });
      await loadKeys();
      alert(r.message || t("alert.done"));
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message || String(err) }));
    }
  };

  // ── Limited-keys modal ────────────────────────────────
  function usageScopeLabel(scope, model, windowSecs) {
    if (!scope) return "-";
    let label;
    if (scope === "key_plan") label = t("keys.limited_modal.scope_key");
    else if (scope === "team_plan") label = t("keys.limited_modal.scope_team");
    else if (model) label = t("keys.limited_modal.scope_legacy_model", { model });
    else label = t("keys.limited_modal.scope_legacy");
    return windowSecs ? formatDuration(windowSecs) + " · " + label : label;
  }

  let limitedKeysCache = [];

  function renderLimitedKeysModal() {
    const keys = limitedKeysCache;
    const fmtTokens = (n) => {
      const v = Number(n) || 0;
      if (v >= 1e9) return (v / 1e9).toFixed(2) + "B";
      if (v >= 1e6) return (v / 1e6).toFixed(2) + "M";
      if (v >= 1e3) return (v / 1e3).toFixed(2) + "K";
      return String(v);
    };
    const reasonBadge = (r) =>
      `<span class="badge badge-limit-${esc(r)}">${esc(t("keys.limited_modal.reason_" + r))}</span>`;
    let body;
    if (!keys.length) {
      body = `<p class="muted" style="padding:12px 0">${esc(t("keys.limited_modal.empty"))}</p>`;
    } else {
      body = keys.map((k) => {
        const reasons = (k.limited_reasons || []).map(reasonBadge).join(" ");
        const rows = (k.windows || []).map((w) => {
          const scopeTxt = usageScopeLabel(w.scope, w.model, w.window_secs);
          const cntEx = w.exceeded && w.limit_counts != null && w.counts >= w.limit_counts;
          const tokEx = w.exceeded && w.limit_tokens != null && w.tokens >= w.limit_tokens;
          const costEx = w.exceeded && w.limit_cost != null && Number(w.cost) >= Number(w.limit_cost);
          return `<tr class="${w.exceeded ? "lk-row-exceeded" : ""}">
            <td>${esc(scopeTxt)}</td>
            <td class="mono">${esc(formatDuration(w.window_secs))}</td>
            <td class="num mono${cntEx ? " lk-exceeded" : ""}">${w.counts} / ${w.limit_counts != null ? w.limit_counts : "—"}</td>
            <td class="num mono${tokEx ? " lk-exceeded" : ""}">${fmtTokens(w.tokens)} / ${w.limit_tokens != null ? fmtTokens(w.limit_tokens) : "—"}</td>
            <td class="num mono${costEx ? " lk-exceeded" : ""}">${fmtCost(w.cost)} / ${w.limit_cost != null ? fmtCost(w.limit_cost) : "—"}</td>
            <td class="num mono">${esc(formatCountdown(w.remaining_secs || 0))}</td>
          </tr>`;
        }).join("");
        const windowsTable = k.windows && k.windows.length
          ? `<table class="modal-table">
              <tr><th>${t("keys.limited_modal.col_scope")}</th><th>${t("keys.limited_modal.col_window")}</th><th class="num">${t("keys.limited_modal.col_counts")}</th><th class="num">${t("keys.limited_modal.col_tokens")}</th><th class="num">${t("keys.limited_modal.col_cost")}</th><th class="num">${t("keys.limited_modal.col_reset_in")}</th></tr>
              ${rows}
            </table>`
          : "";
        let extras = "";
        const pt = k.plan_total;
        if (pt) {
          const lines = [];
          if (pt.key_token_limit != null) lines.push(`<span class="${pt.key_token_exceeded ? "lk-exceeded" : ""}">${t("keys.limited_modal.plan_total_key_tokens")} ${fmtTokens(pt.key_tokens)} / ${fmtTokens(pt.key_token_limit)}</span>`);
          if (pt.key_cost_limit != null) lines.push(`<span class="${pt.key_cost_exceeded ? "lk-exceeded" : ""}">${t("keys.limited_modal.plan_total_key_cost")} ${fmtCost(pt.key_cost)} / ${fmtCost(pt.key_cost_limit)}</span>`);
          if (pt.team_token_limit != null) lines.push(`<span class="${pt.team_token_exceeded ? "lk-exceeded" : ""}">${t("keys.limited_modal.plan_total_team_tokens")} ${fmtTokens(pt.team_tokens)} / ${fmtTokens(pt.team_token_limit)}</span>`);
          if (pt.team_cost_limit != null) lines.push(`<span class="${pt.team_cost_exceeded ? "lk-exceeded" : ""}">${t("keys.limited_modal.plan_total_team_cost")} ${fmtCost(pt.team_cost)} / ${fmtCost(pt.team_cost_limit)}</span>`);
          if (lines.length) extras += `<div class="lk-extra"><span class="muted">${t("keys.limited_modal.plan_total")}</span> ${lines.join(" · ")}</div>`;
        }
        if (k.budget) {
          extras += `<div class="lk-extra"><span class="muted">${t("keys.limited_modal.budget_line")}</span> <span class="${k.budget.exceeded ? "lk-exceeded" : ""}">${fmtCost(k.budget.spend)} / $${k.budget.max_budget}</span> <span class="muted">(${esc(k.budget.scope)})</span></div>`;
        }
        const planBits = [];
        if (k.plan_name) planBits.push(`<span class="badge badge-plan">${esc(k.plan_name)}</span>`);
        if (k.team_plan_name) planBits.push(`<span class="badge badge-plan">${esc(k.team_plan_name)}</span>`);
        return `<div class="lk-item">
          <div class="lk-head">
            <div class="lk-ident">
              <strong>${esc(k.key_alias || k.key_name || k.token_prefix)}</strong>
              <span class="mono muted">${esc(k.token_prefix)}</span>
              ${k.user_id ? `<span class="muted">${esc(k.user_id)}</span>` : ""}
              ${k.team_id ? `<span class="muted">${esc(k.team_id)}</span>` : ""}
              ${planBits.join(" ")}
              ${reasons}
            </div>
            <button class="btn-small" onclick="window._resetLimitedKey('${esc(k.token_hash)}')">${t("action.reset_limits")}</button>
          </div>
          ${windowsTable}
          ${extras}
        </div>`;
      }).join("");
    }
    const html = `<h3>${t("keys.limited_modal.title")} <span class="muted" style="font-weight:400;font-size:13px">(${keys.length})</span></h3>
      <p class="muted lk-hint">${esc(t("keys.limited_modal.hint"))}</p>
      <div class="lk-list">${body}</div>
      <div class="modal-actions">
        <button class="btn-danger btn-small" ${keys.length ? "" : "disabled"} onclick="window._resetAllLimitedKeys()">${t("keys.limited_modal.reset_all")}</button>
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.close")}</button>
      </div>`;
    showModal(html, { xwide: true });
  }

  async function refreshLimitedKeysModal() {
    const data = await api("/admin/limits/limited");
    limitedKeysCache = data.keys || [];
    renderLimitedKeysModal();
  }
  window._openLimitedKeysModal = async () => {
    showModal('<div style="text-align:center;padding:40px">' + t("common.loading") + "</div>", { xwide: true });
    try {
      await refreshLimitedKeysModal();
    } catch (err) {
      showModal(
        '<div style="padding:20px;color:var(--danger)">' + esc(err.message || String(err)) + '</div>' +
        '<div class="modal-actions"><button class="btn-secondary btn-inline" onclick="hideModal()">' + t("action.close") + "</button></div>",
        { xwide: true }
      );
    }
  };
  window._resetLimitedKey = async (hash) => {
    try {
      await api(`/admin/limits/reset/${encodeURIComponent(hash)}`, { method: "POST" });
      await refreshLimitedKeysModal();
      loadKeys();
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message || String(err) }));
    }
  };
  window._resetAllLimitedKeys = async () => {
    if (!confirm(t("keys.limited_modal.confirm_reset_all"))) return;
    try {
      await api("/admin/limits/reset-limited", { method: "POST" });
      await refreshLimitedKeysModal();
      loadKeys();
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message || String(err) }));
    }
  };
  window._deleteKey = async (hash, alias) => {
    try {
      await api(`/admin/keys/${encodeURIComponent(hash)}`, { method: "DELETE" });
      loadKeys();
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  // ── Admin: Models ─────────────────────────────────────
  // Filter state survives reloads (60s auto-refresh re-renders from cache).
  let modelFilterState = { query: "", vendor: "all", visibility: "all" };
  let lastModelsRows = null;
  let lastAliasesMap = null;
  let lastModelVisMap = {};
  let modelsFilterBound = false;

  async function loadModels() {
    try {
      const [modelsResp, aliasesResp] = await Promise.all([
        api("/admin/models"),
        api("/admin/aliases"),
      ]);
      // Build { target_model → [alias_name, ...] } map so the models table
      // can show each model's aliases inline without a separate aliases page.
      const aliasesMap = {};
      (aliasesResp.aliases || []).forEach((a) => {
        if (!a.target_model) return;
        (aliasesMap[a.target_model] = aliasesMap[a.target_model] || []).push(a.alias_name);
      });
      lastModelsRows = modelsResp.models || [];
      lastAliasesMap = aliasesMap;
      // Visibility lives at the MODEL level now (model_configs rows) — badge
      // and access filter read this map, not per-deployment fields.
      lastModelVisMap = {};
      (modelsResp.model_configs || []).forEach((c) => { lastModelVisMap[c.model_name] = c; });
      renderModelsTable(lastModelsRows, aliasesMap);
    } catch (err) {
      const wrap = document.getElementById("models-table-wrap");
      if (wrap) wrap.innerHTML = `<p class="error-msg">${t("common.failed_to_load", { what: t("models.title"), message: esc(err.message) })}</p>`;
    }
  }

  // Filter-row events — bound once. Typing refilters from the cached rows
  // (no refetch), preserving caret position since the input itself is never
  // re-created.
  function setupModelsFilter() {
    if (modelsFilterBound) return;
    const search = document.getElementById("models-filter-search");
    const vendor = document.getElementById("models-filter-vendor");
    const vis = document.getElementById("models-filter-visibility");
    if (!search || !vendor || !vis) return;
    modelsFilterBound = true;
    search.addEventListener("input", () => {
      modelFilterState.query = search.value;
      renderModelsTable(lastModelsRows || [], lastAliasesMap);
    });
    vendor.addEventListener("change", () => {
      modelFilterState.vendor = vendor.value;
      renderModelsTable(lastModelsRows || [], lastAliasesMap);
    });
    vis.addEventListener("change", () => {
      modelFilterState.visibility = vis.value;
      renderModelsTable(lastModelsRows || [], lastAliasesMap);
    });
  }

  // Vendor <option> list rebuilt per load (models can change); the current
  // selection is kept when its vendor still exists.
  function refreshModelsVendorOptions(models) {
    const sel = document.getElementById("models-filter-vendor");
    if (!sel) return;
    const vendors = [];
    models.forEach((m) => {
      const v = vendorOf(m.model_name);
      if (vendors.indexOf(v) === -1) vendors.push(v);
    });
    vendors.sort();
    if (modelFilterState.vendor !== "all" && vendors.indexOf(modelFilterState.vendor) === -1) {
      modelFilterState.vendor = "all";
    }
    sel.innerHTML = '<option value="all">' + esc(t("models.filter.vendor_all")) + "</option>" +
      vendors.map((v) => '<option value="' + esc(v) + '"' + (modelFilterState.vendor === v ? " selected" : "") + ">" + esc(v) + "</option>").join("");
    sel.value = modelFilterState.vendor;
  }

  function applyModelFilters(models) {
    const f = modelFilterState;
    const q = (f.query || "").trim().toLowerCase();
    return models.filter((m) => {
      if (f.vendor !== "all" && vendorOf(m.model_name) !== f.vendor) return false;
      if (f.visibility !== "all" && (lastModelVisMap[m.model_name]?.visibility || "normal") !== f.visibility) return false;
      if (q) {
        const hay = ((m.model_name || "") + " " + (m.deployment_id || "")).toLowerCase();
        if (hay.indexOf(q) === -1) return false;
      }
      return true;
    });
  }

  // ── Models page: resource pool view ──────────────────────────────
  // Deployments are grouped by model_name into resource pools. The pool
  // header aggregates the rollback tier distribution (from each
  // deployment's max_context_tokens) and the activation badge:
  //   master switch off → "off"; mixed config → "inactive · incomplete";
  //   fully configured + multiple tiers → "active"; single tier → "no
  //   fallback target". Pure display layer — data stays one row per
  //   deployment, row rendering unchanged.
  // NOTE: the per-pool rollback state line LIVES IN THE DEBUG → ROLLBACK
  // pane now ("池状态" section, computed server-side by the stats
  // endpoint from the deployment rows) — the Models page shows only the
  // model identity. See renderRollbackStats.

  function renderModelsTable(models, aliasesMap) {
    // In-flight-table style (Stats page): block = model (rowspan identity
    // cell), row = instance, zebra alternates by GROUP. The model cell
    // carries the rollback state line — static, no toggle: the
    // max_context_tokens declaration is the sole participation signal.
    const wrap = document.getElementById("models-table-wrap");
    setupModelsFilter();
    refreshModelsVendorOptions(models);
    const total = models.length;
    models = applyModelFilters(models);
    const countEl = document.getElementById("models-filter-count");
    if (countEl) countEl.textContent = t("models.filter.count", { shown: models.length, total: total });
    if (models.length === 0) {
      wrap.innerHTML = total === 0
        ? "<p>" + t("models.empty") + "</p>"
        : '<p class="loading">' + esc(t("models.filter.empty")) + "</p>";
      return;
    }
    aliasesMap = aliasesMap || {};
    const order = [];
    const byName = {};
    models.forEach((m) => {
      if (!byName[m.model_name]) { byName[m.model_name] = []; order.push(m.model_name); }
      byName[m.model_name].push(m);
    });

    wrap.innerHTML = `<table class="data-table models-table">
      <thead><tr><th>${t("models.col.model")}</th><th>${t("models.col.deploy_id")}</th><th>${t("models.col.aliases")}</th><th>${t("models.col.cost")}</th><th>${t("models.col.base_url")}</th><th class="num">${t("models.col.ratio")}</th><th class="num">${t("models.col.rpm")}</th><th class="num">${t("models.col.timeout")}</th><th>${t("models.col.enabled")}</th><th>${t("models.col.source")}</th><th>${t("models.col.actions")}</th></tr></thead>
      <tbody>
      ${order.map((name, groupIdx) => {
        const rows = byName[name];
        const zebra = groupIdx % 2 === 1 ? " grp-b" : " grp-a";
        const vendor = vendorOf(name);
        const warnCount = rows.filter((m) => !m.enabled && m.auto_disabled).length;
        const modelCell = `<td rowspan="${rows.length + warnCount}" class="model-block${zebra}">
          <img class="vendor-logo model-vendor-logo" src="/dashboard/assets/vendor/${vendor}" alt="${vendor}">
          <div class="model-id-block">
            <span class="model-name">${esc(name)}${visibilityBadgeFor(lastModelVisMap[name])}</span>
            <span class="model-count">${rows.length} ${esc(t("models.pool.instances"))}</span>
          </div>
        </td>`;

        const depRows = rows.map((m, rowIdx) => {
          const isAutoDisabled = !m.enabled && m.auto_disabled;
          const rowClass = !m.enabled ? "model-row-disabled" : "";
          const enabledBadge = m.enabled
            ? '<span class="badge badge-active">' + t("common.yes") + '</span>'
            : isAutoDisabled
              ? '<span class="badge badge-blocked">' + t("common.no") + '</span><br><span style="color:var(--danger);font-size:0.8em">' + t("status.auto_disabled") + '</span>'
              : '<span class="badge badge-blocked">' + t("common.no") + '</span>';
          const warningRow = isAutoDisabled
            ? `<tr class="model-row-warning${zebra}"><td colspan="11">${t("models.fault_disabled")}</td></tr>`
            : '';
          const c = m.cost_per_million || {};
          const fmtCost = (v) => (v == null || v === "0" || v === "") ? "-" : "¥" + v;
          const costCell = '<div class="cost-cell">'
            + '<div class="cost-line"><span class="cost-label">' + esc(t("plan.dim.regular_input_cost")) + ':</span><span class="cost-value">' + fmtCost(c.input) + '</span></div>'
            + '<div class="cost-line"><span class="cost-label">' + esc(t("plan.dim.cached_input_cost")) + ':</span><span class="cost-value">' + fmtCost(c.cached_input) + '</span></div>'
            + '<div class="cost-line"><span class="cost-label">' + esc(t("plan.dim.output_cost")) + ':</span><span class="cost-value">' + fmtCost(c.output) + '</span></div>'
            + '</div>';
          const aliases = aliasesMap[m.model_name] || [];
          let aliasCell;
          if (aliases.length === 0) {
            aliasCell = '<span class="muted">-</span>';
          } else if (aliases.length === 1) {
            aliasCell = '<button class="alias-chip alias-chip-btn" onclick="window._showModelAliases(\'' + esc(m.model_name) + '\')">' + esc(aliases[0]) + '</button>';
          } else {
            aliasCell = '<button class="btn-small" onclick="window._showModelAliases(\'' + esc(m.model_name) + '\')">'
              + esc(t("models.aliases.view_detail", { n: aliases.length })) + '</button>';
          }
          // Quota ratio is model-level config now — same value shown on
          // every instance row of the group.
          const cfgRatio = (lastModelVisMap[name] || {}).quota_count_ratio;
          const ratioCell = cfgRatio != null && cfgRatio !== 1
            ? '<span class="badge badge-plan">x' + cfgRatio + '</span>' : 'x1';
          return `<tr class="pool-dep${zebra} ${rowClass}">
          ${rowIdx === 0 ? modelCell : ""}
          <td><span class="dep-id">${esc(m.deployment_id || "-")}</span></td>
          <td>${aliasCell}</td>
          <td>${costCell}</td>
          <td class="mono cell-url" title="${esc(m.api_base || "")}">${esc(m.api_base || "-")}</td>
          <td class="num">${ratioCell}</td>
          <td class="num">${m.rpm || "-"}</td>
          <td class="num">${m.timeout}s</td>
          <td>${enabledBadge}</td>
          <td><span class="badge badge-plan">${esc(m.source || "-")}</span></td>
          <td>
            <button class="btn-small" onclick="window._editModel('${m.id}')">${t("action.edit")}</button>
            <button class="btn-danger" onclick="window._deleteModel('${m.id}','${esc(m.model_name)}')">${t("action.delete")}</button>
          </td>
        </tr>${warningRow}`;
        }).join("");

        return depRows;
      }).join("")}
      </tbody>
    </table>`;
  }


  async function showNewModelModal(prefill) {
    const p = prefill || {};
    const headers = p.headers || {};
    const requestDefaults = p.request_defaults || {};
    const __html = `
      <h3>${p.id ? t("form.model.title_edit") : t("form.model.title_create")}</h3>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("model_card.basic")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.model.name")} * ${tip(t("tip.model.name"))}</label><input id="m-model-name" value="${esc(p.model_name || "")}" required></div>
            <div class="form-group"><label>${t("form.model.deployment_id")} ${tip(t("tip.model.deployment_id"))}</label><input id="m-model-deployment-id" value="${esc(p.deployment_id || "")}" placeholder="(auto UUID)"></div>
            <div class="form-group field-checkbox"><input id="m-model-enabled" type="checkbox" ${p.enabled !== false ? "checked" : ""}><label for="m-model-enabled">${t("form.model.enabled")} ${tip(t("tip.model.enabled"))}</label></div>
            ${p.id ? `
            <div class="form-group field-full alias-card-block">
              <label>${t("model_card.aliases")} ${tip(t("tip.alias.name"))}</label>
              <div id="m-alias-card-list" class="alias-mgmt-list"></div>
              <div class="alias-add-row">
                <input id="m-alias-card-new-name" placeholder="${t("form.alias.name")}" title="${esc(t("tip.alias.name"))}">
                <select id="m-alias-card-new-hidden" title="${esc(t("tip.alias.hidden"))}">
                  <option value="false">${t("common.no")}</option>
                  <option value="true">${t("common.yes")}</option>
                </select>
                <button class="btn-small" id="m-alias-card-add">${t("models.aliases.add")}</button>
              </div>
              <div id="m-alias-card-msg" class="alias-mgmt-msg"></div>
            </div>` : ""}
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.access")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><p class="modal-hint">${t("hint.model.model_level_config")}</p></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.auth")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.model.api_key")} ${tip(t("tip.model.api_key"))}</label><input id="m-model-key" type="password" autocomplete="new-password" placeholder="${p.api_key ? t("form.model.keep_hint") : "sk-... or os.environ/VAR"}"></div>
            <div class="form-group field-checkbox"><input id="m-model-key-env" type="checkbox" ${(p.api_key_env) ? "checked" : ""}><label for="m-model-key-env">${t("form.model.api_key_env")} ${tip(t("tip.model.api_key_env"))}</label></div>
            <div class="form-group field-full"><label>${t("form.model.headers")} ${tip(t("tip.model.headers"))}</label><textarea id="m-model-headers" rows="2" style="font-family:var(--mono);font-size:12px">${esc(Object.keys(headers).length ? JSON.stringify(headers, null, 2) : "")}</textarea></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.rate_limit")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.model.rpm")} ${tip(t("tip.model.rpm"))}</label><input id="m-model-rpm" type="number" value="${p.rpm || ""}"></div>
            <div class="form-group"><label>${t("form.model.tpm")} ${tip(t("tip.model.tpm"))}</label><input id="m-model-tpm" type="number" value="${p.tpm || ""}"></div>
            <div class="form-group"><label>${t("form.model.maxinflight")} ${tip(t("tip.model.maxinflight"))}</label><input id="m-model-maxinflight" type="number" min="0" value="${p.max_inflight_queue_len || ""}"></div>
            <div class="form-group"><label>${t("form.model.inflight_scope")} ${tip(t("tip.model.inflight_scope"))}</label><select id="m-model-inflight-scope"><option value="per_node" ${(p.inflight_scope || "per_node") !== "cluster" ? "selected" : ""}>${t("form.model.inflight_scope.per_node")}</option><option value="cluster" ${p.inflight_scope === "cluster" ? "selected" : ""}>${t("form.model.inflight_scope.cluster")}</option></select></div>
            <div class="form-group"><label>${t("form.model.maxctx")} ${tip(t("tip.model.maxctx"))}</label><input id="m-model-maxctx" type="number" min="0" value="${p.max_context_len || ""}"></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.tuning")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.model.provider")} * ${tip(t("tip.model.provider"))}</label><select id="m-model-provider"><option value="">${t("common.select_placeholder")}</option><option value="openai">OpenAI</option><option value="anthropic">Anthropic</option><option value="azure">Azure OpenAI</option><option value="gemini">Google Gemini</option><option value="bedrock">AWS Bedrock</option></select></div>
            <div class="form-group"><label>${t("form.model.id")} * ${tip(t("tip.model.id"))}</label><input id="m-model-id" value="${esc((p.litellm_model || "").includes("/") ? p.litellm_model.split("/").slice(1).join("/") : p.litellm_model || "")}" required></div>
            <div class="form-group field-full"><label>${t("form.model.base")} ${tip(t("tip.model.base"))}</label><input id="m-model-base" value="${esc(p.api_base || "")}" placeholder="https://api.openai.com/v1"></div>
            <div class="form-group"><label>${t("form.model.timeout")} ${tip(t("tip.model.timeout"))}</label><input id="m-model-timeout" type="number" value="${p.timeout || 1200}"></div>
            <div class="form-group"><label>${t("form.model.temp")} ${tip(t("tip.model.temp"))}</label><input id="m-model-temp" type="number" step="0.1" value="${p.temperature || ""}"></div>
            <div class="form-group"><label>${t("form.model.maxtok")} ${tip(t("tip.model.maxtok"))}</label><input id="m-model-maxtok" type="number" value="${p.max_tokens || ""}"></div>
            <div class="form-group field-full"><label for="m-model-request-defaults">${t("form.model.request_defaults")} ${tip(t("tip.model.request_defaults"))}</label><textarea id="m-model-request-defaults" rows="5" style="font-family:var(--mono);font-size:12px" placeholder='{"reasoning_effort":"medium"}'>${esc(Object.keys(requestDefaults).length ? JSON.stringify(requestDefaults, null, 2) : "")}</textarea><p class="modal-hint">${t("hint.model.request_defaults")}</p></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.misc")}</div>
          <div class="form-card-grid">
            <div class="form-group field-checkbox"><input id="m-model-serve-not-match" type="checkbox" ${p.serve_not_match ? "checked" : ""}><label for="m-model-serve-not-match">${t("form.model.serve_not_match")} ${tip(t("tip.model.serve_not_match"))}</label></div>
            <div class="form-group field-checkbox"><input id="m-model-client-type" type="checkbox" ${p.client_type_header ? "checked" : ""}><label for="m-model-client-type">${t("form.model.client_type_header")} ${tip(t("tip.model.client_type_header"))}</label></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("model_card.rollback")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.model.max_context_tokens")} ${tip(t("tip.model.max_context_tokens"))}</label><input id="m-model-max-context-tokens" type="number" min="0" step="1" value="${p.max_context_tokens ? Math.round(p.max_context_tokens / 1000) : ""}" placeholder="e.g. 200 (=200000) / 1000 (=1M)"></div>
            ${p.id && p.model_name ? `
            <div class="form-group field-full"><label>${t("form.model.rollback_target")} ${tip(t("tip.model.rollback_target"))}</label>
              <div id="m-model-rollback-target"></div>
            </div>` : ""}
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-model-submit">${p.id ? t("action.update") : t("action.create")}</button>
      </div>
    `;
    showModal(__html, { xwide: true });
    // Pre-select provider dropdown from litellm_model
    const providerSel = document.getElementById("m-model-provider");
    if (p.litellm_model && p.litellm_model.includes("/")) {
      const prov = p.litellm_model.split("/")[0];
      if (providerSel.querySelector(`option[value="${prov}"]`)) providerSel.value = prov;
    }
    // Alias management card: edit mode only (creating a model means the
    // alias target doesn't exist yet). Uses the SAVED model name — if the
    // user renames the model in this form, aliases still target the old
    // name until submitted; ops here are immediate per-alias CRUD.
    if (p.id && p.model_name) setupAliasCard(p.model_name);
    // Rollback target select (edit mode only — the model must exist).
    // Model-level single value: same option shown from every row of the
    // group; options = all other configured models (excluding "*" and
    // this model — validated server-side too). Submitted via its own
    // endpoint after the deployment CRUD, under the FORM's model name so
    // a rename carries the target to the new name.
    // Rollback target picker (edit mode only — the model must exist).
    // Model-level single value: same option shown from every row of the
    // group; options = all other configured models (excluding "*" and
    // this model — validated server-side too). Searchable single-select
    // (team-picker visual family): model lists get long — filtering beats
    // scrolling a native select.
    // Multi-select (team-picker toggle style): click to toggle a target in
    // or out of the selected set. Display shows comma-separated targets.
    let rbTargetValues = new Set(p.rollback_targets || (p.rollback_target ? [p.rollback_target] : []));
    const rbTargetSel = document.getElementById("m-model-rollback-target");
    if (rbTargetSel) {
      rbTargetSel.classList.add("team-picker");
      const displayText = () =>
        Array.from(rbTargetValues).join(", ") || t("form.model.rollback_target_none");
      rbTargetSel.innerHTML = `
        <div class="tp-display">${esc(displayText())}</div>
        <div class="tp-list rbt-list hidden">
          <input class="rbt-search" type="text" placeholder="${esc(t("form.model.rollback_target_search"))}">
          <div class="rbt-items"></div>
        </div>`;
      const display = rbTargetSel.querySelector(".tp-display");
      const list = rbTargetSel.querySelector(".tp-list");
      const search = rbTargetSel.querySelector(".rbt-search");
      const items = rbTargetSel.querySelector(".rbt-items");
      let allNames = [];
      const renderItems = (q) => {
        const needle = (q || "").trim().toLowerCase();
        const shown = allNames.filter((n) => !needle || n.toLowerCase().includes(needle));
        items.innerHTML = shown.map((n) =>
          `<span class="rbt-item${rbTargetValues.has(n) ? " selected" : ""}" data-value="${esc(n)}" title="${esc(n)}">${esc(n)}</span>`
        ).join("") || `<span class="muted" style="display:block;padding:4px 8px">${esc(t("form.model.rollback_target_no_match"))}</span>`;
        items.querySelectorAll(".rbt-item").forEach((el) => {
          el.addEventListener("click", () => {
            const v = el.dataset.value;
            if (rbTargetValues.has(v)) rbTargetValues.delete(v);
            else rbTargetValues.add(v);
            el.classList.toggle("selected");
            display.textContent = displayText();
          });
        });
      };
      display.addEventListener("click", (e) => {
        e.stopPropagation();
        list.classList.toggle("hidden");
        if (!list.classList.contains("hidden")) {
          search.value = "";
          renderItems("");
          search.focus();
        }
      });
      search.addEventListener("input", () => renderItems(search.value));
      search.addEventListener("click", (e) => e.stopPropagation());
      // Outside-click close is handled by the document-level singleton
      // installed once below — a per-open document listener would
      // accumulate for the page lifetime, each closure pinning its
      // detached form DOM (review 2026-11-30).
      (async () => {
        try {
          const data = await api("/admin/models");
          allNames = [...new Set((data.models || []).map((x) => x.model_name))]
            .filter((n) => n !== "*" && n !== p.model_name)
            .sort();
          renderItems("");
        } catch (err) { /* list stays empty; submission still allowed */ }
      })();
    }
    document.getElementById("m-model-submit").addEventListener("click", async () => {
      try {
        const providerVal = document.getElementById("m-model-provider").value;
        const modelIdVal = document.getElementById("m-model-id").value.trim();
        const litellmModel = providerVal ? providerVal + "/" + modelIdVal : modelIdVal;
        const headersText = document.getElementById("m-model-headers").value.trim();
        let headers = {};
        if (headersText) {
          try { headers = JSON.parse(headersText); }
          catch (e) { throw new Error(t("config.error.invalid_json", { msg: e.message })); }
        }
        const defaultsText = document.getElementById("m-model-request-defaults").value.trim();
        let requestDefaults = {};
        if (defaultsText) {
          try { requestDefaults = JSON.parse(defaultsText); }
          catch (e) { throw new Error(t("config.error.invalid_json", { msg: e.message })); }
          if (!requestDefaults || Array.isArray(requestDefaults) || typeof requestDefaults !== "object") {
            throw new Error(t("error.model.request_defaults_object"));
          }
        }
        const body = {
          model_name: document.getElementById("m-model-name").value,
          litellm_model: litellmModel,
          deployment_id: document.getElementById("m-model-deployment-id").value.trim() || null,
          api_key: document.getElementById("m-model-key").value || null,
          api_key_env: document.getElementById("m-model-key-env").checked,
          api_base: document.getElementById("m-model-base").value || null,
          rpm: document.getElementById("m-model-rpm").value ? Number(document.getElementById("m-model-rpm").value) : null,
          tpm: document.getElementById("m-model-tpm").value ? Number(document.getElementById("m-model-tpm").value) : null,
          timeout: Number(document.getElementById("m-model-timeout").value) || 1200,
          temperature: document.getElementById("m-model-temp").value ? Number(document.getElementById("m-model-temp").value) : null,
          max_tokens: document.getElementById("m-model-maxtok").value ? Number(document.getElementById("m-model-maxtok").value) : null,
          max_inflight_queue_len: document.getElementById("m-model-maxinflight").value ? Number(document.getElementById("m-model-maxinflight").value) : null,
          inflight_scope: document.getElementById("m-model-inflight-scope").value || "per_node",
          max_context_len: document.getElementById("m-model-maxctx").value ? Number(document.getElementById("m-model-maxctx").value) : null,
          max_context_tokens: document.getElementById("m-model-max-context-tokens").value ? Math.round(Number(document.getElementById("m-model-max-context-tokens").value) * 1000) : null,
          enabled: document.getElementById("m-model-enabled").checked,
          serve_not_match: document.getElementById("m-model-serve-not-match").checked,
          client_type_header: document.getElementById("m-model-client-type").checked,
          headers,
          request_defaults: requestDefaults,
        };

        // Guard: browsers autofill saved passwords into credential fields;
        // empty = keep existing (COALESCE), non-empty = replace. Warn on update.
        if (p.id) {
          const chg = [];
          if (document.getElementById("m-model-key").value.trim()) chg.push("API Key");
          if (chg.length > 0 && !confirm(
            t("form.model.credential_change_confirm", { fields: chg.join(", ") })
          )) return;
        }

        const url = p.id ? `/admin/models/${p.id}` : "/admin/models";
        const method = p.id ? "PUT" : "POST";
        await api(url, { method, body: JSON.stringify(body) });
        // Model-level rollback target: own endpoint, AFTER the deployment
        // CRUD (the model must exist; a rename also runs the old name's
        // cascade first). Written when the value changed or the model was
        // renamed (rename moves the target to the new name — the form is
        // the operator's explicit confirmation of that link, U14).
        if (rbTargetSel) {
          const newSet = rbTargetValues;
          const oldTargets = p.rollback_targets || (p.rollback_target ? [p.rollback_target] : []);
          // Priority order follows operator intent: retained targets keep
          // their existing order — Set insertion order would silently
          // reorder the server-side priority list when a target is
          // unchecked and rechecked (review 2026-11-30). Newly added
          // targets append in check order.
          const newTargets = [
            ...oldTargets.filter((t) => newSet.has(t)),
            ...Array.from(newSet).filter((t) => !oldTargets.includes(t)),
          ];
          const renamed = p.model_name && p.model_name !== body.model_name;
          const changed = newTargets.length !== oldTargets.length ||
            newTargets.some((t, i) => t !== oldTargets[i]);
          if (changed || renamed) {
            await api("/admin/models/rollback-target", {
              method: "PUT",
              body: JSON.stringify({ model_name: body.model_name, targets: newTargets }),
            });
          }
        }
        hideModal();
        invalidateCaches();
        loadModels();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  window._editModel = async (id) => {
    try {
      const data = await api("/admin/models");
      const m = (data.models || []).find((x) => x.id === id);
      if (!m) return;
      showNewModelModal(m);
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  window._deleteModel = async (id, name) => {
    await api(`/admin/models/${encodeURIComponent(id)}`, { method: "DELETE" });
    loadModels();
  };


  // ── Admin: Models Manage (batch edit tab) ─────────────
  // Whole-page two-phase editor: rows grouped by the gateway-exposed
  // model_name; every field is editable inline (high-frequency fields in
  // the row, the rest in a per-row "more" subpanel). Edits land in a local
  // draft (yellow = changed, green = new, red = deleted) that survives
  // reloads via localStorage. [Preview] shows field-level diffs;
  // [Commit] posts ONE atomic batch — the server applies all-or-nothing in
  // a single transaction and rejects the whole batch (409) if any row was
  // concurrently modified since the draft captured its baseline.
  const MG_DRAFT_KEY = "boom_mg_draft_v1";
  const MG_PANE_KEY = "boom_mg_pane";
  // litellm_model is decomposed in the row as provider select + model id
  // (mirrors the new-model modal); the draft still stores the composed
  // "provider/model" string.
  const MG_PROVIDERS = ["openai", "anthropic", "azure", "gemini", "bedrock"];
  // Fields that live in the expand panel — drives the collapsed "⋯" button's
  // pending-change hint (any of these touched → button colored).
  // visibility / allowed_teams / quota_count_ratio are model-level config
  // (boom_model_config), edited via the group-bar gear button — not here.
  const MG_MORE_FIELDS = ["model_name", "rpm", "tpm", "temperature",
    "max_tokens", "inflight_scope", "max_context_tokens", "client_type_header",
    "serve_not_match", "headers", "request_defaults", "model_info"];
  let mgState = null;
  let mgBound = false;
  let mgTmpSeq = 0;
  // Model-level config rows (boom_model_config) keyed by model_name — the
  // group-bar visibility badge + gear modal read from here. Server state
  // only: saved via PUT /admin/model-config, not part of the local draft.
  let mgModelConfigs = {};

  function mgConfigFor(name) {
    return mgModelConfigs[name] || { model_name: name, visibility: "normal", allowed_teams: null, quota_count_ratio: null, cost_template: null };
  }

  function mgNewState() {
    return { base: [], updates: {}, creates: [], deletes: {}, expanded: {}, more: {}, restored: false };
  }

  function mgDirty() {
    if (!mgState) return 0;
    return Object.keys(mgState.updates).length + mgState.creates.length + Object.keys(mgState.deletes).length;
  }

  // Effective value of one field for one base row (draft overlay applied).
  function mgVal(baseRow, field) {
    if (baseRow._tmp) return baseRow[field];
    const u = mgState.updates[baseRow.id];
    if (u && Object.prototype.hasOwnProperty.call(u, field)) return u[field];
    return baseRow[field];
  }

  // Record a field edit into the draft. Touching a field reverts it to the
  // base value → the patch entry is removed (cell returns to normal).
  function mgTouch(baseRow, field, value) {
    if (baseRow._tmp) {
      baseRow[field] = value;
    } else {
      const baseVal = baseRow[field];
      const equal = (a, b) => (a === b) || (a == null && b == null);
      if (equal(baseVal, value)) {
        const u = mgState.updates[baseRow.id];
        if (u) {
          delete u[field];
          if (Object.keys(u).filter(k => k !== "_base").length === 0) delete mgState.updates[baseRow.id];
        }
      } else {
        const u = mgState.updates[baseRow.id] = mgState.updates[baseRow.id] || { _base: baseRow.updated_at };
        u[field] = value;
      }
    }
    mgAfterMutation();
  }

  function mgAfterMutation() {
    mgSaveDraft();
    mgUpdateToolbar();
    mgSyncGroupBars();
  }

  function mgSaveDraft() {
    if (!mgState) return;
    if (mgDirty() === 0) { localStorage.removeItem(MG_DRAFT_KEY); return; }
    try {
      localStorage.setItem(MG_DRAFT_KEY, JSON.stringify({
        updates: mgState.updates,
        creates: mgState.creates,
        deletes: mgState.deletes,
        savedAt: Date.now(),
      }));
    } catch { /* quota exceeded — the page still works, persistence degrades */ }
  }

  function mgRestoreDraft() {
    if (mgState.restored) return;
    mgState.restored = true;
    let draft = null;
    try { draft = JSON.parse(localStorage.getItem(MG_DRAFT_KEY) || "null"); } catch { /* corrupted draft → ignore */ }
    if (!draft) return;
    const u = draft.updates || {}, c = draft.creates || [], d = draft.deletes || {};
    if (!Object.keys(u).length && !c.length && !Object.keys(d).length) return;
    mgState.updates = u;
    mgState.creates = c.map(r => Object.assign({ _tmp: "tmp-" + (++mgTmpSeq) }, r, { _tmp: "tmp-" + mgTmpSeq }));
    mgState.deletes = d;
    // Keep every touched group visible.
    for (const id of Object.keys(u)) {
      const row = mgState.base.find(r => r.id === id);
      if (row) mgState.expanded[mgVal(row, "model_name") || ""] = true;
    }
    for (const row of c) mgState.expanded[row.model_name || ""] = true;
    mgUpdateToolbar();
    const banner = document.getElementById("mg-banner");
    if (banner) {
      banner.hidden = false;
      banner.innerHTML = esc(t("models.mg.draft_restored", {
        n: mgCountLabel(),
      })) + ' <button class="btn-small" id="mg-banner-discard">' + esc(t("models.mg.discard")) + "</button>";
    }
  }

  function mgCountLabel() {
    const n = Object.keys(mgState.updates).length, m = mgState.creates.length, k = Object.keys(mgState.deletes).length;
    return t("models.mg.count_label", { u: n, c: m, d: k });
  }

  function mgUpdateToolbar() {
    const el = document.getElementById("mg-changes");
    const commit = document.getElementById("mg-commit");
    const dirty = mgDirty();
    if (el) el.textContent = dirty ? mgCountLabel() : t("models.mg.no_changes");
    if (commit) commit.disabled = dirty === 0;
    // The green banner is a LIVE pending-changes counter, refreshed on every
    // mutation (mgAfterMutation). mgRestoreDraft overwrites it once with the
    // "draft restored" notice; the next edit flips it back to the live label.
    const banner = document.getElementById("mg-banner");
    if (banner) {
      if (dirty > 0) {
        banner.hidden = false;
        banner.innerHTML = esc(t("models.mg.pending_banner", { n: mgCountLabel() })) +
          ' <button class="btn-small" id="mg-banner-discard">' + esc(t("models.mg.discard")) + "</button>";
      } else {
        banner.hidden = true;
      }
    }
  }

  // ── Grouping ──
  // Rows render under their EFFECTIVE model_name (draft value): a row whose
  // model_name was edited immediately appears under the target group —
  // that IS the "move deployment from model A to B" affordance.
  function mgGroups() {
    const order = [];
    const byName = {};
    const isNew = {};
    const add = (name, row, created) => {
      const key = name && name.trim() ? name : "";
      if (!byName[key]) { byName[key] = []; order.push(key); }
      byName[key].push(row);
      if (created) isNew[key] = true;
    };
    for (const row of mgState.base) {
      if (mgState.deletes[row.id]) { add(row.model_name, row, false); continue; }
      add(mgVal(row, "model_name"), row, false);
    }
    for (const c of mgState.creates) add(c.model_name, c, true);
    order.sort((a, b) => (a === "" ? 1 : b === "" ? -1 : a.localeCompare(b)));
    return { order, byName, isNew };
  }

  function mgGroupSummary(rows) {
    let total = 0, online = 0, allDeleted = true, hasBase = false;
    for (const row of rows) {
      if (row._tmp) { total++; allDeleted = false; if (row.enabled) online++; continue; }
      hasBase = true;
      if (mgState.deletes[row.id]) continue;
      allDeleted = false;
      total++;
      const enabled = mgVal(row, "enabled");
      const autoDisabled = row.auto_disabled;
      if (enabled && !autoDisabled) online++;
    }
    return { total, online, allDeleted: hasBase && allDeleted };
  }

  // ── Rendering ──
  function mgRender() {
    const wrap = document.getElementById("mg-table-wrap");
    if (!wrap || !mgState) return;
    const q = (document.getElementById("mg-search")?.value || "").trim().toLowerCase();
    const { order, byName, isNew } = mgGroups();
    const filtered = q ? order.filter(n => (n || "").toLowerCase().includes(q) || byName[n].some(r => (r.litellm_model || "").toLowerCase().includes(q))) : order;

    if (!filtered.length) {
      wrap.innerHTML = '<p class="loading">' + esc(q ? t("models.filter.empty") : t("models.mg.empty")) + "</p>";
      return;
    }

    let body = "";
    for (const name of filtered) {
      const rows = byName[name];
      const sum = mgGroupSummary(rows);
      const expanded = !!mgState.expanded[name];
      const displayName = name === "" ? t("models.mg.new_group") : esc(name);
      const { dirty, fresh, dying, count } = mgGroupDirty(rows);
      const barCls = dying ? " mg-group-dying" : dirty ? " mg-group-dirty" : fresh ? " mg-group-fresh" : "";
      // Same per-vendor logo as the deployments page (vendorOf maps the
      // model name to a logo asset; unnamed groups take the default mark).
      const nameCell = name === ""
        ? `<input class="mg-name-input" data-mg-act="name-group" data-mg-group="" placeholder="${esc(t("models.mg.name_ph"))}">`
          + (isNew[name] ? ' <span class="badge badge-plan">' + esc(t("models.mg.new_group")) + "</span>" : "")
        : `<span class="model-name">${displayName}${visibilityBadgeFor(mgConfigFor(name))}</span>`;
      // The whole bar row is the toggle target (data-mg-act on the tr): any
      // blank spot expands/collapses; buttons inside carry closer acts.
      body += `<tr class="mg-group${barCls}" data-mg-group="${esc(name)}" data-mg-act="toggle">
        <td colspan="11">
          <img class="vendor-logo mg-model-ic" src="/dashboard/assets/vendor/${esc(vendorOf(name))}" alt="">
          ${nameCell}
          <span class="mg-group-sum">${esc(t("models.mg.online_of", { online: sum.online, total: sum.total }))}${sum.allDeleted ? ' · <span class="mg-danger">' + esc(t("models.mg.group_dying")) + "</span>" : ""}</span>
          ${count ? `<span class="mg-dirty-badge" title="${esc(t("models.mg.pending_changes"))}">${count}</span>` : ""}
          ${name === "" ? "" : `<button class="btn-small mg-cfg-btn" data-mg-act="model-config" title="${esc(t("models.mg.model_config_tip"))}">⚙ ${esc(t("models.mg.model_config"))}</button>`}
          <button class="btn-small mg-add-inst" data-mg-act="add-inst">${esc(t("models.mg.add_instance"))}</button>
        </td>
      </tr>`;
      if (expanded) {
        rows.forEach((row, idx) => { body += mgRenderRow(row, name, idx); });
      }
    }

    wrap.innerHTML = `<table class="data-table mg-table">
      <thead><tr>
        <th style="width:64px">${t("models.mg.col.enabled")}</th>
        <th style="min-width:170px">${t("models.mg.col.dep_id")}</th>
        <th style="width:110px">${t("models.col.provider")}</th>
        <th style="min-width:130px">${t("models.mg.col.upstream")}</th>
        <th style="min-width:260px">${t("models.col.base_url")}</th>
        <th style="min-width:150px">${t("models.mg.col.api_key")}</th>
        <th class="num" style="width:90px">${t("models.mg.col.inflight")}</th>
        <th class="num" style="width:100px">${t("models.mg.col.context")}</th>
        <th class="num" style="width:110px">${t("models.col.timeout")}</th>
        <th style="width:64px"></th>
        <th style="width:56px"></th>
      </tr></thead>
      <tbody>${body}</tbody>
    </table>`;
  }

  // Group-level pending-change detection for the collapsed bar:
  // dying (red) > dirty (amber: any update/delete on base rows) > fresh
  // (green: only new instances). The count badge shows total pending rows.
  function mgGroupDirty(rows) {
    let upd = 0, news = 0, dels = 0;
    for (const r of rows) {
      if (r._tmp) news++;
      else if (mgState.deletes[r.id]) dels++;
      else if (mgState.updates[r.id]) upd++;
    }
    return {
      dirty: upd + dels > 0,
      fresh: news > 0 && upd + dels === 0,
      dying: dels > 0 && news === 0 && rows.every(r => !r._tmp && mgState.deletes[r.id]),
      count: upd + news + dels,
    };
  }

  function mgRowKey(row) { return row._tmp ? row._tmp : row.id; }

  function mgChangedFields(row) {
    if (row._tmp) return null; // new rows: whole-row diff in preview
    const u = mgState.updates[row.id];
    if (!u) return [];
    return Object.keys(u).filter(k => k !== "_base");
  }

  // Pre-commit coloring: the CONTROL itself (input fill / select fill) is
  // the primary indicator; the cell/label gets a subtle tint. Both are set
  // at render time (so collapse/expand keeps them) and imperatively synced
  // while typing (no full re-render → caret preserved).
  function mgFieldChanged(row, field) {
    if (row._tmp) return false;
    const u = mgState.updates[row.id];
    return !!(u && Object.prototype.hasOwnProperty.call(u, field));
  }

  function mgCtlCls(row, field) {
    return mgFieldChanged(row, field) ? " mg-f-changed" : "";
  }

  function mgTdCls(row, field) {
    return mgFieldChanged(row, field) ? " mg-td-changed" : "";
  }

  // litellm_model ↔ (provider, model id) decomposition. Provider prefix is
  // only recognized from the known list — everything else stays whole in
  // the model-id part.
  function mgProviderOf(v) {
    const s = v == null ? "" : String(v);
    if (!s.includes("/")) return "";
    const p = s.split("/")[0];
    return MG_PROVIDERS.includes(p) ? p : "";
  }

  function mgModelIdOf(v) {
    const s = v == null ? "" : String(v);
    const p = mgProviderOf(s);
    return p ? s.slice(p.length + 1) : s;
  }

  function mgInput(row, field, type, extra) {
    const v = mgVal(row, field);
    const val = v == null ? "" : v;
    const key = esc(mgRowKey(row));
    return `<input class="${mgCtlCls(row, field).trim()}" data-mg-row="${key}" data-mg-field="${field}" type="${type}" value="${esc(val)}" ${extra || ""}>`;
  }

  function mgJsonText(row, field) {
    // JSON fields edit as raw text; the patch holds the text (parsed at
    // commit + preview time). Untouched → show canonical serialization.
    const v = mgVal(row, field);
    if (v == null) return "";
    return typeof v === "string" ? v : JSON.stringify(v, null, 0);
  }

  function mgRenderRow(row, groupName, idx) {
    const deleted = !row._tmp && !!mgState.deletes[row.id];
    const rowCls = deleted ? " mg-row-deleted" : (row._tmp ? " mg-row-new" : "");
    const dis = deleted ? " disabled" : "";
    const key = esc(mgRowKey(row));
    const zebra = idx % 2 === 1 ? " grp-b" : " grp-a";
    const moreOpen = !!mgState.more[mgRowKey(row)];

    // Provider select + upstream model id — two controls composing
    // litellm_model ("provider/model"); both colored when it changed.
    const provider = mgProviderOf(mgVal(row, "litellm_model"));
    const modelId = mgModelIdOf(mgVal(row, "litellm_model"));
    const litellmCls = mgCtlCls(row, "litellm_model").trim();
    const providerSelect = `<select class="${litellmCls}" data-mg-row="${key}" data-mg-field="_provider"${dis}>
      <option value="">—</option>
      ${MG_PROVIDERS.map(p => `<option value="${p}"${provider === p ? " selected" : ""}>${p}</option>`).join("")}
    </select>`;
    const modelIdInput = `<input class="${litellmCls}" data-mg-row="${key}" data-mg-field="_model_id" type="text" value="${esc(modelId)}"${dis}>`;

    // api_key + env toggle in one cell (masked value "****" = keep stored).
    const keyCell = `<div class="mg-key-cell">
      ${mgInput(row, "api_key", "password", dis)}
      <label class="mg-env"${mgTdCls(row, "api_key_env")} title="${esc(t("models.mg.f.api_key_env"))}">
        <input type="checkbox" class="${mgCtlCls(row, "api_key_env").trim()}" data-mg-row="${key}" data-mg-field="api_key_env"${mgVal(row, "api_key_env") ? " checked" : ""}${dis}>env
      </label>
    </div>`;

    const r = `<tr class="mg-row${zebra}${rowCls}">
      <td class="mg-cell${mgTdCls(row, "enabled")}">
        <button type="button" class="mg-en-sw${mgVal(row, "enabled") !== false ? " on" : ""}${mgCtlCls(row, "enabled")}" data-mg-row="${key}" data-mg-field="enabled" data-mg-act="toggle-enabled" title="${esc(mgVal(row, "enabled") !== false ? t("models.mg.enabled_on") : t("models.mg.enabled_off"))}"${dis}></button>
        ${row.auto_disabled && !deleted ? '<span class="mg-autodis" title="' + esc(t("status.auto_disabled")) + '">⚠</span>' : ""}
      </td>
      <td class="mg-cell mono${mgTdCls(row, "deployment_id")}">${mgInput(row, "deployment_id", "text", dis)}</td>
      <td class="mg-cell${mgTdCls(row, "litellm_model")}">${providerSelect}</td>
      <td class="mg-cell${mgTdCls(row, "litellm_model")}">${modelIdInput}</td>
      <td class="mg-cell${mgTdCls(row, "api_base")}">${mgInput(row, "api_base", "text", dis)}</td>
      <td class="mg-cell${mgTdCls(row, "api_key")}">${keyCell}</td>
      <td class="mg-cell num${mgTdCls(row, "max_inflight_queue_len")}">${mgInput(row, "max_inflight_queue_len", "number", dis)}</td>
      <td class="mg-cell num${mgTdCls(row, "max_context_len")}">${mgInput(row, "max_context_len", "number", dis)}</td>
      <td class="mg-cell num${mgTdCls(row, "timeout")}">${mgInput(row, "timeout", "number", dis)}</td>
      <td class="mg-actions"><button class="btn-small mg-more-btn${MG_MORE_FIELDS.some(f => mgFieldChanged(row, f)) ? " mg-f-changed" : ""}" data-mg-act="more" data-mg-row="${key}" title="${esc(t("models.mg.more_hint"))}">${moreOpen ? "▾" : "⋯"}</button></td>
      <td class="mg-actions">${deleted
        ? `<button class="btn-small" data-mg-act="undelete" data-mg-row="${key}">${t("models.mg.undo_delete")}</button>`
        : `<button class="btn-danger" data-mg-act="delete" data-mg-row="${key}">${t("action.delete")}</button>`}</td>
    </tr>`;

    const more = moreOpen ? `<tr class="mg-more${zebra}${rowCls}"><td colspan="11">
      <div class="mg-more-grid">
        ${mgMoreField(row, "model_name")}
        ${mgMoreField(row, "rpm", "number")}
        ${mgMoreField(row, "tpm", "number")}
        ${mgMoreField(row, "temperature", "number")}
        ${mgMoreField(row, "max_tokens", "number")}
        ${mgMoreScope(row)}
        ${mgMoreField(row, "max_context_tokens", "number")}
        ${mgMoreCheck(row, "client_type_header")}
        ${mgMoreCheck(row, "serve_not_match")}
        ${mgMoreJson(row, "headers")}
        ${mgMoreJson(row, "request_defaults")}
        ${mgMoreJson(row, "model_info")}
      </div>
    </td></tr>` : "";

    return r + more;
  }

  function mgLabel(field) { return t("models.mg.f." + field); }

  function mgMoreField(row, field, type) {
    return `<label class="mg-f${mgTdCls(row, field)}"><span>${esc(mgLabel(field))}</span>${mgInput(row, field, type || "text", mgRowDisabled(row))}</label>`;
  }

  function mgRowDisabled(row) {
    return (!row._tmp && mgState.deletes[row.id]) ? " disabled" : "";
  }

  function mgMoreCheck(row, field) {
    return `<label class="mg-f mg-f-check${mgTdCls(row, field)}"><span>${esc(mgLabel(field))}</span><input type="checkbox" class="${mgCtlCls(row, field).trim()}" data-mg-row="${esc(mgRowKey(row))}" data-mg-field="${field}"${mgVal(row, field) ? " checked" : ""}${mgRowDisabled(row)}></label>`;
  }

  function mgMoreScope(row) {
    const v = mgVal(row, "inflight_scope") || "per_node";
    return `<label class="mg-f${mgTdCls(row, "inflight_scope")}"><span>${esc(mgLabel("inflight_scope"))}</span>
      <select class="${mgCtlCls(row, "inflight_scope").trim()}" data-mg-row="${esc(mgRowKey(row))}" data-mg-field="inflight_scope"${mgRowDisabled(row)}>
        <option value="per_node"${v === "per_node" ? " selected" : ""}>per_node</option>
        <option value="cluster"${v === "cluster" ? " selected" : ""}>cluster</option>
      </select></label>`;
  }

  function mgMoreJson(row, field) {
    return `<label class="mg-f mg-f-json${mgTdCls(row, field)}"><span>${esc(mgLabel(field))}</span>
      <textarea class="${mgCtlCls(row, field).trim()}" data-mg-row="${esc(mgRowKey(row))}" data-mg-field="${field}" rows="2"${mgRowDisabled(row)}>${esc(mgJsonText(row, field))}</textarea></label>`;
  }

  // ── Lookup by row key (base id or tmp key) ──
  function mgFindRow(key) {
    for (const row of mgState.base) if (String(row.id) === key) return row;
    for (const c of mgState.creates) if (c._tmp === key) return c;
    return null;
  }

  // Imperative class sync after an edit — keeps change coloring correct
  // without a full re-render (which would drop the input caret). Covers
  // both the row tr and its more-panel tr via the closest table row scope.
  function mgSyncCtlStyles(el, row) {
    const scope = el.closest("tr");
    if (!scope) return;
    scope.querySelectorAll("[data-mg-field]").forEach((ctl) => {
      let f = ctl.dataset.mgField;
      if (f === "_provider" || f === "_model_id") f = "litellm_model";
      const changed = mgFieldChanged(row, f);
      ctl.classList.toggle("mg-f-changed", changed);
      const holder = ctl.closest("td") || ctl.closest("label");
      if (holder) holder.classList.toggle("mg-td-changed", changed);
    });
    // Edits made inside the more panel (a SIBLING tr) also flip the row's
    // collapsed "⋯" hint — its scope is not covered by the loop above.
    mgSyncMoreBtn(row);
  }

  function mgSyncMoreBtn(row) {
    const btn = document.querySelector(`#mg-table-wrap button.mg-more-btn[data-mg-row="${mgRowKey(row)}"]`);
    if (btn) btn.classList.toggle("mg-f-changed", MG_MORE_FIELDS.some(f => mgFieldChanged(row, f)));
  }

  // Group bars (collapsed chevron color + tint + badge) recomputed in place.
  function mgSyncGroupBars() {
    const { byName } = mgGroups();
    document.querySelectorAll("#mg-table-wrap tr.mg-group").forEach((gtr) => {
      const rows = byName[gtr.dataset.mgGroup] || [];
      const { dirty, fresh, dying, count } = mgGroupDirty(rows);
      gtr.classList.toggle("mg-group-dirty", dirty);
      gtr.classList.toggle("mg-group-fresh", fresh);
      gtr.classList.toggle("mg-group-dying", dying);
      let badge = gtr.querySelector(".mg-dirty-badge");
      if (count && !badge) {
        badge = document.createElement("span");
        badge.className = "mg-dirty-badge";
        const addBtn = gtr.querySelector(".mg-add-inst");
        if (addBtn) gtr.querySelector("td").insertBefore(badge, addBtn);
      }
      if (badge) { badge.textContent = count ? String(count) : ""; badge.hidden = !count; }
    });
  }

  // ── Events (delegated once on the table wrap) ──
  function mgBind() {
    if (mgBound) return;
    mgBound = true;

    const wrap = document.getElementById("mg-table-wrap");
    wrap.addEventListener("input", (e) => {
      const el = e.target.closest("[data-mg-field]");
      if (!el || el.disabled) return;
      const row = mgFindRow(el.dataset.mgRow);
      if (!row) return;
      const field = el.dataset.mgField;
      if (el.tagName === "TEXTAREA") {
        mgTouch(row, field, el.value); // raw text; parsed at commit/preview
        mgSyncCtlStyles(el, row);
        return;
      }
      if (el.type === "checkbox" || el.tagName === "SELECT") return; // change event
      if (field === "_model_id") {
        const cur = mgVal(row, "litellm_model") || "";
        const prov = mgProviderOf(cur);
        mgTouch(row, "litellm_model", prov ? prov + "/" + el.value : el.value);
        mgSyncCtlStyles(el, row);
        return;
      }
      let value = el.value;
      if (el.type === "number") {
        if (value === "") value = null;
        else { const n = Number(value); if (Number.isNaN(n)) return; value = n; }
      }
      mgTouch(row, field, value);
      mgSyncCtlStyles(el, row);
    });
    wrap.addEventListener("keydown", (e) => {
      // Enter on the unnamed-group naming input commits the rename (blur
      // fires the change handler below).
      if (e.key === "Enter" && e.target.closest(".mg-name-input")) {
        e.preventDefault();
        e.target.blur();
      }
    });
    wrap.addEventListener("change", (e) => {
      // Unnamed-group naming input on the bar: commits on blur/enter, naming
      // EVERY row currently in the unnamed group (base rows via draft patch —
      // the model_name change IS the cross-model move — tmp rows directly).
      const nameInp = e.target.closest(".mg-name-input");
      if (nameInp) {
        const val = nameInp.value.trim();
        if (val) {
          const { byName } = mgGroups();
          (byName[nameInp.dataset.mgGroup || ""] || []).forEach((r) => {
            if (r._tmp) r.model_name = val;
            else mgTouch(r, "model_name", val);
          });
          mgState.expanded[val] = true;
          mgAfterMutation();
          mgRender();
        }
        return;
      }
      const el = e.target.closest("[data-mg-field]");
      if (!el || el.disabled) return;
      const row = mgFindRow(el.dataset.mgRow);
      if (!row) return;
      const field = el.dataset.mgField;
      if (el.tagName === "SELECT" || el.type === "checkbox") {
        if (field === "_provider") {
          const cur = mgVal(row, "litellm_model") || "";
          const idPart = mgModelIdOf(cur);
          mgTouch(row, "litellm_model", el.value ? el.value + "/" + idPart : idPart);
        } else {
          mgTouch(row, field, el.tagName === "SELECT" ? el.value : el.checked);
        }
        mgSyncCtlStyles(el, row);
        return;
      }
      if (field === "model_name" && el.type === "text") {
        // Regroup on commit (blur/enter): re-render places the row under
        // the (possibly new) model group.
        const val = el.value.trim();
        mgTouch(row, "model_name", val);
        if (val) mgState.expanded[val] = true;
        mgAfterMutation();
        mgRender();
      }
    });
    wrap.addEventListener("click", (e) => {
      const act = e.target.closest("[data-mg-act]");
      if (!act) return;
      const a = act.dataset.mgAct;
      if (a === "name-group") {
        return; // naming input on the bar — must not fall through to toggle
      } else if (a === "toggle") {
        const g = act.closest("[data-mg-group]").dataset.mgGroup;
        mgState.expanded[g] = !mgState.expanded[g];
        mgRender();
      } else if (a === "model-config") {
        const g = act.closest("[data-mg-group]").dataset.mgGroup;
        mgShowModelConfig(g);
      } else if (a === "toggle-enabled") {
        if (act.disabled) return;
        const row = mgFindRow(act.dataset.mgRow);
        if (!row) return;
        const next = !(mgVal(row, "enabled") !== false);
        mgTouch(row, "enabled", next);
        act.classList.toggle("on", next);
        act.title = next ? t("models.mg.enabled_on") : t("models.mg.enabled_off");
        mgSyncCtlStyles(act, row);
      } else if (a === "add-inst") {
        const g = act.closest("[data-mg-group]").dataset.mgGroup;
        mgAddInstance(g);
      } else if (a === "delete") {
        const row = mgFindRow(act.dataset.mgRow);
        if (!row) return;
        if (row._tmp) {
          mgState.creates = mgState.creates.filter(c => c._tmp !== row._tmp);
        } else {
          delete mgState.updates[row.id];
          mgState.deletes[row.id] = row;
        }
        mgAfterMutation();
        mgRender();
      } else if (a === "undelete") {
        const row = mgFindRow(act.dataset.mgRow);
        if (!row) return;
        delete mgState.deletes[row.id];
        mgAfterMutation();
        mgRender();
      } else if (a === "more") {
        const key = act.dataset.mgRow;
        mgState.more[key] = !mgState.more[key];
        mgRender();
      }
    });

    document.getElementById("mg-search")?.addEventListener("input", () => mgRender());
    document.getElementById("mg-expand-all")?.addEventListener("click", () => {
      const { order } = mgGroups();
      order.forEach(n => { mgState.expanded[n] = true; });
      mgRender();
    });
    document.getElementById("mg-collapse-all")?.addEventListener("click", () => {
      mgState.expanded = {};
      mgRender();
    });
    document.getElementById("mg-add-model")?.addEventListener("click", () => {
      mgState.creates.push({
        _tmp: "tmp-" + (++mgTmpSeq),
        model_name: "", litellm_model: "", api_key: null, api_key_env: false, api_base: null,
        api_version: null, aws_region_name: null, aws_access_key_id: null, aws_secret_access_key: null,
        rpm: null, tpm: null, timeout: 1200, headers: {}, request_defaults: null,
        temperature: null, max_tokens: null, enabled: true, deployment_id: null,
        max_inflight_queue_len: null, inflight_scope: null,
        max_context_len: null, max_context_tokens: null, client_type_header: false,
        serve_not_match: false, model_info: null,
      });
      mgState.expanded[""] = true;
      mgAfterMutation();
      mgRender();
      // A brand-new model needs its name first — focus the bar input.
      document.querySelector("#mg-table-wrap .mg-name-input")?.focus();
    });
    document.getElementById("mg-discard")?.addEventListener("click", () => {
      if (!mgDirty()) { showToast(t("models.mg.no_changes_discard"), 2500); return; }
      if (!confirm(t("models.mg.confirm_discard"))) return;
      mgClearDraft();
    });
    document.getElementById("mg-banner")?.addEventListener("click", (e) => {
      if (e.target.id === "mg-banner-discard") mgClearDraft();
    });
    document.getElementById("mg-preview")?.addEventListener("click", mgShowPreview);
    document.getElementById("mg-commit")?.addEventListener("click", mgShowPreview);
    document.getElementById("mg-export-csv")?.addEventListener("click", mgExportCsv);
    const csvFile = document.getElementById("mg-import-file");
    document.getElementById("mg-import-csv")?.addEventListener("click", () => csvFile?.click());
    csvFile?.addEventListener("change", () => {
      const f = csvFile.files && csvFile.files[0];
      csvFile.value = ""; // allow re-selecting the same file later
      if (f) mgImportCsv(f);
    });
  }

  function mgClearDraft() {
    mgState.updates = {};
    mgState.creates = [];
    mgState.deletes = {};
    localStorage.removeItem(MG_DRAFT_KEY);
    const banner = document.getElementById("mg-banner");
    if (banner) banner.hidden = true;
    mgUpdateToolbar();
    mgRender();
  }

  // ── Group-bar model config modal (boom_model_config) ──
  // Model-level visibility / team ACL / quota ratio / cost template live
  // OUTSIDE the deployment draft — this modal PUTs them straight to
  // /admin/model-config (full-replace: all four fields every time) and
  // reloads the manage table on success. Empty ratio = default (1).
  async function mgShowModelConfig(name) {
    if (!window._teams) {
      try {
        const data = await api("/admin/quota/overview");
        window._teams = data.teams || [];
      } catch { window._teams = []; }
    }
    if (!_configCache) {
      try { _configCache = await api("/admin/config"); }
      catch (_e) { /* dropdown just shows empty — non-fatal */ }
    }
    const cur = mgConfigFor(name);
    const visVal = cur.visibility || "normal";
    const teamsSel = Array.isArray(cur.allowed_teams) ? cur.allowed_teams.slice() : [];
    const templates = ((_configCache && _configCache.cost_templates) || []);
    const __html = `
      <h3>${esc(t("models.mg.model_config_title", { model: name }))}</h3>
      <p class="modal-hint">${esc(t("models.mg.model_config_hint"))}</p>
      <div class="form-grid">
        <div class="form-group"><label>${t("form.model.visibility")} ${tip(t("tip.model.visibility"))}</label>
          <select id="mg-mc-visibility">
            <option value="normal" ${visVal === "normal" ? "selected" : ""}>${t("form.model.visibility_normal")}</option>
            <option value="public" ${visVal === "public" ? "selected" : ""}>${t("form.model.visibility_public")}</option>
            <option value="private" ${visVal === "private" ? "selected" : ""}>${t("form.model.visibility_private")}</option>
          </select>
        </div>
        <div class="form-group field-full" id="mg-mc-teams-wrap" style="display:${visVal === "private" ? "" : "none"}">
          <label>${t("form.model.allowed_teams")} ${tip(t("tip.model.allowed_teams"))}</label>
          <div id="mg-mc-teams"></div>
        </div>
        <div class="form-group"><label>${t("form.model.ratio")} ${tip(t("tip.model.ratio"))}</label>
          <input id="mg-mc-ratio" type="number" min="0" step="1" value="${cur.quota_count_ratio == null ? 1 : cur.quota_count_ratio}">
        </div>
        <div class="form-group"><label>${t("form.model.cost_template")} ${tip(t("tip.model.cost_template"))}</label>
          <select id="mg-mc-cost-template">
            <option value="">${t("common.none_option")}</option>
            ${templates.map((tpl) => `<option value="${esc(tpl.name)}" ${cur.cost_template === tpl.name ? "selected" : ""}>${esc(tpl.name)}</option>`).join("")}
          </select>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="mg-mc-save">${t("action.save")}</button>
      </div>`;
    showModal(__html);
    // Team ACL picker — same tp-display/tp-list pattern as the instance modal.
    const teamsBox = document.getElementById("mg-mc-teams");
    const teams = window._teams || [];
    teamsBox.classList.add("team-picker");
    const displayText = () =>
      teamsSel.map(mgMcTeamLabelOf).join(", ") || t("model_card.teams_none_selected");
    teamsBox.innerHTML = `
      <div class="tp-display">${esc(displayText())}</div>
      <div class="tp-list hidden">
        ${teams.map((tm) => {
          const label = tm.team_alias || tm.team_id;
          const showId = label !== tm.team_id ? ` (${esc(tm.team_id)})` : "";
          return `<span class="team-pick${teamsSel.includes(tm.team_id) ? " selected" : ""}" data-value="${esc(tm.team_id)}" title="${esc(tm.team_id)}">${esc(label)}${showId}</span>`;
        }).join("") || `<span class="muted">${esc(t("model_card.no_teams"))}</span>`}
      </div>`;
    function mgMcTeamLabelOf(v) {
      const tm = teams.find((x) => x.team_id === v);
      return tm ? (tm.team_alias || tm.team_id) : v;
    }
    const display = teamsBox.querySelector(".tp-display");
    teamsBox.querySelector(".tp-display").addEventListener("click", (e) => {
      e.stopPropagation();
      teamsBox.querySelector(".tp-list").classList.toggle("hidden");
    });
    teamsBox.querySelectorAll(".team-pick").forEach((el) => {
      el.addEventListener("click", () => {
        el.classList.toggle("selected");
        const v = el.dataset.value;
        if (teamsSel.includes(v)) teamsSel.splice(teamsSel.indexOf(v), 1);
        else teamsSel.push(v);
        display.textContent = displayText();
      });
    });
    const visSel = document.getElementById("mg-mc-visibility");
    visSel.addEventListener("change", () => {
      document.getElementById("mg-mc-teams-wrap").style.display = visSel.value === "private" ? "" : "none";
    });
    document.getElementById("mg-mc-save").addEventListener("click", async () => {
      const visibility = visSel.value;
      if (visibility === "private" && teamsSel.length === 0) {
        showToast(t("models.mg.model_config_need_team"), 3000);
        return;
      }
      const ratioRaw = document.getElementById("mg-mc-ratio").value.trim();
      let quota = null;
      if (ratioRaw !== "") {
        quota = Number(ratioRaw);
        if (!Number.isInteger(quota) || quota < 0) {
          showToast(t("models.mg.model_config_bad_ratio"), 3000);
          return;
        }
      }
      const body = {
        model_name: name,
        visibility,
        allowed_teams: visibility === "private" ? teamsSel : null,
        quota_count_ratio: quota,
        cost_template: document.getElementById("mg-mc-cost-template").value || null,
      };
      try {
        await api("/admin/model-config", { method: "PUT", body: JSON.stringify(body) });
        hideModal();
        showToast(t("models.mg.model_config_saved", { model: name }), 3000);
        await loadModelManage();
      } catch (err) {
        showToast(t("common.error_prefix", { message: err.message }), 5000);
      }
    });
  }

  function mgAddInstance(groupName) {
    // Prefill from the group's last row (same-upstream replica is the
    // common case); fall back to a bare row for a brand-new group.
    const { byName } = mgGroups();
    const rows = byName[groupName] || [];
    const src = rows[rows.length - 1];
    const copyFields = ["litellm_model", "api_base", "api_version", "aws_region_name",
      "aws_access_key_id", "aws_secret_access_key", "rpm", "tpm", "timeout", "headers",
      "request_defaults", "temperature", "max_tokens", "model_info",
      "max_inflight_queue_len", "inflight_scope", "max_context_len",
      "max_context_tokens", "client_type_header"];
    const row = {
      _tmp: "tmp-" + (++mgTmpSeq),
      model_name: groupName === "" ? "" : groupName,
      api_key: null, api_key_env: false, deployment_id: null,
      enabled: true, serve_not_match: false,
    };
    if (src) copyFields.forEach(f => { row[f] = mgVal(src, f); });
    else { row.timeout = 1200; row.headers = {}; }
    mgState.creates.push(row);
    mgAfterMutation();
    mgRender();
  }

  // ── Commit body building + validation ──
  function mgParseJsonField(row, field, label) {
    const v = mgVal(row, field);
    if (v == null || v === "") return null;
    if (typeof v !== "string") return v; // untouched: base object
    try { return JSON.parse(v); } catch {
      throw new Error(t("models.mg.invalid_json", { field: label || field, model: mgVal(row, "model_name") || "" }));
    }
  }

  function mgCoalesceNum(v, dflt) {
    return (v == null || v === "") ? dflt : v;
  }

  // One deployment row → the batch-commit update/create body shape (no id /
  // base_updated_at). Draft-aware via mgVal; CSV import passes a clean base
  // row to diff against.
  function mgBodyFromRow(row) {
    return {
      model_name: mgVal(row, "model_name"),
      litellm_model: mgVal(row, "litellm_model"),
      api_key: mgVal(row, "api_key"),
      api_key_env: mgVal(row, "api_key_env") || false,
      api_base: mgVal(row, "api_base"),
      api_version: mgVal(row, "api_version"),
      aws_region_name: mgVal(row, "aws_region_name"),
      aws_access_key_id: mgVal(row, "aws_access_key_id"),
      aws_secret_access_key: mgVal(row, "aws_secret_access_key"),
      rpm: mgVal(row, "rpm"), tpm: mgVal(row, "tpm"),
      timeout: mgCoalesceNum(mgVal(row, "timeout"), 1200),
      headers: mgParseJsonField(row, "headers") || {},
      request_defaults: mgParseJsonField(row, "request_defaults") || undefined,
      temperature: mgVal(row, "temperature"),
      max_tokens: mgVal(row, "max_tokens"),
      enabled: mgVal(row, "enabled") !== false,
      deployment_id: mgVal(row, "deployment_id") || null,
      max_inflight_queue_len: mgVal(row, "max_inflight_queue_len"),
      inflight_scope: mgVal(row, "inflight_scope"),
      max_context_len: mgVal(row, "max_context_len"),
      max_context_tokens: mgVal(row, "max_context_tokens"),
      client_type_header: !!mgVal(row, "client_type_header"),
      serve_not_match: !!mgVal(row, "serve_not_match"),
      model_info: mgParseJsonField(row, "model_info"),
    };
  }

  function mgBuildCommitBody() {
    const updates = [];
    for (const row of mgState.base) {
      const u = mgState.updates[row.id];
      if (!u || mgState.deletes[row.id]) continue;
      const merged = mgBodyFromRow(row);
      if (!merged.model_name || !String(merged.model_name).trim()) {
        throw new Error(t("models.mg.empty_model_name", { model: row.model_name }));
      }
      updates.push(Object.assign({ id: row.id, base_updated_at: u._base ?? row.updated_at }, merged));
    }
    const creates = mgState.creates.map((row) => {
      if (!row.model_name || !String(row.model_name).trim()) {
        throw new Error(t("models.mg.empty_model_name", { model: "" }));
      }
      return {
        model_name: row.model_name,
        litellm_model: row.litellm_model,
        api_key: row.api_key === "****" ? null : row.api_key,
        api_key_env: row.api_key_env || false,
        api_base: row.api_base, api_version: row.api_version,
        aws_region_name: row.aws_region_name,
        aws_access_key_id: row.aws_access_key_id === "****" ? null : row.aws_access_key_id,
        aws_secret_access_key: row.aws_secret_access_key === "****" ? null : row.aws_secret_access_key,
        rpm: row.rpm, tpm: row.tpm,
        timeout: mgCoalesceNum(row.timeout, 1200),
        headers: mgParseJsonField(row, "headers") || {},
        request_defaults: mgParseJsonField(row, "request_defaults") || undefined,
        temperature: row.temperature, max_tokens: row.max_tokens,
        enabled: row.enabled !== false,
        deployment_id: row.deployment_id || null,
        max_inflight_queue_len: row.max_inflight_queue_len,
        inflight_scope: row.inflight_scope,
        max_context_len: row.max_context_len,
        max_context_tokens: row.max_context_tokens,
        client_type_header: !!row.client_type_header,
        serve_not_match: !!row.serve_not_match,
        model_info: mgParseJsonField(row, "model_info"),
      };
    });
    const deletes = Object.values(mgState.deletes).map(row => ({
      id: row.id, base_updated_at: row.updated_at,
    }));
    return { updates, creates, deletes };
  }

  // ── Preview drawer (phase 2 confirm) ──
  function mgDiffRows() {
    const items = [];
    for (const row of mgState.base) {
      if (mgState.deletes[row.id]) { items.push({ kind: "del", row }); continue; }
      const fields = mgChangedFields(row);
      if (fields && fields.length) items.push({ kind: "upd", row, fields });
    }
    for (const c of mgState.creates) items.push({ kind: "new", row: c });
    return items;
  }

  function mgFmt(v) {
    if (v == null || v === "") return "-";
    if (typeof v === "string") return v;
    return JSON.stringify(v);
  }

  function mgShowPreview() {
    if (mgDirty() === 0) { showToast(t("models.mg.no_changes_preview"), 2500); return; }
    let body;
    try { body = mgBuildCommitBody(); } catch (err) {
      showToast(err.message, 4000);
      return;
    }
    const items = mgDiffRows();
    const sections = items.map(({ kind, row, fields }) => {
      const name = esc(mgVal(row, "model_name") || t("models.mg.new_group"));
      if (kind === "del") {
        return `<div class="mg-diff mg-diff-del"><b>${name}</b> · ${esc(row.litellm_model || "")} — ${esc(t("models.mg.diff_delete"))}</div>`;
      }
      if (kind === "new") {
        const f = ["litellm_model", "api_base", "rpm", "tpm"]
          .filter(k => row[k] != null && row[k] !== "")
          .map(k => `${esc(k)}: ${esc(mgFmt(row[k]))}`).join(" · ");
        return `<div class="mg-diff mg-diff-new"><b>${name}</b> — ${esc(t("models.mg.diff_new"))}<br><span class="mg-diff-sub">${f}</span></div>`;
      }
      const lines = fields.map(f => {
        const oldV = row[f], newV = mgVal(row, f);
        return `<div class="mg-diff-line"><span class="mg-diff-field">${esc(f)}</span> <s>${esc(mgFmt(oldV))}</s> → <b>${esc(mgFmt(newV))}</b></div>`;
      }).join("");
      return `<div class="mg-diff mg-diff-upd"><b>${name}</b> · ${esc(row.litellm_model || "")}${lines}</div>`;
    }).join("");

    mgCloseOverlay();
    const overlay = document.createElement("div");
    overlay.id = "mg-overlay";
    overlay.className = "mg-overlay";
    overlay.innerHTML = `<div class="mg-overlay-panel">
      <h3>${esc(t("models.mg.preview_title", { n: mgDirty() }))}</h3>
      <div class="mg-diff-list">${sections}</div>
      <div class="mg-overlay-actions">
        <button class="btn-small" id="mg-overlay-cancel">${esc(t("action.cancel"))}</button>
        <button class="btn-small btn-primary" id="mg-overlay-commit">${esc(t("models.mg.commit_n", { n: mgDirty() }))}</button>
      </div>
    </div>`;
    document.body.appendChild(overlay);
    overlay.querySelector("#mg-overlay-cancel").addEventListener("click", mgCloseOverlay);
    overlay.querySelector("#mg-overlay-commit").addEventListener("click", () => mgCommit(body));
  }

  function mgCloseOverlay() {
    document.getElementById("mg-overlay")?.remove();
  }

  async function mgCommit(body) {
    const btn = document.getElementById("mg-overlay-commit");
    if (btn) { btn.disabled = true; btn.textContent = t("models.mg.committing"); }
    try {
      const res = await fetch(API + "/admin/models/batch-commit", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      const data = await res.json().catch(() => ({}));
      if (res.status === 409) {
        mgCloseOverlay();
        mgConflictDialog(data.conflict || []);
        return;
      }
      if (!res.ok) throw new Error(data.error || res.statusText);
      mgCloseOverlay();
      // The draft IS the commit: once landed, the edits are the new server
      // state. Clear it — otherwise the committed patch lingers as "pending"
      // with a stale base_updated_at, and the next edit of the same row
      // would commit against the pre-commit baseline and 409 against itself.
      mgState.updates = {};
      mgState.creates = [];
      mgState.deletes = {};
      localStorage.removeItem(MG_DRAFT_KEY);
      const banner = document.getElementById("mg-banner");
      if (banner) banner.hidden = true;
      showToast(t("models.mg.commit_ok", { u: body.updates.length, c: body.creates.length, d: body.deletes.length }), 4000);
      await loadModelManage();
    } catch (err) {
      showToast(t("common.error_prefix", { message: err.message }), 6000);
      if (btn) { btn.disabled = false; btn.textContent = t("models.mg.commit"); }
    }
  }

  function mgConflictDialog(conflict) {
    mgCloseOverlay();
    const rows = conflict.map(c =>
      `<div class="mg-diff-line"><span class="mg-diff-field">${esc(c.model_name || c.id)}</span> — ${esc(t("models.mg.conflict_changed_at", { time: c.server_updated_at || "?" }))}</div>`
    ).join("");
    const overlay = document.createElement("div");
    overlay.id = "mg-overlay";
    overlay.className = "mg-overlay";
    overlay.innerHTML = `<div class="mg-overlay-panel">
      <h3>${esc(t("models.mg.conflict_title"))}</h3>
      <p>${esc(t("models.mg.conflict_body"))}</p>
      <div class="mg-diff-list">${rows}</div>
      <div class="mg-overlay-actions">
        <button class="btn-small" id="mg-conflict-keep">${esc(t("models.mg.conflict_keep"))}</button>
        <button class="btn-small btn-primary" id="mg-conflict-refresh">${esc(t("models.mg.conflict_refresh"))}</button>
      </div>
    </div>`;
    document.body.appendChild(overlay);
    overlay.querySelector("#mg-conflict-keep").addEventListener("click", mgCloseOverlay);
    overlay.querySelector("#mg-conflict-refresh").addEventListener("click", async () => {
      // Discard the draft and start from the fresh server state.
      localStorage.removeItem(MG_DRAFT_KEY);
      mgCloseOverlay();
      await loadModelManage();
    });
  }

  // ── CSV export / import (deployments fully follow the CSV) ──
  // Instance-deployment level only. Visibility/allowed_teams/quota_count_ratio
  // live in the model-level config (boom_model_config) — not expressible here.
  // `deployment_model` is the canonical upstream-model column; legacy files
  // using `litellm_model` are accepted on import.
  const MG_CSV_COLUMNS = [
    "model_name", "deployment_id", "deployment_model", "api_base", "api_key",
    "enabled", "rpm", "tpm", "temperature", "max_tokens",
    "max_context_tokens", "inflight_scope", "client_type_header", "serve_not_match",
    "headers", "request_defaults",
  ];
  const MG_CSV_NUM = ["rpm", "tpm", "temperature", "max_tokens", "max_context_tokens"];
  const MG_CSV_INT = ["rpm", "tpm", "max_tokens", "max_context_tokens"];
  const BOM_STR = "\uFEFF";

  function mgCsvEscape(v) {
    v = v == null ? "" : String(v);
    return /[",\n\r]/.test(v) ? '"' + v.replace(/"/g, '""') + '"' : v;
  }

  function mgCsvCell(row, col) {
    if (col === "api_key") return ""; // secrets never leave the gateway in CSV
    if (col === "deployment_model") return row.litellm_model == null ? "" : String(row.litellm_model);
    if (col === "enabled") return row.enabled === false ? "false" : "true";
    if (col === "client_type_header" || col === "serve_not_match") return String(!!row[col]);
    if (col === "headers" || col === "request_defaults") {
      return row[col] == null ? "" : JSON.stringify(row[col]);
    }
    return row[col] == null ? "" : String(row[col]);
  }

  async function mgExportCsv() {
    let rows;
    try {
      rows = (await api("/admin/models")).models || [];
    } catch (err) {
      showToast(t("common.error_prefix", { message: err.message }), 4000);
      return;
    }
    rows = rows.slice().sort((a, b) =>
      String(a.model_name || "").localeCompare(String(b.model_name || "")) ||
      String(a.deployment_id || "").localeCompare(String(b.deployment_id || "")));
    const lines = [MG_CSV_COLUMNS.join(",")].concat(
      rows.map((r) => MG_CSV_COLUMNS.map((c) => mgCsvEscape(mgCsvCell(r, c))).join(",")));
    const blob = new Blob([BOM_STR + lines.join("\r\n")], { type: "text/csv;charset=utf-8" });
    const a = document.createElement("a");
    const d = new Date();
    const pad = (n) => String(n).padStart(2, "0");
    a.href = URL.createObjectURL(blob);
    a.download = `model-deployments-${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}.csv`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
    showToast(t("models.mg.export_ok", { n: rows.length }), 3000);
  }

  // RFC4180: quoted fields, "" escape, comma, CRLF/LF. Returns array of cell arrays.
  function mgCsvParse(text) {
    if (text.charCodeAt(0) === 0xFEFF) text = text.slice(1);
    const rows = [];
    let cur = [], field = "", inQ = false;
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      if (inQ) {
        if (c === '"') {
          if (text[i + 1] === '"') { field += '"'; i++; }
          else inQ = false;
        } else field += c;
      } else if (c === '"') inQ = true;
      else if (c === ",") { cur.push(field); field = ""; }
      else if (c === "\n" || c === "\r") {
        if (c === "\r" && text[i + 1] === "\n") i++;
        cur.push(field);
        rows.push(cur);
        cur = []; field = "";
      } else field += c;
    }
    if (field !== "" || cur.length) { cur.push(field); rows.push(cur); }
    return rows;
  }

  function mgCsvBool(v) {
    const s = String(v).trim().toLowerCase();
    if (s === "") return null;
    if (["true", "1", "yes", "y"].includes(s)) return true;
    if (["false", "0", "no", "n"].includes(s)) return false;
    return null;
  }

  function mgImportOverlay(html) {
    mgCloseOverlay();
    const overlay = document.createElement("div");
    overlay.id = "mg-overlay";
    overlay.className = "mg-overlay";
    overlay.innerHTML = `<div class="mg-overlay-panel">${html}</div>`;
    document.body.appendChild(overlay);
    return overlay;
  }

  async function mgImportCsv(file) {
    let text, freshRows;
    try { text = await file.text(); } catch (err) {
      showToast(t("common.error_prefix", { message: err.message }), 4000);
      return;
    }
    try {
      freshRows = (await api("/admin/models")).models || [];
    } catch (err) {
      showToast(t("common.error_prefix", { message: err.message }), 4000);
      return;
    }
    const table = mgCsvParse(text);
    if (!table.length) { showToast(t("models.mg.import_parse_err"), 4000); return; }
    const header = table[0].map((h) => String(h).trim());
    const idx = {}, unknown = [];
    header.forEach((h, i) => {
      // Legacy export column name — recognize it as deployment_model.
      if (h === "litellm_model") h = "deployment_model";
      if (MG_CSV_COLUMNS.includes(h)) {
        if (idx[h] == null) idx[h] = i;
        else unknown.push(h + " (duplicate)");
      } else if (h) unknown.push(h);
    });
    if (!("model_name" in idx)) {
      showToast(t("models.mg.import_required_col", { col: "model_name" }), 5000);
      return;
    }

    const errors = [], recs = [];
    table.slice(1).forEach((cells, ri) => {
      if (cells.every((x) => String(x ?? "").trim() === "")) return;
      const lineNo = ri + 2;
      const get = (c) => (idx[c] != null ? String(cells[idx[c]] ?? "").trim() : "");
      const has = (c) => idx[c] != null;
      const rec = { lineNo, get, has, num: {}, bool: {}, json: {}, str: {} };

      const mn = get("model_name");
      if (!mn) errors.push(`[${lineNo}] model_name: ${t("models.mg.import_no_model")}`);
      rec.str.model_name = mn;

      const depId = get("deployment_id");
      const isCreate = !depId || !freshRows.some((r) => r.deployment_id === depId);
      if (isCreate && !get("deployment_model")) errors.push(`[${lineNo}] deployment_model: ${t("models.mg.import_need_litellm")}`);

      for (const c of MG_CSV_NUM) {
        const v = get(c);
        if (v === "") { rec.num[c] = null; continue; }
        const n = Number(v);
        if (Number.isNaN(n)) {
          errors.push(`[${lineNo}] ${c}: ${t("models.mg.import_bad_num")}`);
          rec.num[c] = null;
        } else if (MG_CSV_INT.includes(c) && !Number.isInteger(n)) {
          errors.push(`[${lineNo}] ${c}: ${t("models.mg.import_bad_int")}`);
          rec.num[c] = null;
        } else rec.num[c] = n;
      }
      for (const c of ["client_type_header", "serve_not_match"]) {
        const b = mgCsvBool(get(c));
        if (b === null && get(c) !== "") errors.push(`[${lineNo}] ${c}: ${t("models.mg.import_bad_bool")}`);
        rec.bool[c] = b === null ? false : b;
      }
      const eRaw = get("enabled");
      if (eRaw === "") rec.bool.enabled = true;
      else {
        const b = mgCsvBool(eRaw);
        if (b === null) errors.push(`[${lineNo}] enabled: ${t("models.mg.import_bad_bool")}`);
        rec.bool.enabled = !!b;
      }
      for (const c of ["headers", "request_defaults", "allowed_teams"]) {
        const v = get(c);
        if (v === "") rec.json[c] = c === "headers" ? {} : null;
        else {
          try { rec.json[c] = JSON.parse(v); }
          catch {
            errors.push(`[${lineNo}] ${c}: ${t("models.mg.import_bad_json")}`);
            rec.json[c] = c === "headers" ? {} : null;
          }
        }
      }
      recs.push(rec);
    });

    const csvIds = new Set();
    for (const rec of recs) {
      const id = rec.get("deployment_id");
      if (!id) continue;
      if (csvIds.has(id)) errors.push(`[${rec.lineNo}] deployment_id: ${t("models.mg.import_dup", { id })}`);
      csvIds.add(id);
    }

    if (errors.length) {
      const list = errors.slice(0, 50).map((e) => `<div class="mg-diff-line">${esc(e)}</div>`).join("")
        + (errors.length > 50 ? `<div class="mg-diff-line">… (+${errors.length - 50})</div>` : "");
      const overlay = mgImportOverlay(`
        <h3>${esc(t("models.mg.import_err_title"))}</h3>
        <div class="mg-diff-list">${list}</div>
        <div class="mg-overlay-actions">
          <button class="btn-small" id="mg-import-cancel">${esc(t("action.cancel"))}</button>
        </div>`);
      overlay.querySelector("#mg-import-cancel").addEventListener("click", mgCloseOverlay);
      return;
    }

    // updates: CSV row matched by deployment_id; present columns override,
    // absent columns keep the live row. Rows identical to live state are skipped.
    const updates = [];
    for (const rec of recs) {
      const id = rec.get("deployment_id");
      if (!id) continue;
      const base = freshRows.find((r) => r.deployment_id === id);
      if (!base) continue;
      const body0 = mgBodyFromRow(base);
      const ov = { model_name: rec.str.model_name };
      for (const c of ["api_base", "inflight_scope"]) if (rec.has(c)) ov[c] = rec.get(c) || null;
      if (rec.has("deployment_model") && rec.get("deployment_model")) ov.litellm_model = rec.get("deployment_model");
      for (const c of MG_CSV_NUM) if (rec.has(c)) ov[c] = rec.num[c];
      if (rec.has("enabled")) ov.enabled = rec.bool.enabled;
      for (const c of ["client_type_header", "serve_not_match"]) if (rec.has(c)) ov[c] = rec.bool[c];
      if (rec.has("headers")) ov.headers = rec.json.headers || {};
      if (rec.has("request_defaults")) ov.request_defaults = rec.json.request_defaults || {};
      if (rec.has("api_key") && rec.get("api_key") !== "") ov.api_key = rec.get("api_key");
      const merged = Object.assign({}, body0, ov);
      if (JSON.stringify(merged) !== JSON.stringify(body0)) {
        updates.push(Object.assign({ id: base.id, base_updated_at: base.updated_at }, merged));
      }
    }

    // creates: CSV rows with a deployment_id unknown to the server (or no id at all)
    const creates = [];
    for (const rec of recs) {
      const id = rec.get("deployment_id");
      if (id && freshRows.some((r) => r.deployment_id === id)) continue;
      creates.push({
        model_name: rec.str.model_name,
        litellm_model: rec.get("deployment_model"),
        api_key: rec.has("api_key") && rec.get("api_key") !== "" ? rec.get("api_key") : null,
        api_key_env: false,
        api_base: rec.has("api_base") ? (rec.get("api_base") || null) : null,
        api_version: null, aws_region_name: null,
        aws_access_key_id: null, aws_secret_access_key: null,
        rpm: rec.has("rpm") ? rec.num.rpm : null,
        tpm: rec.has("tpm") ? rec.num.tpm : null,
        timeout: 1200,
        headers: rec.has("headers") ? (rec.json.headers || {}) : {},
        request_defaults: rec.has("request_defaults") ? (rec.json.request_defaults || {}) : undefined,
        temperature: rec.has("temperature") ? rec.num.temperature : null,
        max_tokens: rec.has("max_tokens") ? rec.num.max_tokens : null,
        enabled: rec.bool.enabled,
        deployment_id: id || null,
        max_inflight_queue_len: null,
        inflight_scope: rec.has("inflight_scope") ? (rec.get("inflight_scope") || null) : null,
        max_context_len: null,
        max_context_tokens: rec.has("max_context_tokens") ? rec.num.max_context_tokens : null,
        client_type_header: rec.bool.client_type_header,
        serve_not_match: rec.bool.serve_not_match,
        model_info: null,
      });
    }

    // deletes: live deployments absent from the CSV (no deployment_id → not
    // expressible in CSV → absent). The dialog lists every one of them.
    const deletes = freshRows
      .filter((r) => !r.deployment_id || !csvIds.has(r.deployment_id))
      .map((r) => ({ id: r.id, base_updated_at: r.updated_at, label: r }));

    if (!updates.length && !creates.length && !deletes.length) {
      showToast(t("models.mg.import_no_changes"), 4000);
      return;
    }

    mgImportConfirmDialog({ updates, creates, deletes, unknown });
  }

  function mgImportConfirmDialog({ updates, creates, deletes, unknown }) {
    const delList = deletes.map((d) =>
      `<div class="mg-diff mg-diff-del"><b>${esc(d.label.model_name || "")}</b> · ${esc(d.label.deployment_id || "-")} · ${esc(d.label.litellm_model || "")}</div>`).join("");
    const unknownLine = unknown.length
      ? `<p class="mg-diff-sub">${esc(t("models.mg.import_ignore_cols"))}: ${esc(unknown.join(", "))}</p>` : "";
    const overlay = mgImportOverlay(`
      <h3>${esc(t("models.mg.import_title"))}</h3>
      <p>${esc(t("models.mg.import_summary", { u: updates.length, c: creates.length, d: deletes.length }))}</p>
      ${unknownLine}
      ${deletes.length
        ? `<p class="mg-danger">${esc(t("models.mg.import_delete_warn"))}</p><div class="mg-diff-list">${delList}</div>`
        : `<p>${esc(t("models.mg.import_no_deletes"))}</p>`}
      <p class="mg-diff-sub">${esc(t("models.mg.import_draft_warn"))}</p>
      <div class="mg-overlay-actions">
        <button class="btn-small" id="mg-import-cancel">${esc(t("action.cancel"))}</button>
        <button class="btn-small btn-primary" id="mg-import-go">${esc(t("models.mg.import_confirm"))}</button>
      </div>`);
    overlay.querySelector("#mg-import-cancel").addEventListener("click", mgCloseOverlay);
    overlay.querySelector("#mg-import-go").addEventListener("click", () => {
      mgCommit({
        updates,
        creates,
        deletes: deletes.map(({ id, base_updated_at }) => ({ id, base_updated_at })),
      });
    });
  }

  // ── Deployment topology view (read-only mind map) ──
  // Third Models subtab. Rebuilt fresh on every activation from the LIVE
  // server state — the draft is not effective yet, so it is deliberately
  // ignored here. Layout: Gateway → models → instances (mind-map curves);
  // alias chips on the model node; cross-model rollback targets as dashed
  // arcs through the channel between the model and instance columns.
  // Wheel zooms around the cursor, drag pans, fit/100% buttons reset.
  let mgTopoAbort = null;
  let mgTopoCtl = null;
  let mgTopoCanvasBound = false;

  // The canvas is static pane DOM, so wheel/drag/button listeners install
  // ONCE and route through mgTopoCtl — refreshed on every render with the
  // current view state (a stale controller is dropped by mgLeaveTopo).
  function mgBindTopoCanvas() {
    if (mgTopoCanvasBound) return;
    mgTopoCanvasBound = true;
    const canvas = document.getElementById("mg-topo-canvas");
    if (!canvas) return;
    canvas.addEventListener("wheel", (e) => {
      if (!mgTopoCtl) return;
      e.preventDefault();
      const r = canvas.getBoundingClientRect();
      mgTopoCtl.zoomAt(e.clientX - r.left, e.clientY - r.top, e.deltaY < 0 ? 1.15 : 1 / 1.15);
    }, { passive: false });
    canvas.addEventListener("mousedown", (e) => {
      if (!mgTopoCtl) return;
      mgTopoCtl.startPan(e.clientX, e.clientY);
      canvas.classList.add("grabbing");
    });
    document.addEventListener("mousemove", (e) => { if (mgTopoCtl) mgTopoCtl.movePan(e); });
    document.addEventListener("mouseup", () => {
      if (mgTopoCtl) mgTopoCtl.endPan();
      canvas.classList.remove("grabbing");
    });
    const zoomBtn = (id, f) => document.getElementById(id)?.addEventListener("click", () => {
      if (mgTopoCtl) mgTopoCtl.zoomAt(canvas.clientWidth / 2, canvas.clientHeight / 2, f);
    });
    zoomBtn("mg-topo-zin", 1.25);
    zoomBtn("mg-topo-zout", 0.8);
    document.getElementById("mg-topo-fit")?.addEventListener("click", () => { if (mgTopoCtl) mgTopoCtl.fit(); });
    document.getElementById("mg-topo-100")?.addEventListener("click", () => { if (mgTopoCtl) mgTopoCtl.center100(); });
  }

  // Leaving the topology pane: drop the controller (pan/zoom become no-ops)
  // and abort any in-flight render (its fetch must not paint a hidden pane).
  function mgLeaveTopo() {
    mgTopoCtl = null;
    if (mgTopoAbort) { mgTopoAbort.abort(); mgTopoAbort = null; }
  }

  function mgReplaceTopoInner(canvas, inner) {
    canvas.querySelectorAll(".mg-topo-inner").forEach((el) => el.remove());
    canvas.insertBefore(inner, canvas.firstChild);
  }

  async function mgRenderTopo() {
    const canvas = document.getElementById("mg-topo-canvas");
    if (!canvas) return;
    mgBindTopoCanvas();
    mgLeaveTopo();
    const ac = new AbortController();
    mgTopoAbort = ac;

    let models = [], aliases = [], failed = null;
    let mr = null;
    try {
      const [mrRes, ar] = await Promise.all([api("/admin/models"), api("/admin/aliases")]);
      mr = mrRes;
      models = mr.models || [];
      aliases = ar.aliases || [];
    } catch (err) { failed = err; }
    if (ac.signal.aborted) return;

    const inner = document.createElement("div");
    inner.className = "mg-topo-inner";
    if (failed) {
      inner.innerHTML = `<p class="error-msg">${esc(failed.message)}</p>`;
      mgReplaceTopoInner(canvas, inner);
      return;
    }
    const cfgMap = {};
    (mr && mr.model_configs || []).forEach((c) => { cfgMap[c.model_name] = c; });

    const order = [], byName = {};
    models.forEach((m) => {
      if (!byName[m.model_name]) { byName[m.model_name] = []; order.push(m.model_name); }
      byName[m.model_name].push(m);
    });
    const aliasMap = {};
    aliases.forEach((a) => {
      if (a.target_model) (aliasMap[a.target_model] = aliasMap[a.target_model] || []).push(a.alias_name);
    });

    const ROOT = { x: 40, w: 150, h: 52 }, MOD = { x: 300, w: 280, h: 78 }, INST = { x: 760, w: 420, h: 64 };
    const GAP_MODEL = 30, GAP_INST = 10;
    let cursor = 0;
    const pos = order.map((name) => {
      const rows = byName[name];
      const subH = Math.max(MOD.h, rows.length * INST.h + (rows.length - 1) * GAP_INST);
      const p = { name, rows, y: cursor + subH / 2, subY: cursor };
      cursor += subH + GAP_MODEL;
      return p;
    });
    const contentH = Math.max(cursor - GAP_MODEL, MOD.h);
    const contentW = INST.x + INST.w + 40;
    const rootY = contentH / 2;

    const nodes = [], edges = [];
    nodes.push(`<div class="mg-topo-node mg-topo-root" style="left:${ROOT.x}px;top:${rootY - ROOT.h / 2}px;width:${ROOT.w}px;height:${ROOT.h}px">${esc(t("models.mg.topo_root"))}</div>`);
    pos.forEach((p) => {
      const online = p.rows.filter((m) => m.enabled && !m.auto_disabled).length;
      const al = aliasMap[p.name] || [];
      nodes.push(`<div class="mg-topo-node mg-topo-model" style="left:${MOD.x}px;top:${p.y - MOD.h / 2}px;width:${MOD.w}px;height:${MOD.h}px" title="${esc(p.name)}">
        <img class="vendor-logo" src="/dashboard/assets/vendor/${esc(vendorOf(p.name))}" alt="">
        <div class="mg-topo-mtext">
          <div class="mg-topo-mname">${esc(p.name)} ${visibilityBadgeFor(cfgMap[p.name])}</div>
          <div class="mg-topo-msub"${al.length ? ` title="${esc(al.join(", "))}"` : ""}>${esc(t("models.mg.online_of", { online, total: p.rows.length }))}${al.length ? `<span class="mg-topo-alias" title="${esc(al.join(", "))}">@ ${esc(al.join(", "))}</span>` : ""}</div>
        </div>
      </div>`);
      edges.push(`<path class="mg-topo-e" d="M ${ROOT.x + ROOT.w} ${rootY} C ${ROOT.x + ROOT.w + 55} ${rootY}, ${MOD.x - 55} ${p.y}, ${MOD.x} ${p.y}"/>`);
      p.rows.forEach((m, i) => {
        const iy = p.subY + i * (INST.h + GAP_INST) + INST.h / 2;
        const auto = !m.enabled && m.auto_disabled;
        const off = !m.enabled;
        const dot = auto ? "auto" : off ? "off" : "ok";
        const tag = auto
          ? `<span class="mg-topo-tag mg-topo-tag-auto">${esc(t("status.auto_disabled"))}</span>`
          : off ? `<span class="mg-topo-tag mg-topo-tag-off">${esc(t("models.mg.topo_disabled"))}</span>` : "";
        // base_url: display capped at 30 chars (≈ "http://xxx.xxx.xxx.xxx:xxxx/xx");
        // truncated ones carry the full URL in the hover title.
        const url = m.api_base || "";
        const uShown = url.length > 30 ? url.slice(0, 29) + "…" : url;
        const urlHtml = url
          ? `<div class="mg-topo-iurl"${uShown !== url ? ` title="${esc(url)}"` : ""}>${esc(uShown)}</div>`
          : "";
        nodes.push(`<div class="mg-topo-node mg-topo-inst" style="left:${INST.x}px;top:${iy - INST.h / 2}px;width:${INST.w}px;height:${INST.h}px">
          <span class="mg-topo-dot ${dot}"></span>
          <div class="mg-topo-itext">
            <div class="mg-topo-iname" title="${esc(m.deployment_id || m.litellm_model || "")}">${esc(m.deployment_id || m.litellm_model || "-")}</div>
            <div class="mg-topo-isub" title="${esc(m.litellm_model || "")}">${esc(m.litellm_model || "")}${tag}</div>
            ${urlHtml}
          </div>
        </div>`);
        edges.push(`<path class="mg-topo-e" d="M ${MOD.x + MOD.w} ${p.y} C ${MOD.x + MOD.w + 90} ${p.y}, ${INST.x - 90} ${iy}, ${INST.x} ${iy}"/>`);
      });
      // Model-level rollback targets live on the model's rows (same list on
      // every row of the group).
      const r0 = p.rows[0] || {};
      const targets = r0.rollback_targets || (r0.rollback_target ? [r0.rollback_target] : []);
      targets.forEach((tg) => {
        const tp = pos.find((q) => q.name === tg);
        if (!tp || tp.name === p.name) return;
        const x = MOD.x + MOD.w;
        edges.push(`<path class="mg-topo-rb" d="M ${x} ${p.y} C ${x + 60} ${p.y}, ${x + 60} ${tp.y}, ${x} ${tp.y}" marker-end="url(#mg-topo-arrow)"/>`);
        edges.push(`<text class="mg-topo-rblabel" x="${x + 66}" y="${(p.y + tp.y) / 2 + 3}">${esc(t("models.mg.topo_rollback"))}</text>`);
      });
    });

    if (!order.length) {
      inner.innerHTML = `<p class="loading">${esc(t("models.mg.empty"))}</p>`;
      mgReplaceTopoInner(canvas, inner);
      return;
    }

    inner.id = "mg-topo-inner";
    inner.innerHTML = `
      <svg class="mg-topo-edges" width="${contentW}" height="${contentH}">
        <defs><marker id="mg-topo-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M0,0 L10,5 L0,10 z" fill="#e8a23d"/></marker></defs>
        ${edges.join("")}
      </svg>
      ${nodes.join("")}`;
    mgReplaceTopoInner(canvas, inner);

    const pct = document.getElementById("mg-topo-pct");
    const view = { x: 0, y: 0, s: 1 };
    const apply = () => {
      inner.style.transform = `translate(${view.x}px, ${view.y}px) scale(${view.s})`;
      if (pct) pct.textContent = Math.round(view.s * 100) + "%";
    };
    const clampS = (s) => Math.min(2.5, Math.max(0.12, s));
    const zoomAt = (mx, my, f) => {
      const ns = clampS(view.s * f), k = ns / view.s;
      view.x = mx - (mx - view.x) * k;
      view.y = my - (my - view.y) * k;
      view.s = ns;
      apply();
    };
    let pan = null;
    mgTopoCtl = {
      zoomAt,
      fit: () => {
        const s = clampS(Math.min((canvas.clientWidth - 40) / contentW, (canvas.clientHeight - 40) / contentH, 1.2));
        view.s = s;
        view.x = (canvas.clientWidth - contentW * s) / 2;
        view.y = (canvas.clientHeight - contentH * s) / 2;
        apply();
      },
      center100: () => {
        view.s = 1;
        view.x = (canvas.clientWidth - contentW) / 2;
        view.y = (canvas.clientHeight - contentH) / 2;
        apply();
      },
      startPan: (x, y) => { pan = { x, y, vx: view.x, vy: view.y }; },
      movePan: (e) => {
        if (!pan) return;
        view.x = pan.vx + (e.clientX - pan.x);
        view.y = pan.vy + (e.clientY - pan.y);
        apply();
      },
      endPan: () => { pan = null; },
    };
    mgTopoCtl.fit();
  }

  // ── Load + tab entry ──
  async function loadModelManage() {
    const wrap = document.getElementById("mg-table-wrap");
    if (!wrap) return;
    mgBind();
    // Team list for the allowed_teams picker (same cache the modal uses).
    if (!window._teams) {
      try {
        const data = await api("/admin/quota/overview");
        window._teams = data.teams || [];
      } catch { window._teams = []; }
    }
    const fresh = mgState == null || !mgState.restored;
    try {
      const resp = await api("/admin/models");
      const rows = resp.models || [];
      mgModelConfigs = {};
      (resp.model_configs || []).forEach((c) => { mgModelConfigs[c.model_name] = c; });
      if (fresh || !mgState) mgState = mgNewState();
      mgState.base = rows;
      mgRestoreDraft();
      mgUpdateToolbar();
      mgRender();
    } catch (err) {
      wrap.innerHTML = `<p class="error-msg">${esc(err.message)}</p>`;
    }
  }

  function mgSwitchPane(pane) {
    const dep = document.getElementById("models-deployments-pane");
    const mg = document.getElementById("models-manage-pane");
    const topo = document.getElementById("models-topology-pane");
    if (!dep || !mg || !topo) return;
    dep.hidden = pane !== "deployments";
    mg.hidden = pane !== "manage";
    topo.hidden = pane !== "topology";
    localStorage.setItem(MG_PANE_KEY, pane);
    document.querySelectorAll("#models-subtabs .an-subtab").forEach(b => {
      b.classList.toggle("active", b.dataset.mpage === pane);
    });
    if (pane === "manage") loadModelManage();
    else mgLeaveTopo(); // drop pan/zoom + in-flight render when leaving topology
    if (pane === "topology") mgRenderTopo();
  }

  function mgEnterSection() {
    const tabs = document.getElementById("models-subtabs");
    if (!tabs) return;
    if (!tabs.dataset.bound) {
      tabs.dataset.bound = "1";
      tabs.addEventListener("click", (e) => {
        const b = e.target.closest("button[data-mpage]");
        if (b) mgSwitchPane(b.dataset.mpage);
      });
    }
    mgSwitchPane(localStorage.getItem(MG_PANE_KEY) || "deployments");
  }

  window.addEventListener("beforeunload", (e) => {
    if (mgDirty() > 0 && document.getElementById("models-manage-pane") && !document.getElementById("models-manage-pane").hidden) {
      e.preventDefault();
      e.returnValue = "";
    }
  });


  // ── Admin: Aliases ────────────────────────────────────
  // Alias management lives inside the model edit modal (see setupAliasCard);
  // the standalone create-alias modal was removed. The table's alias cell
  // opens a read-only listing via _showModelAliases.
  function setupAliasCard(targetModel) {
    const listEl = document.getElementById("m-alias-card-list");
    const msgEl = document.getElementById("m-alias-card-msg");
    if (!listEl) return;
    const showError = (message) => {
      msgEl.textContent = message;
      msgEl.classList.add("is-error");
    };
    const clearMsg = () => { msgEl.textContent = ""; msgEl.classList.remove("is-error"); };
    let allAliases = [];

    const renderList = () => {
      const mine = allAliases.filter((a) => a.target_model === targetModel);
      if (mine.length === 0) {
        listEl.innerHTML = `<span class="muted">${t("models.aliases.empty")}</span>`;
        return;
      }
      listEl.innerHTML = mine.map((a) => `
        <div class="alias-mgmt-row">
          <span class="alias-chip" title="${esc(a.alias_name)} → ${esc(a.target_model)}">${esc(a.alias_name)}</span>
          <button class="btn-small alias-hidden-toggle${a.hidden ? " is-on" : ""}" title="${esc(t("tip.alias.hidden"))}">${t("form.alias.hidden")}: ${a.hidden ? t("common.yes") : t("common.no")}</button>
          <button class="btn-small is-danger alias-delete-btn">${t("action.delete")}</button>
        </div>`).join("");
      listEl.querySelectorAll(".alias-mgmt-row").forEach((row, i) => {
        const name = mine[i].alias_name;
        row.querySelector(".alias-delete-btn").addEventListener("click", async () => {
          clearMsg();
          try {
            await api(`/admin/aliases/${encodeURIComponent(name)}`, { method: "DELETE" });
            await refresh();
          } catch (err) { showError(err.message); }
        });
        row.querySelector(".alias-hidden-toggle").addEventListener("click", async () => {
          clearMsg();
          const cur = allAliases.find((x) => x.alias_name === name);
          if (!cur) return;
          try {
            await api(`/admin/aliases/${encodeURIComponent(name)}`, {
              method: "PUT",
              body: JSON.stringify({ alias_name: name, target_model: cur.target_model, hidden: !cur.hidden }),
            });
            await refresh();
          } catch (err) { showError(err.message); }
        });
      });
    };

    const refresh = async () => {
      const data = await api("/admin/aliases");
      allAliases = data.aliases || [];
      renderList();
      loadModels();
    };

    document.getElementById("m-alias-card-add").addEventListener("click", async () => {
      clearMsg();
      const nameEl = document.getElementById("m-alias-card-new-name");
      const name = nameEl.value.trim();
      const hidden = document.getElementById("m-alias-card-new-hidden").value === "true";
      if (!name) { showError(t("models.aliases.err_empty_name")); return; }
      if (allAliases.some((a) => a.alias_name === name)) {
        showError(t("models.aliases.err_exists", { name }));
        return;
      }
      try {
        await api("/admin/aliases", { method: "POST", body: JSON.stringify({ alias_name: name, target_model: targetModel, hidden }) });
        nameEl.value = "";
        await refresh();
      } catch (err) { showError(err.message); }
    });

    refresh().catch((err) => showError(err.message));
  }

  window._showModelAliases = async (modelName) => {
    try {
      const data = await api("/admin/aliases");
      const list = (data.aliases || []).filter((a) => a.target_model === modelName);
      showModal(`
        <h3>${t("models.aliases.modal_title", { model: esc(modelName) })}</h3>
        ${list.length === 0
          ? `<p class="muted">${t("common.no_data")}</p>`
          : `<table class="modal-table">
              <tr><th>${t("aliases.col.alias")}</th><th>${t("form.alias.hidden")}</th><th>${t("models.col.source")}</th></tr>
              ${list.map((a) => `<tr>
                <td><strong>${esc(a.alias_name)}</strong></td>
                <td>${a.hidden ? t("common.yes") : t("common.no")}</td>
                <td><span class="badge badge-plan">${esc(a.source || "-")}</span></td>
              </tr>`).join("")}
            </table>
            <p class="muted" style="margin-top:8px">${t("models.aliases.manage_hint")}</p>`}
        <div class="modal-actions">
          <button class="btn-small btn-inline" onclick="hideModal()">${t("action.close")}</button>
        </div>
      `);
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  // ── Admin: Client Block Rules (config-page card) ─────────
  // Lives as a card inside the Config page (Traffic group). The global
  // `enabled` toggle is a plain config field saved via the standard
  // section-PUT path; the rules table below it uses the dedicated CRUD
  // REST endpoints (DB write + in-memory direct update + YAML persist).

  const BLOCK_OPS = ["eq", "contains", "regex", "prefix", "exists"];
  const BLOCK_FIELD_SUGGESTIONS = [
    "header.user-agent", "header.x-client-id", "header.x-title",
    "body.model", "body.system", "body.messages", "body.messages.0.content",
    "body.tools", "body",
  ];

  function opLabel(op) {
    return t(`blockrules.op.${op}`);
  }

  function condSummary(cond) {
    const v = cond.op === "exists" ? "" : ` "${cond.value}"`;
    return `<code>${esc(cond.field)}</code> ${opLabel(cond.op)}${v}`;
  }

  async function loadBlockRules() {
    const wrap = document.getElementById("blockrules-table-wrap");
    if (!wrap) return;
    try {
      const data = await api("/admin/client-block-rules");
      const rules = data.rules || [];
      // The global switch checkbox lives on the config card, but its live
      // value (memory store = DB row) arrives with this response — sync it
      // so the checkbox reflects the DB, not the inert YAML section.
      const blEnabled = document.getElementById("cfg-bl-enabled");
      if (blEnabled && typeof data.blocklist_enabled === "boolean") {
        blEnabled.checked = data.blocklist_enabled;
      }
      if (rules.length === 0) {
        wrap.innerHTML = `<p class="muted">${t("blockrules.empty")}</p>`;
        return;
      }
      wrap.innerHTML = `
        <table class="data-table">
          <tr><th>${t("blockrules.col.name")}</th><th>${t("blockrules.col.enabled")}</th><th>${t("blockrules.col.conditions")}</th><th>${t("blockrules.col.message")}</th><th>${t("blockrules.col.status")}</th><th>${t("models.col.source")}</th><th>${t("common.actions")}</th></tr>
          ${rules.map((r) => `
          <tr>
            <td><strong>${esc(r.name)}</strong></td>
            <td><button class="btn-small alias-hidden-toggle${r.enabled ? " is-on" : ""}" onclick="_toggleBlockRule('${esc(r.name)}', ${r.enabled ? "false" : "true"})">${r.enabled ? t("common.yes") : t("common.no")}</button></td>
            <td style="max-width:420px">${(r.conditions || []).map((c) => `<div>${condSummary(c)}</div>`).join("") || `<span class="muted">—</span>`}</td>
            <td style="max-width:260px" title="${esc((r.action && r.action.message) || "")}">${esc((r.action && r.action.message) || "—")}</td>
            <td>${(r.action && r.action.status) || 403}</td>
            <td><span class="badge badge-plan">${esc(r.source || "-")}</span></td>
            <td>
              <button class="btn-small" onclick="_editBlockRule('${esc(r.name)}')">${t("action.edit")}</button>
              <button class="btn-small is-danger" onclick="_deleteBlockRule('${esc(r.name)}')">${t("action.delete")}</button>
            </td>
          </tr>`).join("")}
        </table>`;
      window._blockRulesCache = rules;
    } catch (err) {
      wrap.innerHTML = `<p style="color:var(--danger)">${esc(err.message)}</p>`;
    }
  }

  window._editBlockRule = (name) => {
    const rule = (window._blockRulesCache || []).find((r) => r.name === name);
    if (!rule) return;
    showBlockRuleModal(rule);
  };

  window._deleteBlockRule = async (name) => {
    try {
      await api(`/admin/client-block-rules/${encodeURIComponent(name)}`, { method: "DELETE" });
      await loadBlockRules();
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  window._toggleBlockRule = async (name, enabled) => {
    const rule = (window._blockRulesCache || []).find((r) => r.name === name);
    if (!rule) return;
    try {
      await api(`/admin/client-block-rules/${encodeURIComponent(name)}`, {
        method: "PUT",
        body: JSON.stringify({
          name: rule.name,
          enabled,
          conditions: rule.conditions || [],
          action: rule.action || { message: "" },
        }),
      });
      await loadBlockRules();
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  function blockRuleCondRow(i, cond) {
    cond = cond || {};
    return `
      <div class="blockrule-cond-row" data-i="${i}">
        <input class="brc-field" list="blockrule-field-suggestions" value="${esc(cond.field || "")}" placeholder="${t("blockrules.form.field")}">
        <select class="brc-op">${BLOCK_OPS.map((op) => `<option value="${op}" ${cond.op === op ? "selected" : ""}>${opLabel(op)}</option>`).join("")}</select>
        <input class="brc-value" value="${esc(cond.value || "")}" placeholder="${t("blockrules.form.value")}">
        <button class="btn-small is-danger brc-del">${t("action.delete")}</button>
      </div>`;
  }

  function showBlockRuleModal(rule) {
    const isEdit = !!rule;
    rule = rule || { name: "", enabled: true, conditions: [], action: { message: "", status: 403, code: "client_blocked" } };
    const action = rule.action || {};
    showModal(`
      <h3>${isEdit ? t("blockrules.form.title_edit") : t("blockrules.form.title_create")}</h3>
      <datalist id="blockrule-field-suggestions">${BLOCK_FIELD_SUGGESTIONS.map((f) => `<option value="${f}">`).join("")}</datalist>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("blockrules.form.match_title")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("blockrules.form.name")} *</label><input id="br-name" value="${esc(rule.name || "")}" ${isEdit ? "readonly" : ""}></div>
            <div class="form-group field-checkbox"><input id="br-enabled" type="checkbox" ${rule.enabled !== false ? "checked" : ""}><label for="br-enabled">${t("blockrules.form.enabled")}</label></div>
            <div class="form-group field-full">
              <label>${t("blockrules.form.conditions")} * ${t("blockrules.form.conditions_hint")}</label>
              <div id="br-conds">${(rule.conditions && rule.conditions.length ? rule.conditions : [null]).map((c, i) => blockRuleCondRow(i, c)).join("")}</div>
              <button class="btn-small" id="br-add-cond">${t("blockrules.form.add_condition")}</button>
            </div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("blockrules.form.action_title")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("blockrules.form.message")} *</label><input id="br-message" value="${esc(action.message || "")}"></div>
            <div class="form-group"><label>${t("blockrules.form.status")}</label><input id="br-status" type="number" min="400" max="599" value="${action.status || 403}"></div>
            <div class="form-group"><label>${t("blockrules.form.code")}</label><input id="br-code" value="${esc(action.code || "client_blocked")}"></div>
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-small btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-small btn-primary" id="br-save">${t("action.save")}</button>
      </div>`, { drawer: true });

    const condsEl = document.getElementById("br-conds");
    condsEl.addEventListener("click", (e) => {
      if (e.target.classList.contains("brc-del")) e.target.closest(".blockrule-cond-row").remove();
    });
    document.getElementById("br-add-cond").addEventListener("click", () => {
      condsEl.insertAdjacentHTML("beforeend", blockRuleCondRow(condsEl.children.length, null));
    });

    document.getElementById("br-save").addEventListener("click", async () => {
      const name = document.getElementById("br-name").value.trim();
      const message = document.getElementById("br-message").value.trim();
      if (!name || !message) { alert(t("blockrules.form.err_required")); return; }
      const conditions = [...condsEl.querySelectorAll(".blockrule-cond-row")].map((row) => ({
        field: row.querySelector(".brc-field").value.trim(),
        op: row.querySelector(".brc-op").value,
        value: row.querySelector(".brc-value").value,
      })).filter((c) => c.field);
      if (conditions.length === 0) { alert(t("blockrules.form.err_no_conditions")); return; }
      const status = parseInt(document.getElementById("br-status").value, 10) || 403;
      const code = document.getElementById("br-code").value.trim() || "client_blocked";
      const body = JSON.stringify({
        name,
        enabled: document.getElementById("br-enabled").checked,
        conditions,
        action: { message, status, code },
      });
      try {
        let resp;
        if (isEdit) {
          resp = await api(`/admin/client-block-rules/${encodeURIComponent(rule.name)}`, { method: "PUT", body, skipConfirm: true });
        } else {
          resp = await api("/admin/client-block-rules", { method: "POST", body, skipConfirm: true });
        }
        hideModal();
        await loadBlockRules();
        if (resp && resp.blocklist_enabled === false) {
          alert(t("blockrules.switch_off"));
        }
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  // ── Admin: Config Page ────────────────────────────────

  let _configCache = null;

  async function loadConfigPage() {
    const wrap = document.getElementById("config-page-wrap");
    if (!wrap) return;
    wrap.innerHTML = '<p class="loading">' + t("common.loading") + "</p>";
    try {
      const cfg = await api("/admin/config");
      _configCache = cfg;
      // Retention is DB-authoritative — the live adopted policy comes from
      // the prompt-log status endpoint, not the YAML snapshot. Best-effort:
      // on failure the form falls back to the YAML section value (which is
      // the authority in no-DB mode anyway).
      let liveRetention = null;
      try {
        const st = await api("/admin/prompt-log/status");
        liveRetention = (st && st.retention) || null;
      } catch (e) { /* fall back to YAML value */ }
      // Audit-log retention + partition status (DB-authoritative, KV-only —
      // no YAML home). Best-effort: on failure the card renders defaults.
      let liveReqLog = null;
      try {
        liveReqLog = await api("/admin/request-log/retention");
      } catch (e) { /* card falls back to defaults */ }
      wrap.innerHTML = renderConfigPage(cfg, liveRetention, liveReqLog);
      wireConfigPage(cfg);
    } catch (err) {
      // Fail visibly with a retry path — the old plain-error markup offered
      // no way to recover without a full page reload.
      wrap.innerHTML =
        '<div style="text-align:center;padding:32px 16px">' +
        '<p style="color:var(--danger);margin:0 0 12px">' + esc(err.message) + "</p>" +
        '<button id="btn-cfg-retry" class="btn-small btn-primary">' +
        esc(t("action.refresh")) + "</button></div>";
      const retryBtn = document.getElementById("btn-cfg-retry");
      if (retryBtn) retryBtn.addEventListener("click", () => loadConfigPage());
    }
  }

  // ── Config page: grouped horizontal tabs + workspace panel ────
  // Reference layout: three group cards (Runtime / Traffic / Routing) sit
  // side by side above the workspace; each group holds underline-style tab
  // buttons. Below them one full-width panel shows the active section with
  // a head (title + description), content body, and a draft footer.
  // Clicking a tab is pure DOM toggle (no HTTP); the active section is
  // persisted in sessionStorage so a refresh keeps you on the same card.
  function renderConfigPage(cfg, liveRetention, liveReqLog) {
    // kind maps a panel to its save dispatch in saveConfigSectionKind —
    // panels without a kind (cost templates / model list) are CRUD or
    // jump-only and get no draft footer. desc is the i18n key for the
    // one-line description under the workspace head.
    const items = [
      { group: "runtime", section: "runtime-server",       kind: "server",          desc: "server",          label: t("config.section.server"),                    html: renderCardServer(cfg.server || {}) },
      { group: "runtime", section: "runtime-general",      kind: "general",         desc: "general",         label: t("config.section.general_settings"),         html: renderCardGeneral(cfg.general_settings || {}, cfg.router_settings || {}) },
      { group: "runtime", section: "runtime-health",       kind: "health_check",    desc: "health",          label: t("config.section.deployment_health_check"),  html: renderCardHealthCheck(cfg.deployment_health_check || {}) },
      { group: "runtime", section: "runtime-prompt-log",   kind: "prompt_log",      desc: "prompt_log",      label: t("config.section.prompt_log"),                html: renderCardPromptLog(cfg.prompt_log || {}, liveRetention) },
      { group: "runtime", section: "runtime-trace",        kind: "trace",           desc: "trace",           label: t("config.section.trace"),                     html: renderCardTrace(cfg.trace || {}) },
      { group: "runtime", section: "runtime-request-log",  kind: "request_log",     desc: "request_log",     label: t("config.tab.request_log"),                   html: renderCardRequestLogRetention(liveReqLog) },
      { group: "traffic", section: "traffic-rate-limit",   kind: "rate_limit",      desc: "rate_limit",      label: t("config.section.rate_limit"),                html: renderCardRateLimit(cfg.rate_limit || {}) },
      { group: "traffic", section: "traffic-blockrules",  kind: "client_blocklist", desc: "blockrules",      label: t("config.section.client_blocklist"),          html: renderCardBlockRules(cfg.client_blocklist || {}) },
      { group: "traffic", section: "traffic-plans",       kind: "plan_defaults",   desc: "plans",           label: t("config.section.plan_settings"),             html: renderCardPlanSettings(cfg.plan_settings || {}, cfg) },
      { group: "routing", section: "routing-router",      kind: "router",          desc: "router",          label: t("config.section.router_settings"),           html: renderCardRouter(cfg.router_settings || {}) },
      { group: "routing", section: "routing-cost",                               desc: "cost",            label: t("config.section.cost_templates"),            html: renderCardCostTemplates(cfg.cost_templates || []) },
      { group: "routing", section: "routing-model-list",                         desc: "model_list",      label: t("config.section.model_list"),                html: renderCardModelList(cfg.model_list || []) },
      { group: "routing", section: "routing-responses",  kind: "responses",        desc: "responses",       label: t("config.section.responses"),                 html: renderCardResponses(cfg.general_settings || {}) },
    ];
    const groupLabels = {
      runtime: t("config.group.runtime"),
      traffic: t("config.group.traffic"),
      routing: t("config.group.routing"),
    };
    const groups = ["runtime", "traffic", "routing"];
    const tabGroups = groups.map((g) => {
      const tabs = items.filter((i) => i.group === g).map((i) => `
        <button type="button" class="config-side-link" data-config-section="${i.section}" aria-pressed="false">
          <span>${esc(i.label)}</span>
          <i class="cfg-dirty-dot" hidden aria-hidden="true"></i>
        </button>`).join("");
      return `<div class="config-side-group">
        <h2 class="config-side-group-title">${esc(groupLabels[g])}</h2>
        <div class="cfg-child-tabs" role="group" aria-label="${esc(groupLabels[g])}">${tabs}</div>
      </div>`;
    }).join("");
    const panels = items.map((i) => `
      <div class="config-main-section" data-config-section="${i.section}" hidden>
        <div class="cfg-section-head">
          <div>
            <h3>${esc(i.label)}</h3>
            <p class="cfg-description">${esc(t("config.desc." + i.desc))}</p>
          </div>
        </div>
        <div class="cfg-content">${i.html}</div>
        ${i.kind ? `
        <div class="cfg-footer" data-cfg-kind="${i.kind}">
          <span class="cfg-footer-status" role="status">${esc(t("config.dirty.none"))}</span>
          <div class="cfg-footer-actions">
            <button type="button" class="btn-small btn-secondary" data-cfg-revert disabled>${esc(t("config.dirty.revert"))}</button>
            <button type="button" class="btn-primary btn-small" data-cfg-review disabled>${esc(t("config.dirty.review"))}</button>
          </div>
        </div>` : ""}
      </div>`).join("");
    return `
      <div class="config-page">
        <nav class="cfg-all-tabs" aria-label="${esc(t("config.title"))}">${tabGroups}</nav>
        <main class="config-main">${panels}</main>
      </div>
    `;
  }

  function fieldTipHTML(opts) {
    return opts.tip ? ` ${tip(opts.tip)}` : "";
  }
  function fieldText(id, label, value, opts = {}) {
    const v = value === null || value === undefined ? "" : String(value);
    const placeholder = opts.placeholder ? ` placeholder="${esc(opts.placeholder)}"` : "";
    const type = opts.type || "text";
    return `<div class="form-group${opts.full ? " field-full" : ""}"><label for="${id}">${esc(label)}${fieldTipHTML(opts)}</label><input id="${id}" type="${type}" value="${esc(v)}"${placeholder}></div>`;
  }
  function fieldNum(id, label, value, opts = {}) {
    const v = value === null || value === undefined ? "" : String(value);
    const input = `<input id="${id}" type="number" value="${esc(v)}" ${opts.min !== undefined ? `min="${opts.min}"` : ""} ${opts.step ? `step="${opts.step}"` : ""}${opts.disabled ? " disabled" : ""}>`;
    // Unit suffix chip (seconds / MB / …) — opts.unit is an i18n key.
    const unit = opts.unit ? `<div class="cfg-input-unit">${input}<span class="cfg-unit">${esc(t(opts.unit))}</span></div>` : input;
    return `<div class="form-group${opts.full ? " field-full" : ""}"><label for="${id}">${esc(label)}${fieldTipHTML(opts)}</label>${unit}</div>`;
  }
  function fieldCheckbox(id, label, checked, opts = {}) {
    const note = opts.note ? `<div class="field-note-danger">${esc(opts.note)}</div>` : "";
    const dis = opts.disabled ? " disabled" : "";
    return `<div class="form-group field-checkbox"><input id="${id}" type="checkbox" ${checked ? "checked" : ""}${dis}><label for="${id}">${esc(label)}${fieldTipHTML(opts)}</label>${note}</div>`;
  }
  function fieldSelect(id, label, options, selected, opts = {}) {
    const opts2 = options.map((o) => {
      const val = typeof o === "string" ? o : o.value;
      const txt = typeof o === "string" ? o : o.label;
      const dis = typeof o === "string" ? false : !!o.disabled;
      return `<option value="${esc(val)}" ${val === selected ? "selected" : ""}${dis ? " disabled" : ""}>${esc(txt)}</option>`;
    }).join("");
    return `<div class="form-group"><label for="${id}">${esc(label)}${fieldTipHTML(opts)}</label><select id="${id}">${opts2}</select></div>`;
  }
  function fieldTextarea(id, label, value, opts = {}) {
    const v = value === null || value === undefined ? "" : typeof value === "string" ? value : JSON.stringify(value, null, 2);
    return `<div class="form-group field-full"><label for="${id}">${esc(label)}${fieldTipHTML(opts)}</label><textarea id="${id}" rows="${opts.rows || 3}" style="font-family:var(--mono);font-size:12px">${esc(v)}</textarea></div>`;
  }

  function renderCardServer(s) {
    return `<div class="form-card" data-section="server">
      <div class="form-card-title">${t("config.section.server")}</div>
      <div class="form-card-grid">
        ${fieldText("cfg-server-host", t("config.field.host"), s.host, {})}
        ${fieldNum("cfg-server-port", t("config.field.port"), s.port, { min: 1 })}
        ${fieldNum("cfg-server-workers", t("config.field.workers"), s.workers, { min: 1 })}
      </div>
    </div>`;
  }

  function renderCardGeneral(g, router) {
    const masked = (v) => v ? "****" : "(" + t("common.none_option") + ")";
    return `<div class="form-card" data-section="general">
      <div class="form-card-title">${t("config.section.general_settings")}</div>
      <div class="form-card-grid">
        <div class="form-group"><label>${t("config.field.master_key")}</label><input value="${esc(masked(g.master_key))}" readonly style="opacity:.6"></div>
        <div class="form-group"><label>${t("config.field.database_url")}</label><input value="${esc(masked(g.database_url))}" readonly style="opacity:.6"></div>
        <div class="form-group field-full"><label for="cfg-gen-user-tag-hdr">${t("config.field.user_tag_headers")} ${tip(t("tip.config.user_tag_headers"))}</label><input id="cfg-gen-user-tag-hdr" value="${esc((g.user_tag_headers || []).join(", "))}" placeholder="X-User-Tag, X-Request-Id, X-Trace-Id"></div>
        ${fieldCheckbox("cfg-gen-priority-hdr", t("config.field.enable_priority_header"), router.enable_priority_header, { tip: t("tip.config.enable_priority_header") })}
        ${fieldCheckbox("cfg-gen-strip-cc", t("config.field.strip_claude_code_attribution"), router.strip_claude_code_attribution, { tip: t("tip.config.strip_claude_code_attribution") })}
        ${fieldFullList("cfg-gen-forward-hdrs", t("config.field.forward_client_headers"), router.forward_client_headers || [], {})}
      </div>
      <p class="modal-hint">${t("config.tip.master_key_readonly")}</p>
    </div>`;
  }

  function fieldFullList(id, label, list, opts = {}) {
    const v = Array.isArray(list) ? list.join(", ") : "";
    return `<div class="form-group field-full"><label for="${id}">${esc(label)}</label><input id="${id}" value="${esc(v)}" placeholder="comma-separated"></div>`;
  }

  function renderCardRateLimit(r) {
    const enabled = r.enabled !== false;
    return `<div class="form-card" data-section="rate_limit">
      <div class="form-card-title">${t("config.section.rate_limit")}</div>
      <div class="form-card-grid">
        <div class="form-group field-checkbox"><input id="cfg-rl-enabled" type="checkbox" ${enabled ? "checked" : ""}><label for="cfg-rl-enabled">${t("config.field.rate_limit_enabled")}</label></div>
        ${fieldNum("cfg-rl-default-rpm", t("config.field.default_rpm"), r.default_rpm, { min: 0 })}
        ${fieldNum("cfg-rl-default-tpm", t("config.field.default_tpm"), r.default_tpm, { min: 0 })}
        ${fieldTextarea("cfg-rl-windows", t("config.field.window_limits"), r.window_limits || [], { rows: 2 })}
      </div>
      <p class="modal-hint">${t("config.tip.rate_limit_scope")}</p>
    </div>`;
  }

  function renderCardPlanSettings(p, cfg) {
    const planRows = (cfg && cfg.plan_settings && cfg.plan_settings.plans) ? Object.keys(cfg.plan_settings.plans) : [];
    const planOptions = [{ value: "", label: "(" + t("common.none_option") + ")" }].concat(planRows.map((n) => ({ value: n, label: n })));
    return `<div class="form-card" data-section="plan_settings">
      <div class="form-card-title">${t("config.section.plan_settings")}</div>
      <div class="form-card-grid">
        ${fieldSelect("cfg-ps-default-plan", t("config.field.default_plan"), planOptions, p.default_plan || "", {})}
        ${fieldSelect("cfg-ps-default-team-plan", t("config.field.default_team_plan"), planOptions, p.default_team_plan || "", {})}
      </div>
      <p class="modal-hint">${t("config.tip.manage_plans_on_plans_page")}</p>
    </div>`;
  }

  function renderCardHealthCheck(h) {
    return `<div class="form-card" data-section="deployment_health_check">
      <div class="form-card-title">${t("config.section.deployment_health_check")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-hc-auto-off", t("config.field.auto_offline_enabled"), h.auto_offline_enabled, {})}
        ${fieldCheckbox("cfg-hc-auto-rec", t("config.field.auto_recovery_enabled"), h.auto_recovery_enabled, {})}
        ${fieldText("cfg-hc-path", t("config.field.path"), h.path, {})}
        ${fieldNum("cfg-hc-failure-thr", t("config.field.failure_threshold"), h.failure_threshold, { min: 1 })}
        ${fieldNum("cfg-hc-recovery-thr", t("config.field.recovery_threshold"), h.recovery_threshold, { min: 1 })}
        ${fieldNum("cfg-hc-offline-int", t("config.field.offline_check_interval_secs"), h.offline_check_interval_secs, { min: 1, unit: "config.unit.seconds" })}
        ${fieldNum("cfg-hc-recovery-int", t("config.field.recovery_check_interval_secs"), h.recovery_check_interval_secs, { min: 1, unit: "config.unit.seconds" })}
        ${fieldCheckbox("cfg-hc-req-fail-auto", t("config.field.request_failure_auto_offline_enabled"), h.request_failure_auto_offline_enabled, {})}
        ${fieldNum("cfg-hc-req-fail-thr", t("config.field.request_failure_threshold"), h.request_failure_threshold, { min: 1 })}
      </div>
    </div>`;
  }

  function renderCardResponses(g) {
    // general_settings.responses_store (Response.md §6.8): persisted
    // continuation for /v1/responses. Absent block ≡ defaults.
    const rs = (g.responses_store = g.responses_store || {});
    return `<div class="form-card" data-section="responses_store">
      <div class="form-card-title">${t("config.section.responses")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-resp-enabled", t("responses.enabled"), rs.enabled !== false, { tip: t("tip.responses.enabled") })}
        ${fieldNum("cfg-resp-ttl", t("responses.ttl"), rs.ttl_secs ?? 2592000, { min: 60, tip: t("tip.responses.ttl"), unit: "config.unit.seconds" })}
        ${fieldNum("cfg-resp-max-items", t("responses.max_items"), rs.max_history_items ?? 1000, { min: 1, tip: t("tip.responses.max_items") })}
      </div>
    </div>`;
  }

  // liveRetention: the DB-adopted retention policy from the prompt-log
  // status endpoint (DB mode). Null → render from the YAML section value
  // (no-DB mode, where YAML is the authority).
  function renderCardPromptLog(p, liveRetention) {
    const o = (p && p.otlp) || {};
    const seg = (p && p.segment) || {};
    const r = liveRetention || (p && p.retention) || {};
    return `<div class="form-card" data-section="prompt_log">
      <div class="form-card-title">${t("config.section.prompt_log")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-pl-enabled", t("config.field.enabled"), p.enabled, {})}
        ${fieldText("cfg-pl-dir", t("config.field.dir"), p.dir, { full: true })}
        ${fieldCheckbox("cfg-pl-capture", t("config.field.capture_raw_upstream"), p.capture_raw_upstream, { note: t("config.tip.capture_raw_upstream") })}
        ${fieldFullList("cfg-pl-excluded-keys", t("config.field.excluded_keys"), p.excluded_keys || [], {})}
        ${fieldFullList("cfg-pl-excluded-teams", t("config.field.excluded_teams"), p.excluded_teams || [], {})}
        ${fieldFullList("cfg-pl-record-headers", t("config.field.record_headers"), p.record_headers || [], {})}
      </div>

      <div class="form-card-subtitle">${t("config.section.prompt_log_segment")}</div>
      <div class="form-card-grid">
        ${fieldNum("cfg-pl-seg-max-mb", t("config.field.seg_max_mb"), seg.max_segment_mb ?? 512, { min: 16, tip: t("config.tip.seg_max_mb"), unit: "config.unit.mb" })}
      </div>

      <div class="form-card-subtitle">${t("config.section.prompt_log_retention")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-pl-ret-enabled", t("config.field.ret_enabled"), !!r.enabled, { tip: t("config.tip.ret_enabled") })}
        ${fieldNum("cfg-pl-ret-max-age", t("config.field.ret_max_age"), r.max_age_days ?? 7, { min: 0, tip: t("config.tip.ret_max_age"), unit: "config.unit.days" })}
        ${fieldNum("cfg-pl-ret-max-total-gb", t("config.field.ret_max_total_gb"), r.max_total_gb ?? 0, { min: 0, tip: t("config.tip.ret_max_total_gb"), unit: "config.unit.gb" })}
        ${fieldNum("cfg-pl-ret-disk-pct", t("config.field.ret_disk_pct"), r.disk_pct_watermark ?? 90, { min: 0, tip: t("config.tip.ret_disk_pct"), unit: "config.unit.pct" })}
      </div>

      <details class="form-card-collapsible cfg-advanced" id="cfg-pl-advanced">
        <summary><span>${t("config.advanced")}</span></summary>
        <div class="form-card-subtitle">${t("config.section.prompt_log_otlp")}</div>
        <div class="form-card-grid">
          ${fieldCheckbox("cfg-pl-otlp-enabled", t("config.field.otlp_enabled"), o.enabled, { tip: t("config.tip.prompt_log_otlp") })}
          <div class="form-group field-full">
            <label>${t("config.field.otlp_endpoint")} ${tip(t("config.tip.otlp_endpoint"))}</label>
            <div id="cfg-pl-otlp-ping" class="otlp-ping-row" data-state="unknown">
              <span class="otlp-ping-dot"></span>
              <span class="otlp-ping-text">${t("config.tip.otlp_ping_unknown")}</span>
            </div>
            <div class="otlp-endpoint-row">
              <input id="cfg-pl-otlp-endpoint" type="text" value="${esc(o.endpoint || "")}" placeholder="http://otel-collector:4318">
              <button type="button" id="cfg-pl-otlp-test" class="btn-small btn-secondary">${t("action.test")}</button>
            </div>
          </div>
          ${fieldText("cfg-pl-otlp-service-name", t("config.field.otlp_service_name"), o.service_name, { placeholder: "boom-gateway", tip: t("config.tip.otlp_service_name") })}
          ${fieldText("cfg-pl-otlp-service-version", t("config.field.otlp_service_version"), o.service_version || "", { placeholder: t("config.tip.otlp_service_version_default"), tip: t("config.tip.otlp_service_version_default") })}
          ${fieldNum("cfg-pl-otlp-timeout-secs", t("config.field.otlp_timeout_secs"), o.timeout_secs, { min: 1, tip: t("config.tip.otlp_timeout_secs"), unit: "config.unit.seconds" })}
          ${fieldNum("cfg-pl-otlp-batch-size", t("config.field.otlp_batch_size"), o.batch_size, { min: 1, tip: t("config.tip.otlp_batch_size") })}
          ${fieldNum("cfg-pl-otlp-flush-interval-secs", t("config.field.otlp_flush_interval_secs"), o.flush_interval_secs, { min: 1, tip: t("config.tip.otlp_flush_interval_secs"), unit: "config.unit.seconds" })}
          ${fieldNum("cfg-pl-otlp-max-attribute-bytes", t("config.field.otlp_max_attribute_bytes"), o.max_attribute_bytes, { min: 256, step: 256, tip: t("config.tip.otlp_max_attribute_bytes") })}
          ${fieldNum("cfg-pl-otlp-max-queue-size", t("config.field.otlp_max_queue_size"), o.max_queue_size, { min: 100, step: 100, tip: t("config.tip.otlp_max_queue_size") })}
          ${fieldNum("cfg-pl-otlp-max-queue-bytes", t("config.field.otlp_max_queue_bytes"), o.max_queue_bytes ?? 67108864, { min: 0, step: 1048576, tip: t("config.tip.otlp_max_queue_bytes") })}
          ${fieldTextarea("cfg-pl-otlp-headers", t("config.field.otlp_headers"), o.headers || {}, { rows: 3, tip: t("config.tip.otlp_headers") })}
        </div>
      </details>
    </div>`;
  }

  // liveReqLog: GET /admin/request-log/retention — the DB-adopted audit-log
  // retention policy plus live partition status. Null (fetch fail) → unknown
  // state: fields disabled so the rendered defaults can never be saved over
  // the DB-authoritative policy (no-DB mode returns an object with
  // supported:false, which renders the unsupported hint instead).
  function renderCardRequestLogRetention(s) {
    const unknown = s == null;
    const st = s || {};
    const parts = Array.isArray(st.partitions) ? st.partitions : [];
    let statusKey;
    if (unknown) statusKey = "config.tip.reqlog_unknown";
    else if (st.supported === false) statusKey = "config.tip.reqlog_unsupported";
    else if (st.partitioned) statusKey = "config.tip.reqlog_partitioned";
    else statusKey = "config.tip.reqlog_plain";
    const status = t(statusKey, { count: parts.length });
    return `<div class="form-card" data-section="request_log">
      <div class="form-card-title">${t("config.section.request_log")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-rl-ret-enabled", t("config.field.reqlog_enabled"), !!st.enabled, { tip: t("config.tip.reqlog_enabled"), disabled: unknown })}
        ${fieldNum("cfg-rl-ret-max-age", t("config.field.reqlog_max_age"), st.max_age_days ?? 30, { min: 1, tip: t("config.tip.reqlog_max_age"), unit: "config.unit.days", disabled: unknown })}
      </div>
      <p class="modal-hint">${esc(status)}</p>
    </div>`;
  }

  function renderCardTrace(p) {
    const o = (p && p.otlp) || {};
    const f = (p && p.report_filter) || {};
    const m = (p && p.metrics) || {};
    return `<div class="form-card" data-section="trace">
      <div class="form-card-title">${t("config.section.trace")}</div>
      <div class="form-card-grid">
        <div class="field-full trace-checkbox-row">
          ${fieldCheckbox("cfg-tr-enabled", t("config.field.trace_enabled"), p.enabled, { tip: t("config.tip.trace_enabled") })}
          <div id="cfg-tr-capture-body-field"${p.enabled ? "" : " hidden"}>
            ${fieldCheckbox("cfg-tr-capture-body", t("config.field.trace_capture_body"), p.capture_body !== false, { tip: t("config.tip.trace_capture_body") })}
          </div>
          <div id="cfg-tr-propagate-only-field"${p.enabled ? " hidden" : ""}>
            ${fieldCheckbox("cfg-tr-propagate-only", t("config.field.trace_propagate_only"), p.propagate_only !== false, { tip: t("config.tip.trace_propagate_only") })}
          </div>
          <div id="cfg-tr-export-without-traceparent-field"${p.enabled ? "" : " hidden"}>
            ${fieldCheckbox("cfg-tr-export-without-traceparent", t("config.field.trace_export_without_traceparent"), p.export_without_traceparent === true, { tip: t("config.tip.trace_export_without_traceparent") })}
          </div>
        </div>
        <div id="cfg-tr-max-body-field" class="field-full"${!p.enabled || p.capture_body === false ? " hidden" : ""}>
          ${fieldNum("cfg-tr-max-body-bytes", t("config.field.trace_max_body_bytes"), p.max_body_bytes || 16384, { min: 256, step: 256, tip: t("config.tip.trace_max_body_bytes") })}
        </div>
        <div id="cfg-tr-metrics-field" class="field-full trace-metrics-row"${p.enabled ? "" : " hidden"}>
          ${fieldCheckbox("cfg-tr-metrics-enabled", t("config.field.trace_metrics_enabled"), !!m.enabled, { tip: t("config.tip.trace_metrics_enabled") })}
        </div>
      </div>

      <details class="form-card-collapsible cfg-advanced" id="cfg-tr-advanced"${p.enabled ? "" : " hidden"}>
        <summary><span>${t("config.advanced")}</span></summary>
        <div id="cfg-tr-filter-section"${p.enabled ? "" : " hidden"}>
          <div class="form-card-subtitle">${t("config.section.trace_filter")}</div>
          <div class="form-card-grid">
            ${fieldFullList("cfg-tr-filter-keys", t("config.field.trace_tracestate_keys"), f.tracestate_keys || [], {})}
            ${fieldText("cfg-tr-filter-regex", t("config.field.trace_trace_id_regex"), f.trace_id_regex || "", { full: true, tip: t("config.tip.trace_trace_id_regex") })}
          </div>
        </div>

        <div id="cfg-tr-otlp-section"${p.enabled ? "" : " hidden"}>
          <div class="form-card-subtitle">${t("config.section.trace_otlp")}</div>
          <div class="form-card-grid">
            ${fieldCheckbox("cfg-tr-otlp-enabled", t("config.field.otlp_enabled"), o.enabled, { tip: t("config.tip.trace_otlp") })}
            <div class="form-group field-full">
              <label>${t("config.field.otlp_endpoint")} ${tip(t("config.tip.otlp_endpoint"))}</label>
              <div id="cfg-tr-otlp-ping" class="otlp-ping-row" data-state="unknown">
                <span class="otlp-ping-dot"></span>
                <span class="otlp-ping-text">${t("config.tip.otlp_ping_unknown")}</span>
              </div>
              <div class="otlp-endpoint-row">
                <input id="cfg-tr-otlp-endpoint" type="text" value="${esc(o.endpoint || "")}" placeholder="http://otel-collector:4318">
                <button type="button" id="cfg-tr-otlp-test" class="btn-small btn-secondary">${t("action.test")}</button>
              </div>
            </div>
            ${fieldText("cfg-tr-otlp-service-name", t("config.field.otlp_service_name"), o.service_name, { placeholder: "boom-gateway", tip: t("config.tip.otlp_service_name") })}
            ${fieldText("cfg-tr-otlp-service-version", t("config.field.otlp_service_version"), o.service_version || "", { placeholder: t("config.tip.otlp_service_version_default"), tip: t("config.tip.otlp_service_version_default") })}
            ${fieldNum("cfg-tr-otlp-timeout-secs", t("config.field.otlp_timeout_secs"), o.timeout_secs, { min: 1, tip: t("config.tip.otlp_timeout_secs"), unit: "config.unit.seconds" })}
            ${fieldNum("cfg-tr-otlp-batch-size", t("config.field.otlp_batch_size"), o.batch_size, { min: 1, tip: t("config.tip.otlp_batch_size") })}
            ${fieldNum("cfg-tr-otlp-flush-interval-secs", t("config.field.otlp_flush_interval_secs"), o.flush_interval_secs, { min: 1, tip: t("config.tip.otlp_flush_interval_secs"), unit: "config.unit.seconds" })}
            ${fieldNum("cfg-tr-otlp-max-attribute-bytes", t("config.field.otlp_max_attribute_bytes"), o.max_attribute_bytes, { min: 256, step: 256, tip: t("config.tip.otlp_max_attribute_bytes") })}
            ${fieldNum("cfg-tr-otlp-max-queue-size", t("config.field.otlp_max_queue_size"), o.max_queue_size, { min: 100, step: 100, tip: t("config.tip.otlp_max_queue_size") })}
            ${fieldNum("cfg-tr-otlp-max-queue-bytes", t("config.field.otlp_max_queue_bytes"), o.max_queue_bytes ?? 67108864, { min: 0, step: 1048576, tip: t("config.tip.otlp_max_queue_bytes") })}
            ${fieldTextarea("cfg-tr-otlp-headers", t("config.field.otlp_headers"), o.headers || {}, { rows: 3, tip: t("config.tip.otlp_headers") })}
          </div>
        </div>
      </details>
    </div>`;
  }

  // Schedule-policy options. L2 (kvc_aware) is selectable in all builds.
  function buildPolicyOptions() {
    return [
      { value: "round_robin", label: "L0 round_robin" },
      { value: "shuffle", label: "L0 shuffle" },
      { value: "key_affinity", label: "L1 key_affinity" },
      { value: "kvc_aware", label: "L2 kvc_aware" },
    ];
  }

  function renderCardRouter(r) {
    return `<div class="form-card" data-section="router_settings">
      <div class="form-card-title">${t("config.section.router_settings")}</div>
      <div class="form-card-grid">
        ${fieldSelect("cfg-rs-policy", t("config.field.schedule_policy"), buildPolicyOptions(),
          r.schedule_policy || "round_robin", { tip: t("tip.config.schedule_policy") })}
        ${fieldNum("cfg-rs-affinity-ctx", t("config.field.key_affinity_context_threshold"), r.key_affinity_context_threshold || 0, { min: 0, tip: t("tip.config.key_affinity_context_threshold") })}
        ${fieldNum("cfg-rs-affinity-ttl", t("config.field.key_affinity_ttl_secs"), r.key_affinity_ttl_secs || 3600, { min: 0, step: 1, tip: t("tip.config.key_affinity_ttl_secs"), unit: "config.unit.seconds" })}
        ${fieldNum("cfg-rs-affinity-rebal", t("config.field.rebalance_threshold"), r.rebalance_threshold || 20, { min: 1, step: 1, tip: t("tip.config.rebalance_threshold") })}
        ${fieldNum("cfg-rs-flow-timeout", t("config.field.flow_control_queue_timeout_secs"), r.flow_control_queue_timeout_secs || 1200, { min: 1, step: 1, tip: t("tip.config.flow_control_queue_timeout_secs"), unit: "config.unit.seconds" })}
      </div>
      <details class="form-card-collapsible" id="cfg-kvc-details">
        <summary>
          <span>${t("config.section.kvc_aware")}</span>
        </summary>
        <p class="modal-hint">${t("config.tip.kvc_aware")}</p>
        <div class="form-card-grid">
          ${fieldNum("cfg-kvc-max-blocks", t("config.field.max_blocks"), (r.kvc_aware || {}).max_blocks, { min: 1 })}
          ${fieldNum("cfg-kvc-ttl", t("config.field.router_ttl_secs"), (r.kvc_aware || {}).router_ttl_secs, { min: 0, step: 1, unit: "config.unit.seconds" })}
          ${fieldNum("cfg-kvc-idle-penalty", t("config.field.idle_cache_penalty_pct"), (r.kvc_aware || {}).idle_cache_penalty_pct ?? 40, { min: 0, step: 1, tip: t("tip.config.idle_cache_penalty_pct") })}
          ${fieldNum("cfg-kvc-dual-full-penalty", t("config.field.dual_full_base_penalty_pct"), (r.kvc_aware || {}).dual_full_base_penalty_pct ?? 300, { min: 0, step: 1, tip: t("tip.config.dual_full_base_penalty_pct") })}
        </div>
      </details>
    </div>`;
  }

  function renderCardCostTemplates(templates) {
    const rows = (templates || []).map((tpl, i) => `
      <tr>
        <td><strong>${esc(tpl.name)}</strong></td>
        <td>${esc(tpl.input_cost_per_million_tokens ?? "-")}</td>
        <td>${esc(tpl.cached_input_cost_per_million_tokens ?? "-")}</td>
        <td>${esc(tpl.output_cost_per_million_tokens ?? "-")}</td>
        <td>
          <button class="btn-small" onclick="window._editCostTemplate('${esc(tpl.name)}')">${t("action.edit")}</button>
          <button class="btn-small is-danger" onclick="window._deleteCostTemplate('${esc(tpl.name)}')">${t("action.delete")}</button>
        </td>
      </tr>
    `).join("");
    return `<div class="form-card" data-section="cost_templates">
      <div class="form-card-title">${t("config.section.cost_templates")}</div>
      <div class="modal-table-wrap">
        <table class="modal-table">
          <thead><tr><th>${t("config.field.name")}</th><th>${t("config.field.input_cost_per_million_tokens")}</th><th>${t("config.field.cached_input_cost_per_million_tokens")}</th><th>${t("config.field.output_cost_per_million_tokens")}</th><th>${t("common.actions")}</th></tr></thead>
          <tbody>${rows || `<tr><td colspan="5" class="muted">${t("common.no_data")}</td></tr>`}</tbody>
        </table>
      </div>
      <div class="form-card-actions">
        <button class="btn-primary btn-small" onclick="window._addCostTemplate()">${t("config.action.add_template")}</button>
      </div>
    </div>`;
  }

  function renderCardBlockRules(cb) {
    // DB mode: `enabled` comes from boom_client_blocklist_state via the
    // config snapshot. No-DB mode: it comes from the YAML section (absent
    // section → OFF, matching build_block_rules_from_config).
    const enabled = !!cb && cb.enabled === true;
    return `<div class="form-card" data-section="client_blocklist">
      <div class="form-card-title">${t("config.section.client_blocklist")}</div>
      <div class="form-card-grid">
        ${fieldCheckbox("cfg-bl-enabled", t("config.field.blocklist_enabled"), enabled, {})}
      </div>
      <p class="modal-hint">${t("blockrules.hint")}</p>
      <div id="blockrules-table-wrap" style="margin-bottom:12px"><p class="loading">${t("common.loading")}</p></div>
      <div class="form-card-actions">
        <button class="btn-small" id="btn-new-blockrule">${t("blockrules.add")}</button>
      </div>
    </div>`;
  }

  function renderCardModelList(modelList) {
    const count = (modelList || []).length;
    return `<div class="form-card" data-section="model_list">
      <div class="form-card-title">${t("config.section.model_list")}</div>
      <p>${t("config.tip.model_list_count", { count })}</p>
      <div class="form-card-actions">
        <button class="btn-primary btn-small" onclick="window.location.hash='#/admin/models'">${t("config.action.manage_models")}</button>
      </div>
    </div>`;
  }

  function syncTraceFields() {
    const traceEnabled = document.getElementById("cfg-tr-enabled").checked;
    const captureBody = document.getElementById("cfg-tr-capture-body").checked;
    document.getElementById("cfg-tr-capture-body-field").hidden = !traceEnabled;
    document.getElementById("cfg-tr-max-body-field").hidden = !traceEnabled || !captureBody;
    document.getElementById("cfg-tr-propagate-only-field").hidden = traceEnabled;
    document.getElementById("cfg-tr-export-without-traceparent-field").hidden = !traceEnabled;
    document.getElementById("cfg-tr-metrics-field").hidden = !traceEnabled;
    document.getElementById("cfg-tr-filter-section").hidden = !traceEnabled;
    document.getElementById("cfg-tr-otlp-section").hidden = !traceEnabled;
    document.getElementById("cfg-tr-advanced").hidden = !traceEnabled;
  }

  async function wireConfigPage(cfg) {
    document.getElementById("cfg-tr-enabled").addEventListener("change", syncTraceFields);
    document.getElementById("cfg-tr-capture-body").addEventListener("change", syncTraceFields);
    // Selecting the L2 policy auto-expands the KV-cache parameter card —
    // those fields only take effect under kvc_aware.
    const policySel = document.getElementById("cfg-rs-policy");
    const kvcDetails = document.getElementById("cfg-kvc-details");
    if (policySel && kvcDetails) {
      policySel.addEventListener("change", () => {
        if (policySel.value === "kvc_aware") kvcDetails.open = true;
      });
    }
    const reloadBtn = document.getElementById("btn-reload-config-page");
    if (reloadBtn) reloadBtn.addEventListener("click", reloadConfigHandler);
    const exportBtn = document.getElementById("btn-export-config");
    if (exportBtn) exportBtn.addEventListener("click", async () => {
      exportBtn.disabled = true;
      try {
        const dl = await api("/admin/config/export", { timeoutMs: 120000 });
        if (dl && dl.content) {
          const blob = new Blob([dl.content], { type: dl.mime || "text/plain" });
          const url = URL.createObjectURL(blob);
          const a = document.createElement("a");
          a.href = url; a.download = dl.filename || "config.yaml";
          document.body.appendChild(a); a.click();
          document.body.removeChild(a); URL.revokeObjectURL(url);
        }
      } catch (err) {
        alert(t("alert.export_config_failed", { message: err.message }));
      } finally {
        exportBtn.disabled = false;
      }
    });
    const writebackBtn = document.getElementById("btn-writeback-config");
    if (writebackBtn) writebackBtn.addEventListener("click", async () => {
      writebackBtn.disabled = true;
      try {
        const data = await api("/admin/config/writeback", { method: "POST", timeoutMs: 120000 });
        alert(data.message || t("alert.writeback_done"));
      } catch (err) {
        alert(t("alert.writeback_failed", { message: err.message }));
      } finally {
        writebackBtn.disabled = false;
      }
    });
    wireConfigSidebar();
    const testBtn = document.getElementById("cfg-pl-otlp-test");
    if (testBtn) testBtn.addEventListener("click", otlpPingOnce);
    const traceTestBtn = document.getElementById("cfg-tr-otlp-test");
    if (traceTestBtn) traceTestBtn.addEventListener("click", traceOtlpPingOnce);
    const btnBlockRule = document.getElementById("btn-new-blockrule");
    if (btnBlockRule) btnBlockRule.addEventListener("click", () => showBlockRuleModal(null));
    // Snapshot AFTER loadBlockRules: that fetch syncs the blocklist switch
    // from the DB value, and the sync must land in the snapshot or the
    // section would instantly report dirty.
    await loadBlockRules();
    buildConfigSearchIndex();
    wireConfigSearch();
    takeConfigSnapshots();
    wireConfigDirtyListeners();
    refreshConfigDirty();
    wireConfigFooters(cfg);
  }

  // ── Config page tabs (Runtime/Traffic/Routing sub-items) ────
  // The active section is persisted in sessionStorage so a page refresh
  // keeps you on the same card. Switching cards is pure DOM toggle (no
  // HTTP), but if the current card has unsaved edits we confirm first.
  const CONFIG_SECTION_KEY = "boom-config-active-section";
  const CONFIG_SECTION_DEFAULT = "runtime-server";
  function wireConfigSidebar() {
    const root = document.querySelector(".config-page");
    if (!root) return;
    const saved = sessionStorage.getItem(CONFIG_SECTION_KEY) || CONFIG_SECTION_DEFAULT;
    selectConfigSection(saved, /*scrollIntoView=*/true);
    root.querySelectorAll(".config-side-link").forEach((link) => {
      link.addEventListener("click", () => {
        const target = link.getAttribute("data-config-section");
        if (!target || target === currentConfigSection()) return;
        (async () => {
          if (!(await leaveCurrentSectionIfDirty())) return;
          selectConfigSection(target, /*scrollIntoView=*/false);
        })();
      });
    });
  }
  function currentConfigSection() {
    const active = document.querySelector(".config-side-link.is-active");
    return active ? active.getAttribute("data-config-section") : CONFIG_SECTION_DEFAULT;
  }
  function selectConfigSection(sectionId, scrollIntoView) {
    const links = document.querySelectorAll(".config-side-link");
    const panels = document.querySelectorAll(".config-main-section");
    links.forEach((l) => {
      const match = l.getAttribute("data-config-section") === sectionId;
      l.classList.toggle("is-active", match);
      l.setAttribute("aria-pressed", String(match));
    });
    panels.forEach((p) => {
      const match = p.getAttribute("data-config-section") === sectionId;
      p.toggleAttribute("hidden", !match);
    });
    sessionStorage.setItem(CONFIG_SECTION_KEY, sectionId);
    if (scrollIntoView) {
      const link = document.querySelector(`.config-side-link[data-config-section="${sectionId}"]`);
      if (link) link.scrollIntoView({ block: "nearest", behavior: "auto" });
    }
  }
  // ── Config draft model: per-section snapshot + live dirty diff ──
  // Each panel is snapshotted right after render (post loadBlockRules sync).
  // The footer shows a live diff count against that snapshot; "revert" rolls
  // the DOM back, "review & save" shows a before/after diff modal and then
  // dispatches the EXISTING per-kind save channel (dedicated endpoints
  // first, batched YAML PUT second). After a successful save,
  // loadConfigPage() re-renders everything and rebuilds snapshots.
  let configSnapshots = {};   // { sectionId: { fieldId: value } }
  let configSearchIndex = { sections: [], fields: [] };

  function configFieldValue(el) {
    return el.type === "checkbox" ? el.checked : el.value;
  }
  function configSectionFields(panel) {
    return [...panel.querySelectorAll("input[id], textarea[id], select[id]")];
  }
  // Label text of a config field, with the "?" tip chip excluded — used for
  // diff rows and search hits.
  function configFieldLabel(el) {
    const panel = el.closest(".config-main-section");
    if (!panel) return "";
    const label = panel.querySelector(`label[for="${el.id}"]`);
    if (!label) return "";
    const clone = label.cloneNode(true);
    clone.querySelectorAll(".field-tip").forEach((n) => n.remove());
    return clone.textContent.replace(/\s+/g, " ").trim();
  }
  function configSectionLabel(sectionId) {
    const link = document.querySelector(`.config-side-link[data-config-section="${sectionId}"]`);
    const span = link && link.querySelector("span");
    return span ? span.textContent.trim() : sectionId;
  }
  function takeConfigSnapshots() {
    configSnapshots = {};
    document.querySelectorAll(".config-main-section").forEach((panel) => {
      const snap = {};
      configSectionFields(panel).forEach((el) => { snap[el.id] = configFieldValue(el); });
      configSnapshots[panel.getAttribute("data-config-section")] = snap;
    });
  }
  function configDirtyCount(sectionId) {
    const snap = configSnapshots[sectionId];
    if (!snap) return 0;
    let n = 0;
    for (const [id, val] of Object.entries(snap)) {
      const el = document.getElementById(id);
      if (el && configFieldValue(el) !== val) n++;
    }
    return n;
  }
  function refreshConfigDirty() {
    document.querySelectorAll(".config-main-section").forEach((panel) => {
      const sectionId = panel.getAttribute("data-config-section");
      const n = configDirtyCount(sectionId);
      const footer = panel.querySelector(".cfg-footer");
      if (footer) {
        const status = footer.querySelector(".cfg-footer-status");
        if (status) status.textContent = n > 0
          ? t("config.dirty.count", { section: configSectionLabel(sectionId), n })
          : t("config.dirty.none");
        const revert = footer.querySelector("[data-cfg-revert]");
        const review = footer.querySelector("[data-cfg-review]");
        if (revert) revert.disabled = n === 0;
        if (review) review.disabled = n === 0;
        footer.classList.toggle("is-dirty", n > 0);
      }
      const dot = document.querySelector(`.config-side-link[data-config-section="${sectionId}"] .cfg-dirty-dot`);
      if (dot) dot.hidden = n === 0;
    });
  }
  function wireConfigDirtyListeners() {
    document.querySelectorAll(".config-main-section input[id], .config-main-section textarea[id], .config-main-section select[id]").forEach((el) => {
      el.addEventListener("input", refreshConfigDirty);
      el.addEventListener("change", refreshConfigDirty);
    });
  }
  function revertConfigSection(sectionId) {
    const snap = configSnapshots[sectionId];
    if (!snap) return;
    for (const [id, val] of Object.entries(snap)) {
      const el = document.getElementById(id);
      if (!el) continue;
      if (el.type === "checkbox") el.checked = val;
      else el.value = val;
    }
    // Reverting a trace toggle restores the visibility of dependent rows.
    if (document.getElementById("cfg-tr-enabled")) syncTraceFields();
    refreshConfigDirty();
  }
  function configDiffDisplay(val) {
    if (val === true) return t("config.diff.on");
    if (val === false) return t("config.diff.off");
    if (val === "" || val === null || val === undefined) return t("config.diff.unset");
    return String(val);
  }
  function showConfigDiffModal(sectionId, onConfirm) {
    const snap = configSnapshots[sectionId] || {};
    const rows = Object.entries(snap).filter(([id, val]) => {
      const el = document.getElementById(id);
      return el && configFieldValue(el) !== val;
    }).map(([id, val]) => {
      const el = document.getElementById(id);
      return `<tr>
        <td class="cfg-diff-label">${esc(configFieldLabel(el) || id)}</td>
        <td class="cfg-diff-val">${esc(configDiffDisplay(val))}</td>
        <td class="cfg-diff-val is-new">${esc(configDiffDisplay(configFieldValue(el)))}</td>
      </tr>`;
    }).join("");
    showModal(`
      <h3>${esc(t("config.diff.title"))} · ${esc(configSectionLabel(sectionId))}</h3>
      <div class="cfg-diff-table-wrap">
        <table class="cfg-diff-table">
          <thead><tr><th>${esc(t("config.diff.field"))}</th><th>${esc(t("config.diff.before"))}</th><th>${esc(t("config.diff.after"))}</th></tr></thead>
          <tbody>${rows}</tbody>
        </table>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" id="cfg-diff-back">${esc(t("config.diff.back"))}</button>
        <button class="btn-primary" id="cfg-diff-save">${esc(t("config.diff.confirm"))}</button>
      </div>`);
    document.getElementById("cfg-diff-back").addEventListener("click", hideModal);
    document.getElementById("cfg-diff-save").addEventListener("click", () => { hideModal(); onConfirm(); });
  }
  function wireConfigFooters(cfg) {
    document.querySelectorAll(".cfg-footer").forEach((footer) => {
      const panel = footer.closest(".config-main-section");
      if (!panel) return;
      const sectionId = panel.getAttribute("data-config-section");
      const kind = footer.getAttribute("data-cfg-kind");
      const revertBtn = footer.querySelector("[data-cfg-revert]");
      const reviewBtn = footer.querySelector("[data-cfg-review]");
      if (revertBtn) revertBtn.addEventListener("click", () => revertConfigSection(sectionId));
      if (reviewBtn) reviewBtn.addEventListener("click", () => {
        showConfigDiffModal(sectionId, () => saveConfigSectionKind(kind, cfg, { skipConfirm: true }));
      });
    });
  }
  async function leaveCurrentSectionIfDirty() {
    const current = document.querySelector(".config-main-section:not([hidden])");
    if (!current) return true;
    const sectionId = current.getAttribute("data-config-section");
    if (configDirtyCount(sectionId) === 0) return true;
    return uiConfirm(t("common.dirty_confirm"));
  }

  // ── Config search: section titles + field labels → jump ──────────
  // The toolbar input/results live in static index.html markup (outside the
  // re-rendered wrap), so listeners attach once; the index itself is rebuilt
  // on every render to pick up the current language's labels.
  function buildConfigSearchIndex() {
    const sections = [];
    const fields = [];
    document.querySelectorAll(".config-side-link").forEach((link) => {
      const section = link.getAttribute("data-config-section");
      const span = link.querySelector("span");
      const groupEl = link.closest(".config-side-group");
      const groupTitle = groupEl ? groupEl.querySelector(".config-side-group-title") : null;
      sections.push({
        section,
        label: span ? span.textContent.trim() : section,
        group: groupTitle ? groupTitle.textContent.trim() : "",
      });
    });
    const labelBySection = {};
    sections.forEach((s) => { labelBySection[s.section] = s.label; });
    document.querySelectorAll(".config-main-section").forEach((panel) => {
      const section = panel.getAttribute("data-config-section");
      const sec = sections.find((s) => s.section === section);
      configSectionFields(panel).forEach((el) => {
        const label = configFieldLabel(el);
        if (!label) return;
        fields.push({ section, sectionLabel: labelBySection[section] || section, group: sec ? sec.group : "", id: el.id, label });
      });
    });
    configSearchIndex = { sections, fields };
  }
  function wireConfigSearch() {
    const input = document.getElementById("cfg-search-input");
    const results = document.getElementById("cfg-search-results");
    if (!input || !results) return;
    if (wireConfigSearch._wired) return;   // static elements — attach once
    wireConfigSearch._wired = true;
    const close = () => { results.hidden = true; };
    const run = () => {
      const q = (input.value || "").trim().toLowerCase();
      if (!q) { close(); return; }
      const hits = [];
      // Section-title hits first …
      configSearchIndex.sections.forEach((s) => {
        if (s.label.toLowerCase().includes(q)) hits.push({ ...s, id: null });
      });
      // … then field-label / field-id hits.
      configSearchIndex.fields.forEach((f) => {
        if (hits.length >= 12) return;
        if (f.label.toLowerCase().includes(q) || f.id.toLowerCase().includes(q)) hits.push(f);
      });
      const shown = hits.slice(0, 12);
      results.innerHTML = shown.length === 0
        ? `<div class="cfg-search-empty">${esc(t("config.search.no_hits"))}</div>`
        : shown.map((h) => `
          <button type="button" class="cfg-search-hit" data-hit-section="${h.section}"${h.id ? ` data-hit-field="${h.id}"` : ""}>
            <span class="cfg-search-hit-label">${esc(h.label)}</span>
            <span class="cfg-search-hit-path">${esc(h.id ? h.group + " · " + h.sectionLabel : h.group)}</span>
          </button>`).join("");
      results.hidden = false;
    };
    input.addEventListener("input", run);
    input.addEventListener("keydown", (e) => {
      if (e.key === "Escape") { input.value = ""; close(); input.blur(); }
    });
    results.addEventListener("click", (e) => {
      const btn = e.target.closest(".cfg-search-hit");
      if (!btn) return;
      const section = btn.getAttribute("data-hit-section");
      const fieldId = btn.getAttribute("data-hit-field");
      input.value = "";
      close();
      selectConfigSection(section, /*scrollIntoView=*/false);
      const panel = document.querySelector(`.config-main-section[data-config-section="${section}"]`);
      if (!panel) return;
      const flashEl = (el) => {
        el.classList.add("cfg-flash");
        setTimeout(() => el.classList.remove("cfg-flash"), 1400);
      };
      if (fieldId) {
        const field = document.getElementById(fieldId);
        if (field) {
          // Reveal ancestor collapsibles (advanced blocks) — content inside
          // a closed <details> is not focusable.
          let det = field.closest("details");
          while (det) { det.open = true; det = det.parentElement ? det.parentElement.closest("details") : null; }
          // Fields behind conditional rows (e.g. trace OTLP while trace is
          // off) can't be revealed — fall back to the card title.
          if (field.offsetParent !== null) {
            field.scrollIntoView({ block: "center", behavior: "smooth" });
            field.focus({ preventScroll: true });
            flashEl(field);
            return;
          }
        }
      }
      const title = panel.querySelector(".form-card-title") || panel;
      title.scrollIntoView({ block: "start", behavior: "smooth" });
      flashEl(title);
    });
    document.addEventListener("click", (e) => {
      if (!e.target.closest(".cfg-find")) close();
    });
  }

  // ── OTLP endpoint connectivity indicator ────────────────
  // Manual Test button: no auto-polling. The operator clicks Test, we send
  // one POST /admin/prompt-log/otlp-ping with the current endpoint value,
  // and the badge flips green/red + latency. Initial state is "unknown"
  // (grey) until the first Test click. The button is disabled while a probe
  // is in flight to prevent concurrent pings.
  async function otlpPingOnce() {
    const btn = document.getElementById("cfg-pl-otlp-test");
    const pingRow = document.getElementById("cfg-pl-otlp-ping");
    if (!pingRow || !btn) return;
    if (btn.disabled) return; // in-flight guard
    const endpoint = (document.getElementById("cfg-pl-otlp-endpoint")?.value || "").trim();
    if (!endpoint) {
      otlpPingSetState(pingRow, "unknown", t("config.tip.otlp_ping_no_endpoint"));
      return;
    }
    const prevLabel = btn.textContent;
    btn.disabled = true;
    btn.textContent = t("config.tip.otlp_ping_pending");
    otlpPingSetState(pingRow, "pending", t("config.tip.otlp_ping_pending"));
    try {
      const started = performance.now();
      const r = await api("/admin/prompt-log/otlp-ping", {
        method: "POST",
        body: JSON.stringify({ endpoint }),
      });
      const ms = Math.round(performance.now() - started);
      if (r && r.ok) {
        otlpPingSetState(pingRow, "ok", `${t("config.tip.otlp_ping_ok")} · ${ms} ms`);
      } else {
        otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_ping_fail")} · ${r && r.error ? r.error : ""}`.trim().replace(/[·\s]+$/, ""));
      }
    } catch (err) {
      otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_ping_fail")} · ${err.message}`);
    } finally {
      btn.disabled = false;
      btn.textContent = prevLabel;
    }
  }
  function otlpPingSetState(row, state, text) {
    row.setAttribute("data-state", state);
    const txt = row.querySelector(".otlp-ping-text");
    if (txt && text !== undefined) txt.textContent = text;
  }

  // ── OTLP exporter live status poll (5s) ───────────────────
  // While the Test button does a one-shot probe of the form-input endpoint
  // (validates what the operator just typed, before saving), the status poll
  // reads the live exporter's state machine — what the gateway is actually
  // pushing to right now. The indicator reflects:
  //   green  = Online (push is active)
  //   red    = Offline (push skipped, dropping at enqueue; probe every 5s
  //                     attempts recovery)
  //   gray   = Disabled (OTLP not configured / feature off)
  // The poll starts when the config page is shown and stops on leave, so we
  // don't burn CPU on tabs the operator isn't looking at.
  let otlpStatusTimer = null;
  function startOtlpStatusPoll() {
    stopOtlpStatusPoll();
    otlpStatusPoll(); // immediate fetch so the indicator is fresh on enter
    otlpStatusTimer = setInterval(otlpStatusPoll, 5000);
  }
  function stopOtlpStatusPoll() {
    if (otlpStatusTimer) {
      clearInterval(otlpStatusTimer);
      otlpStatusTimer = null;
    }
  }
  async function otlpStatusPoll() {
    const pingRow = document.getElementById("cfg-pl-otlp-ping");
    if (!pingRow) return; // config page not rendered yet
    // Don't clobber a manual Test-in-progress state — the operator just
    // clicked Test and is waiting on its result; the next tick (5s later)
    // will refresh from the live exporter.
    if (pingRow.getAttribute("data-state") === "pending") return;
    try {
      const r = await api("/admin/prompt-log/otlp-status", { method: "GET" });
      if (!r || !r.ok) {
        otlpPingSetState(pingRow, "fail", t("config.tip.otlp_ping_fail"));
        return;
      }
      if (r.status === "online") {
        otlpPingSetState(pingRow, "ok", t("config.tip.otlp_status_online"));
      } else if (r.status === "offline") {
        const ep = r.endpoint ? ` · ${r.endpoint}` : "";
        otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_status_offline")}${ep}`);
      } else {
        // "disabled" — OTLP not configured or feature off.
        otlpPingSetState(pingRow, "unknown", t("config.tip.otlp_status_disabled"));
      }
    } catch (err) {
      // Network error talking to the gateway itself — leave the indicator
      // alone; the next tick will retry. Logging would spam on a dead tab.
    }
  }

  // ── Trace OTLP endpoint connectivity indicator (mirror of prompt-log's)
  // One-shot Test button probes the form-input endpoint; the periodic poll
  // reads the live traces exporter's state. Independent state from the
  // prompt-log indicator (two channels, two exporters).
  async function traceOtlpPingOnce() {
    const btn = document.getElementById("cfg-tr-otlp-test");
    const pingRow = document.getElementById("cfg-tr-otlp-ping");
    if (!btn || !pingRow) return;
    const endpoint = (document.getElementById("cfg-tr-otlp-endpoint")?.value || "").trim();
    if (!endpoint) {
      otlpPingSetState(pingRow, "unknown", t("config.tip.otlp_ping_no_endpoint"));
      return;
    }
    btn.disabled = true;
    btn.textContent = t("config.tip.otlp_ping_pending");
    otlpPingSetState(pingRow, "pending", t("config.tip.otlp_ping_pending"));
    try {
      const r = await api("/admin/trace/otlp-ping", {
        method: "POST",
        body: JSON.stringify({ endpoint, headers: {}, timeout_secs: 5 }),
      });
      if (r && r.ok && typeof r.latency_ms === "number") {
        const ms = r.latency_ms;
        otlpPingSetState(pingRow, "ok", `${t("config.tip.otlp_ping_ok")} · ${ms} ms`);
      } else {
        otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_ping_fail")} · ${r && r.error ? r.error : ""}`.trim().replace(/[·\s]+$/, ""));
      }
    } catch (err) {
      otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_ping_fail")} · ${err.message}`);
    } finally {
      btn.disabled = false;
      btn.textContent = t("action.test");
    }
  }

  let traceOtlpStatusTimer = null;
  function startTraceOtlpStatusPoll() {
    stopTraceOtlpStatusPoll();
    traceOtlpStatusPoll();
    traceOtlpStatusTimer = setInterval(traceOtlpStatusPoll, 5000);
  }
  function stopTraceOtlpStatusPoll() {
    if (traceOtlpStatusTimer) {
      clearInterval(traceOtlpStatusTimer);
      traceOtlpStatusTimer = null;
    }
  }
  async function traceOtlpStatusPoll() {
    const pingRow = document.getElementById("cfg-tr-otlp-ping");
    if (!pingRow) return;
    if (pingRow.getAttribute("data-state") === "pending") return;
    try {
      const r = await api("/admin/trace/otlp-status", { method: "GET" });
      if (!r || !r.ok) {
        otlpPingSetState(pingRow, "fail", t("config.tip.otlp_ping_fail"));
        return;
      }
      if (r.status === "online") {
        otlpPingSetState(pingRow, "ok", t("config.tip.otlp_status_online"));
      } else if (r.status === "offline") {
        const ep = r.endpoint ? ` · ${r.endpoint}` : "";
        otlpPingSetState(pingRow, "fail", `${t("config.tip.otlp_status_offline")}${ep}`);
      } else {
        otlpPingSetState(pingRow, "unknown", t("config.tip.otlp_status_disabled"));
      }
    } catch (err) {
      // ignore — same as prompt-log poll
    }
  }

  async function reloadConfigHandler() {
    try {
      await api("/admin/config/reload", { method: "POST" });
      showToast(t("config.reloaded"));
      loadConfigPage();
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  function parseListInput(el) {
    const v = (el.value || "").trim();
    if (!v) return [];
    return v.split(",").map((s) => s.trim()).filter(Boolean);
  }

  function parseJsonInput(el, fallback) {
    const v = (el.value || "").trim();
    if (!v) return fallback;
    try { return JSON.parse(v); } catch (e) { throw new Error(t("config.error.invalid_json", { msg: e.message })); }
  }

  function numOr(el, fallback) {
    const v = el.value;
    if (v === "" || v === null || v === undefined) return fallback;
    const n = Number(v);
    return Number.isFinite(n) ? n : fallback;
  }

  // opts.skipConfirm: the draft-footer diff modal already collected consent —
  // suppress the per-kind native confirm (the batched saveConfigSections
  // calls inside already pass skipConfirm:true for the same reason).
  async function saveConfigSectionKind(kind, cfg, opts = {}) {
    try {
      const $ = (id) => document.getElementById(id);
      if (kind === "server") {
        await saveConfigSections([
          ["server.host", $("cfg-server-host").value],
          ["server.port", numOr($("cfg-server-port"), 4000)],
          ["server.workers", numOr($("cfg-server-workers"), 4)],
        ], { skipConfirm: opts.skipConfirm });
      } else if (kind === "general") {
        // Both channels on this card are DB-authoritative and cluster-scoped:
        // user_tag_headers (boom_user_tag_config) and the router behavior
        // trio (boom_config KV router_behavior — priority header / Claude
        // Code attribution strip / forwarded-header whitelist). Direct PUTs
        // to dedicated endpoints, immediate effect + ≤5s peer propagation.
        // The three sub-path YAML writes below are seed refresh only
        // (fresh-DB restore material); in no-DB mode they are the live
        // channel. One confirm covers both channels.
        const tagHeaders = $("cfg-gen-user-tag-hdr").value
          .split(",").map(s => s.trim()).filter(Boolean);
        if (tagHeaders.length > 3) {
          throw new Error(t("config.error.user_tag_max_headers"));
        }
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        await api("/admin/user-tag-headers", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({ headers: tagHeaders }),
        });
        const behavior = {
          enable_priority_header: $("cfg-gen-priority-hdr").checked,
          strip_claude_code_attribution: $("cfg-gen-strip-cc").checked,
          forward_client_headers: parseListInput($("cfg-gen-forward-hdrs")),
        };
        try {
          await api("/admin/router-behavior", {
            method: "PUT", skipConfirm: true,
            body: JSON.stringify(behavior),
          });
        } catch (e) {
          // No-DB mode: the trio is YAML-backed there and the sub-path
          // writes below carry it. Any other failure is real and aborts.
          if (!String(e.message || "").includes("Database not available")) throw e;
        }
        await saveConfigSections([
          ["router_settings.enable_priority_header", behavior.enable_priority_header],
          ["router_settings.strip_claude_code_attribution", behavior.strip_claude_code_attribution],
          ["router_settings.forward_client_headers", behavior.forward_client_headers],
        ], { skipConfirm: true });
      } else if (kind === "responses") {
        await saveConfigSections([
          ["general_settings.responses_store.enabled", $("cfg-resp-enabled").checked],
          ["general_settings.responses_store.ttl_secs", numOr($("cfg-resp-ttl"), 2592000)],
          ["general_settings.responses_store.max_history_items", numOr($("cfg-resp-max-items"), 1000)],
        ], { skipConfirm: opts.skipConfirm });
      } else if (kind === "rate_limit") {
        // Fallback limits are DB-backed (boom_config KV, CATEGORY_PLAN
        // broadcast) — counters are cluster-shared, so thresholds must be.
        // Immediate effect + ≤5s peer propagation, no YAML write.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        const tpmRaw = $("cfg-rl-default-tpm").value;
        await api("/admin/rate-limit-fallback", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({
            enabled: $("cfg-rl-enabled").checked,
            default_rpm: numOr($("cfg-rl-default-rpm"), 60),
            default_tpm: tpmRaw === "" ? null : Number(tpmRaw),
            window_limits: parseJsonInput($("cfg-rl-windows"), []),
          }),
        });
        showToast(t("config.saved"));
        await loadConfigPage();
      } else if (kind === "client_blocklist") {
        // Only the global switch is a config field here; rules are managed
        // via the dedicated CRUD endpoints. The switch itself is DB-backed
        // (boom_client_blocklist_state) — immediate effect, no YAML write.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        await api("/admin/blocklist/enabled", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({ enabled: $("cfg-bl-enabled").checked }),
        });
        showToast(t("config.saved"));
        await loadConfigPage();
      } else if (kind === "plan_defaults") {
        // default_plan / default_team_plan are DB flag columns on
        // boom_rate_limit_plan — swapped via the dedicated endpoint, no YAML.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        const dp = $("cfg-ps-default-plan").value;
        const dtp = $("cfg-ps-default-team-plan").value;
        await api("/admin/plans/default", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({ plan_name: dp || null, team: false }),
        });
        await api("/admin/plans/default", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({ plan_name: dtp || null, team: true }),
        });
        showToast(t("config.saved"));
        await loadConfigPage();
      } else if (kind === "health_check") {
        await saveConfigSections([
          ["deployment_health_check.auto_offline_enabled", $("cfg-hc-auto-off").checked],
          ["deployment_health_check.auto_recovery_enabled", $("cfg-hc-auto-rec").checked],
          ["deployment_health_check.path", $("cfg-hc-path").value || "/metric"],
          ["deployment_health_check.failure_threshold", numOr($("cfg-hc-failure-thr"), 3)],
          ["deployment_health_check.recovery_threshold", numOr($("cfg-hc-recovery-thr"), 2)],
          ["deployment_health_check.offline_check_interval_secs", numOr($("cfg-hc-offline-int"), 30)],
          ["deployment_health_check.recovery_check_interval_secs", numOr($("cfg-hc-recovery-int"), 60)],
          ["deployment_health_check.request_failure_auto_offline_enabled", $("cfg-hc-req-fail-auto").checked],
          ["deployment_health_check.request_failure_threshold", numOr($("cfg-hc-req-fail-thr"), 3)],
        ], { skipConfirm: opts.skipConfirm });
      } else if (kind === "prompt_log") {
        // Retention is DB-authoritative (boom_config KV + CATEGORY_PROMPTLOG
        // broadcast) — direct PUT to the dedicated endpoint, immediate
        // cluster-wide effect. In no-DB mode that PUT 400s and the batched
        // YAML write below carries the values (YAML is the authority there).
        // Unexposed sub-trees (jsonl_export, segment.max_segment_age_secs,
        // segment.block_bytes, otlp.environment) remain untouched in YAML.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        const retention = {
          enabled: $("cfg-pl-ret-enabled").checked,
          max_age_days: numOr($("cfg-pl-ret-max-age"), 7),
          max_total_gb: numOr($("cfg-pl-ret-max-total-gb"), 0),
          disk_pct_watermark: numOr($("cfg-pl-ret-disk-pct"), 90),
        };
        try {
          await api("/admin/prompt-log/retention", {
            method: "PUT", skipConfirm: true,
            body: JSON.stringify(retention),
          });
        } catch (e) {
          if (!String(e.message || "").includes("Database not available")) throw e;
        }
        await saveConfigSections([
          ["prompt_log.enabled", $("cfg-pl-enabled").checked],
          ["prompt_log.dir", $("cfg-pl-dir").value || "/data/prompt_logs"],
          ["prompt_log.capture_raw_upstream", $("cfg-pl-capture").checked],
          ["prompt_log.excluded_keys", parseListInput($("cfg-pl-excluded-keys"))],
          ["prompt_log.excluded_teams", parseListInput($("cfg-pl-excluded-teams"))],
          ["prompt_log.record_headers", parseListInput($("cfg-pl-record-headers"))],
          ["prompt_log.segment.max_segment_mb", numOr($("cfg-pl-seg-max-mb"), 512)],
          ["prompt_log.retention", retention],
          ["prompt_log.otlp.enabled", $("cfg-pl-otlp-enabled").checked],
          ["prompt_log.otlp.endpoint", $("cfg-pl-otlp-endpoint").value || ""],
          ["prompt_log.otlp.service_name", $("cfg-pl-otlp-service-name").value || "boom-gateway"],
          ["prompt_log.otlp.service_version", $("cfg-pl-otlp-service-version").value || null],
          ["prompt_log.otlp.timeout_secs", numOr($("cfg-pl-otlp-timeout-secs"), 10)],
          ["prompt_log.otlp.batch_size", numOr($("cfg-pl-otlp-batch-size"), 512)],
          ["prompt_log.otlp.flush_interval_secs", numOr($("cfg-pl-otlp-flush-interval-secs"), 5)],
          ["prompt_log.otlp.max_attribute_bytes", numOr($("cfg-pl-otlp-max-attribute-bytes"), 4096)],
          ["prompt_log.otlp.headers", parseJsonInput($("cfg-pl-otlp-headers"), {})],
          ["prompt_log.otlp.max_queue_size", numOr($("cfg-pl-otlp-max-queue-size"), 10000)],
          ["prompt_log.otlp.max_queue_bytes", numOr($("cfg-pl-otlp-max-queue-bytes"), 67108864)],
        ], { skipConfirm: true });
      } else if (kind === "request_log") {
        // Audit-log retention is DB-authoritative (boom_config KV +
        // CATEGORY_REQUESTLOG_RETENTION broadcast). Schema changes (one-shot
        // partition migration / aging) are reconciled by each instance's
        // background task, advisory-locked inside boom-audit — no YAML home
        // for this policy, so no YAML write here.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        await api("/admin/request-log/retention", {
          method: "PUT", skipConfirm: true,
          body: JSON.stringify({
            enabled: $("cfg-rl-ret-enabled").checked,
            max_age_days: numOr($("cfg-rl-ret-max-age"), 30),
          }),
        });
        showToast(t("config.saved"));
        await loadConfigPage();
      } else if (kind === "trace") {
        // metrics.enabled is DB-authoritative (boom_config KV) — direct PUT
        // to the dedicated endpoint, immediate effect. The rest of the trace
        // section is process-level YAML; unexposed fields such as
        // capture_tool_details and otlp.environment remain untouched.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        const metricsOn = $("cfg-tr-metrics-enabled").checked;
        try {
          await api("/admin/trace/metrics-enabled", {
            method: "PUT", skipConfirm: true,
            body: JSON.stringify({ enabled: metricsOn }),
          });
        } catch (e) {
          // No-DB mode: the switch is YAML-backed there and the batched
          // write below carries it. Any other failure is real and aborts.
          if (!String(e.message || "").includes("Database not available")) throw e;
        }
        await saveConfigSections([
          ["trace.enabled", $("cfg-tr-enabled").checked],
          ["trace.capture_body", $("cfg-tr-capture-body").checked],
          ["trace.max_body_bytes", numOr($("cfg-tr-max-body-bytes"), 16384)],
          ["trace.propagate_only", $("cfg-tr-propagate-only").checked],
          ["trace.export_without_traceparent", $("cfg-tr-export-without-traceparent").checked],
          ["trace.metrics", { enabled: metricsOn }],
          ["trace.report_filter.tracestate_keys", parseListInput($("cfg-tr-filter-keys"))],
          ["trace.report_filter.trace_id_regex", $("cfg-tr-filter-regex").value || null],
          ["trace.otlp.enabled", $("cfg-tr-otlp-enabled").checked],
          ["trace.otlp.endpoint", $("cfg-tr-otlp-endpoint").value || ""],
          ["trace.otlp.service_name", $("cfg-tr-otlp-service-name").value || "boom-gateway"],
          ["trace.otlp.service_version", $("cfg-tr-otlp-service-version").value || null],
          ["trace.otlp.timeout_secs", numOr($("cfg-tr-otlp-timeout-secs"), 10)],
          ["trace.otlp.batch_size", numOr($("cfg-tr-otlp-batch-size"), 512)],
          ["trace.otlp.flush_interval_secs", numOr($("cfg-tr-otlp-flush-interval-secs"), 5)],
          ["trace.otlp.max_attribute_bytes", numOr($("cfg-tr-otlp-max-attribute-bytes"), 4096)],
          ["trace.otlp.headers", parseJsonInput($("cfg-tr-otlp-headers"), {})],
          ["trace.otlp.max_queue_size", numOr($("cfg-tr-otlp-max-queue-size"), 10000)],
          ["trace.otlp.max_queue_bytes", numOr($("cfg-tr-otlp-max-queue-bytes"), 67108864)],
        ], { skipConfirm: true });
      } else if (kind === "router") {
        // The scheduling-policy group (schedule_policy / key_affinity_* /
        // rebalance_threshold / kvc router_ttl_secs / kvc max_blocks) is
        // DB-authoritative (boom_router_policy single row) — direct PUT to
        // the dedicated endpoint; boom-main rebuilds the policy (+ the KV
        // trie on a policy flip, live-resizes the LRU on a max_blocks-only
        // change) and bumps CATEGORY_ROUTER_POLICY. Only fields owned by this
        // card are patched into YAML, leaving rollback, model_group_alias, and
        // General-card switches untouched.
        if (!opts.skipConfirm && !confirm(t("common.confirm_write"))) throw new Error(t("common.canceled"));
        const dbPolicy = {
          schedule_policy: $("cfg-rs-policy").value,
          key_affinity_context_threshold: numOr($("cfg-rs-affinity-ctx"), 0),
          key_affinity_ttl_secs: numOr($("cfg-rs-affinity-ttl"), 3600),
          rebalance_threshold: numOr($("cfg-rs-affinity-rebal"), 20),
          kvc_router_ttl_secs: numOr($("cfg-kvc-ttl"), 1200),
          kvc_max_blocks: numOr($("cfg-kvc-max-blocks"), 500000),
          kvc_idle_cache_penalty_pct: numOr($("cfg-kvc-idle-penalty"), 40),
          kvc_dual_full_base_penalty_pct: numOr($("cfg-kvc-dual-full-penalty"), 300),
        };
        try {
          await api("/admin/router-policy", {
            method: "PUT", skipConfirm: true,
            body: JSON.stringify(dbPolicy),
          });
        } catch (e) {
          // No-DB mode: the group is YAML-backed there and the batched
          // write below carries it. Any other failure is real and aborts.
          if (!String(e.message || "").includes("Database not available")) throw e;
        }
        await saveConfigSections([
          ["router_settings.schedule_policy", dbPolicy.schedule_policy],
          ["router_settings.key_affinity_context_threshold", dbPolicy.key_affinity_context_threshold],
          ["router_settings.key_affinity_ttl_secs", dbPolicy.key_affinity_ttl_secs],
          ["router_settings.rebalance_threshold", dbPolicy.rebalance_threshold],
          ["router_settings.flow_control_queue_timeout_secs", numOr($("cfg-rs-flow-timeout"), 1200)],
          ["router_settings.kvc_aware.max_blocks", dbPolicy.kvc_max_blocks],
          ["router_settings.kvc_aware.router_ttl_secs", dbPolicy.kvc_router_ttl_secs],
          ["router_settings.kvc_aware.idle_cache_penalty_pct", dbPolicy.kvc_idle_cache_penalty_pct],
          ["router_settings.kvc_aware.dual_full_base_penalty_pct", dbPolicy.kvc_dual_full_base_penalty_pct],
        ], { skipConfirm: true });
      }
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  async function saveConfigSection(path, value) {
    await saveConfigSections([[path, value]]);
  }

  // Multi-path save: sends a single atomic PUT (`{ patches: [...] }` when
  // updating multiple paths, or `{ path, value }` for one) so the backend
  // validates once, writes config.yaml once, and reloads once.
  async function saveConfigSections(pairs, opts = {}) {
    if (!opts.skipConfirm) {
      if (!confirm(t("common.confirm_write"))) {
        throw new Error(t("common.canceled"));
      }
    }
    if (pairs.length === 1) {
      const [path, value] = pairs[0];
      await api("/admin/config", { method: "PUT", skipConfirm: true, body: JSON.stringify({ path, value }) });
    } else if (pairs.length > 1) {
      await api("/admin/config", {
        method: "PUT",
        skipConfirm: true,
        body: JSON.stringify({
          patches: pairs.map(([path, value]) => ({ path, value })),
        }),
      });
    }
    showToast(t("config.saved"));
    await loadConfigPage();
  }

  function showCostTemplateModal(existing) {
    const isEdit = !!existing;
    const tpl = existing || { name: "", input_cost_per_million_tokens: null, cached_input_cost_per_million_tokens: null, output_cost_per_million_tokens: null };
    showModal(`
      <h3>${isEdit ? t("config.action.edit_template") : t("config.action.add_template")}</h3>
      <div class="form-group"><label>${t("config.field.name")}</label><input id="ct-name" value="${esc(tpl.name)}" ${isEdit ? "readonly" : ""}></div>
      <div class="form-group"><label>${t("config.field.input_cost_per_million_tokens")}</label><input id="ct-input" type="number" step="0.01" value="${tpl.input_cost_per_million_tokens ?? ""}"></div>
      <div class="form-group"><label>${t("config.field.cached_input_cost_per_million_tokens")}</label><input id="ct-cached" type="number" step="0.01" value="${tpl.cached_input_cost_per_million_tokens ?? ""}"></div>
      <div class="form-group"><label>${t("config.field.output_cost_per_million_tokens")}</label><input id="ct-output" type="number" step="0.01" value="${tpl.output_cost_per_million_tokens ?? ""}"></div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="ct-save">${isEdit ? t("action.save") : t("action.create")}</button>
      </div>
    `, { drawer: true });
    document.getElementById("ct-save").addEventListener("click", async () => {
      const nameVal = document.getElementById("ct-name").value.trim();
      if (!nameVal) { alert(t("common.error_prefix", { message: t("config.field.name") })); return; }
      const updated = {
        name: nameVal,
        input_cost_per_million_tokens: Number(document.getElementById("ct-input").value) || null,
        cached_input_cost_per_million_tokens: Number(document.getElementById("ct-cached").value) || null,
        output_cost_per_million_tokens: Number(document.getElementById("ct-output").value) || null,
      };
      try {
        // Per-key CRUD — the YAML section is blacklisted server-side (DB is
        // the authority). The server re-rates every model bound to this
        // template and returns them in affected_models.
        await api("/admin/cost-templates", { method: "POST", body: JSON.stringify(updated) });
        hideModal();
        await loadConfigPage();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  window._addCostTemplate = () => {
    showCostTemplateModal(null);
  };

  window._editCostTemplate = (name) => {
    const existing = ((_configCache && _configCache.cost_templates) || []).find((t) => t.name === name);
    if (!existing) return;
    showCostTemplateModal(existing);
  };

  window._deleteCostTemplate = async (name) => {
    try {
      await api(`/admin/cost-templates/${encodeURIComponent(name)}`, { method: "DELETE" });
      await loadConfigPage();
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  let debugEnabled = false;

  async function loadDebugStatus() {
    const btn = document.getElementById("btn-debug-toggle");
    if (!btn) return;
    try {
      const data = await api("/admin/debug/status");
      debugEnabled = data.enabled;
      updateDebugButton(btn);
    } catch {
      // Debug status endpoint unreachable (network/probe failure) — hide the
      // toggle button only. The standalone Debug nav-link is always visible
      // (no compile-time gate), independent of this endpoint's availability.
      btn.style.display = "none";
    }
  }

  function updateDebugButton(btn) {
    if (!btn) return;
    btn.textContent = debugEnabled ? t("logs.debug.on") : t("logs.debug.off");
    if (debugEnabled) {
      btn.style.background = "var(--danger)";
      btn.style.color = "var(--text-inv)";
      btn.style.borderColor = "var(--danger)";
    } else {
      btn.style.background = "";
      btn.style.color = "";
      btn.style.borderColor = "";
    }
  }

  async function toggleDebug() {
    const btn = document.getElementById("btn-debug-toggle");
    if (!btn) return;
    try {
      const data = await api("/admin/debug/toggle", {
        method: "POST",
        body: JSON.stringify({ enabled: !debugEnabled }),
      });
      debugEnabled = data.enabled;
      updateDebugButton(btn);
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  async function showDebugError(requestId) {
    try {
      const data = await api("/admin/debug/errors/" + requestId);
      showModal("<pre style='max-height:60vh;overflow:auto'>" + esc(JSON.stringify(data, null, 2)) + "</pre>");
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  // ── Prompt Log toggle (same pattern as Debug toggle) ──

  let promptLogEnabled = false;

  async function loadPromptLogStatus() {
    const btn = document.getElementById("btn-prompt-log-toggle");
    if (!btn) return;
    try {
      const data = await api("/admin/prompt-log/status");
      promptLogEnabled = data.enabled;
      updatePromptLogButton(btn);
    } catch {}
  }

  function updatePromptLogButton(btn) {
    if (!btn) return;
    btn.textContent = promptLogEnabled ? t("logs.prompt_log.on") : t("logs.prompt_log.off");
    if (promptLogEnabled) {
      btn.style.background = "var(--info)";
      btn.style.color = "var(--text-inv)";
      btn.style.borderColor = "var(--info)";
    } else {
      btn.style.background = "";
      btn.style.color = "";
      btn.style.borderColor = "";
    }
  }

  async function togglePromptLog() {
    const btn = document.getElementById("btn-prompt-log-toggle");
    if (!btn) return;
    try {
      const data = await api("/admin/prompt-log/toggle", {
        method: "POST",
        body: JSON.stringify({ enabled: !promptLogEnabled }),
      });
      promptLogEnabled = data.enabled;
      updatePromptLogButton(btn);
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  // Check if a team is excluded from prompt logging.
  let promptLogExcludedTeams = [];
  async function loadPromptLogExcludedTeams() {
    try {
      const data = await api("/admin/prompt-log/status");
      // We don't get the full list from status; load from config if needed.
      // For now, we'll just track via the team toggle state per-row.
    } catch {}
  }

  async function showDebugError(requestId) {
    try {
      const data = await api("/admin/debug/errors/" + encodeURIComponent(requestId));
      const e = data.debug_error;
      if (!e) { alert(t("debug.entry_not_found")); return; }

      let blockHtml = "";
      if (e.block_rule) {
        blockHtml = `
          <div class="debug-section">
            <h4>${t("debug.blockrule.title")} — <span class="mono">${esc(e.block_rule.rule || "")}</span></h4>
            <table>
              <tr><th>${t("debug.blockrule.field")}</th><th>${t("debug.blockrule.op")}</th><th>${t("debug.blockrule.expected")}</th><th>${t("debug.blockrule.actual")}</th></tr>
              ${(e.block_rule.conditions || []).map((c) => `
              <tr>
                <td class="mono">${esc(c.field)}</td>
                <td>${esc(c.op)}</td>
                <td class="mono">${esc(c.value)}</td>
                <td class="mono" style="max-width:320px;word-break:break-all">${esc(c.actual || "-")}</td>
              </tr>`).join("")}
            </table>
          </div>`;
      }

      let upstreamHtml = "";
      if (e.upstream_status != null) {
        upstreamHtml = `
          <div class="debug-section">
            <h4>${t("debug.upstream_response")}</h4>
            <table>
              <tr><td style="width:120px">${t("debug.status")}</td><td>${e.upstream_status}</td></tr>
              <tr><td>${t("logs.col.error")}</td><td><pre class="debug-json">${esc(formatJson(e.upstream_body || "-"))}</pre></td></tr>
            </table>
          </div>`;
      }

      let requestHtml = "";
      if (e.request_body) {
        requestHtml = `
          <div class="debug-section">
            <h4>${t("debug.original_request")}</h4>
            <pre class="debug-json">${esc(formatJson(e.request_body))}</pre>
          </div>`;
      }

      showModal(`
        <h3>${t("nav.debug")}: ${esc(e.error_type)}</h3>
        <table>
          <tr><td style="width:120px">${t("debug.request_id")}</td><td class="mono">${esc(e.request_id)}</td></tr>
          <tr><td>${t("debug.key")}</td><td>${esc(e.key_alias || e.key_hash.substring(0, 12) + "...")}</td></tr>
          <tr><td>${t("debug.model")}</td><td class="mono">${esc(e.model)}</td></tr>
          <tr><td>${t("debug.path")}</td><td class="mono">${esc(e.api_path)}</td></tr>
          <tr><td>${t("debug.stream")}</td><td>${e.is_stream ? t("common.yes") : t("common.no")}</td></tr>
          <tr><td>${t("debug.time")}</td><td>${formatTimestamp(e.created_at)}</td></tr>
          <tr><td>${t("debug.status")}</td><td>${e.status_code}</td></tr>
          <tr><td>${t("debug.error")}</td><td>${esc(e.error_message)}</td></tr>
        </table>
        ${upstreamHtml}
        ${blockHtml}
        ${requestHtml}
        <div class="modal-actions">
          <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.close")}</button>
        </div>
      `, { xwide: true });
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  }

  window._showDebugError = showDebugError;

  function formatJson(str) {
    try { return JSON.stringify(JSON.parse(str), null, 2); } catch { return str; }
  }

  // ── Admin: Modals ─────────────────────────────────────
  function setupAdminButtons() {
    document.getElementById("btn-new-plan").addEventListener("click", showNewPlanModal);
    // Stress info-bar "?" tooltip — hover/focus reveals a glossary.
    const helpBtn = document.querySelector(".stress-info-help");
    const tooltip = document.getElementById("stress-info-tooltip");
    if (helpBtn && tooltip) {
      const render = () => {
        tooltip.innerHTML = [
          ["stress.info.worker_queue", "stress.info.help.worker_queue"],
          ["stress.info.blocking_pool", "stress.info.help.blocking_pool"],
          ["stress.info.sample_rate", "stress.info.help.sample_rate"],
        ]
          .map(
            ([k, hk]) =>
              `<div class="stress-info-tooltip__row"><b>${t(k)}:</b> ${t(hk)}</div>`,
          )
          .join("");
      };
      const show = () => {
        render();
        tooltip.hidden = false;
      };
      const hide = () => { tooltip.hidden = true; };
      helpBtn.addEventListener("mouseenter", show);
      helpBtn.addEventListener("mouseleave", hide);
      helpBtn.addEventListener("focus", show);
      helpBtn.addEventListener("blur", hide);
      document.addEventListener("languagechange", () => {
        if (!tooltip.hidden) render();
      });
    }
    const btnResetAll = document.getElementById("btn-reset-all-limits");
    if (btnResetAll) btnResetAll.addEventListener("click", async () => {
      if (!confirm(t("confirm.reset_all"))) return;
      const r = await api("/admin/limits/reset", { method: "POST" });
      alert(r.message || t("alert.done"));
    });
    document.getElementById("btn-new-key").addEventListener("click", showNewKeyModal);
    document.getElementById("btn-import-keys").addEventListener("click", showImportKeysModal);
    document.getElementById("btn-import-help").addEventListener("click", showImportHelpModal);
    const btnVipFilter = document.getElementById("btn-vip-filter");
    if (btnVipFilter) btnVipFilter.addEventListener("click", () => {
      keysVipOnly = !keysVipOnly;
      btnVipFilter.setAttribute("aria-pressed", String(keysVipOnly));
      keysPage = 1;
      loadKeys();
    });
    const btnModel = document.getElementById("btn-new-model");
    if (btnModel) btnModel.addEventListener("click", showNewModelModal);
    const btnImportYamlModels = document.getElementById("btn-import-yaml-models");
    if (btnImportYamlModels) btnImportYamlModels.addEventListener("click", async () => {
      if (!confirm(t("models.import_yaml_confirm"))) return;
      btnImportYamlModels.disabled = true;
      try {
        const data = await api("/admin/models/import-from-yaml", { method: "POST", skipConfirm: true, timeoutMs: 120000 });
        // api() only throws on non-2xx; the admin-command reply carries
        // errors as 200 {"error": ...} — surface them explicitly.
        if (data && data.error) { alert(t("common.error_prefix", { message: data.error })); return; }
        const imported = (data && data.imported) || [];
        const skipped = (data && data.skipped) || [];
        const failed = (data && data.failed) || [];
        if (imported.length === 0 && failed.length === 0) {
          showToast(t("models.import_none", { skipped: skipped.length }));
        } else {
          showToast(t("models.imported_toast", {
            imported: imported.length,
            skipped: skipped.length,
            failed: failed.length,
          }), 5000);
        }
        if (imported.length > 0) { invalidateCaches(); loadModels(); }
      } catch (err) {
        alert(t("common.error_prefix", { message: err.message }));
      } finally {
        btnImportYamlModels.disabled = false;
      }
    });
    const btnReload = document.getElementById("btn-reload-config");
    if (btnReload) btnReload.addEventListener("click", async () => {
      btnReload.disabled = true;
      btnReload.textContent = t("action.reloading");
      try {
        const data = await api("/admin/config/reload", { method: "POST" });
        alert(data.message || t("alert.config_reloaded"));
        onRoute();
      } catch (err) { alert(t("alert.reload_failed", { message: err.message })); }
      finally {
        btnReload.disabled = false;
        btnReload.textContent = t("action.reload_config");
      }
    });
    const btnRefreshInflight = document.getElementById("btn-refresh-inflight");
    if (btnRefreshInflight) btnRefreshInflight.addEventListener("click", async () => {
      btnRefreshInflight.disabled = true;
      btnRefreshInflight.textContent = t("action.refreshing");
      try {
        await loadDeployment24hSummary();
      } catch (err) { console.error("Refresh inflight error:", err); }
      finally {
        btnRefreshInflight.disabled = false;
        btnRefreshInflight.textContent = t("action.refresh");
      }
    });
    // Master expand/collapse: flips every deployment that has peer rows,
    // then re-renders from the cached payload (no refetch).
    const btnTogglePeers = document.getElementById("btn-toggle-inflight-peers");
    if (btnTogglePeers) btnTogglePeers.addEventListener("click", () => {
      if (!lastInflightData) return;
      const anyCollapsed = inflightPeerDeps.some((dep) => !inflightExpanded[dep]);
      inflightPeerDeps.forEach((dep) => { inflightExpanded[dep] = anyCollapsed; });
      renderInflightTable(lastInflightData, lastInflightVis);
    });
    // ▸/▾ toggles re-create the table on every render — delegation at the
    // document level is the only place a single binding survives them all.
    // Also carries the outside-click closer for the model-form dropdowns
    // (team picker + rollback target picker): the form is rebuilt on every
    // open, so per-open document listeners would accumulate for the page
    // lifetime, each closure pinning its detached DOM (review 2026-11-30).
    document.addEventListener("click", (e) => {
      document.querySelectorAll(".tp-list:not(.hidden)").forEach((l) => {
        if (!(l.parentElement && l.parentElement.contains(e.target))) {
          l.classList.add("hidden");
        }
      });
    });
    document.addEventListener("click", (e) => {
      const tg = e.target.closest ? e.target.closest(".peer-toggle") : null;
      if (!tg || !tg.dataset.dep || !lastInflightData) return;
      inflightExpanded[tg.dataset.dep] = !inflightExpanded[tg.dataset.dep];
      renderInflightTable(lastInflightData, lastInflightVis);
    });
    // Hovering a peer badge highlights that instance's rows and dims the
    // other peer rows (see .hovering/.hl rules in style.css).
    document.addEventListener("mouseover", (e) => {
      const el = e.target.closest ? e.target.closest(".inst-chip[data-inst]") : null;
      const tbody = document.querySelector("#inflight-table-wrap tbody");
      if (!tbody) return;
      if (el) {
        tbody.classList.add("hovering");
        tbody.querySelectorAll('tr[data-inst="' + el.dataset.inst + '"]').forEach((tr) => { tr.classList.add("hl"); });
      } else {
        tbody.classList.remove("hovering");
        tbody.querySelectorAll("tr.hl").forEach((tr) => { tr.classList.remove("hl"); });
      }
    });
    const btnDebug = document.getElementById("btn-debug-toggle");
    if (btnDebug) btnDebug.addEventListener("click", toggleDebug);
    loadDebugStatus();
    const btnPromptLog = document.getElementById("btn-prompt-log-toggle");
    if (btnPromptLog) btnPromptLog.addEventListener("click", togglePromptLog);
    loadPromptLogStatus();
  }

  function showModal(html, opts = {}) {
    const content = document.getElementById("modal-content");
    content.innerHTML = html;
    content.classList.toggle("modal-wide", opts.wide || false);
    content.classList.toggle("modal-xwide", opts.xwide || false);
    // Drawer variant (config-domain row editors): panel slides in from the
    // right edge instead of a centered dialog.
    content.classList.toggle("modal--drawer", opts.drawer || false);
    document.getElementById("modal-overlay").classList.remove("hidden");
  }

  function hideModal() {
    document.getElementById("modal-overlay").classList.add("hidden");
    const content = document.getElementById("modal-content");
    content.classList.remove("modal-wide");
    content.classList.remove("modal-xwide");
    content.classList.remove("modal--drawer");
  }
  window.hideModal = hideModal;

  // Prevent modal close when drag starts on content but ends on overlay.
  let _modalMouseDownTarget = null;
  document.getElementById("modal-overlay").addEventListener("mousedown", (e) => {
    _modalMouseDownTarget = e.target;
  });
  document.getElementById("modal-overlay").addEventListener("click", (e) => {
    if (e.target === e.currentTarget && _modalMouseDownTarget === e.currentTarget) hideModal();
  });

  function showNewPlanModal(prefill) {
    const p = prefill || {};
    const __html = `
      <h3>${p.name ? t("form.plan.title_edit") : t("form.plan.title_create")}</h3>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("plan_card.basic")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.plan.name")} ${tip(t("tip.plan.name"))}</label><input id="m-plan-name" value="${esc(p.name || "")}" ${p.name ? "readonly" : ""} required></div>
            <div class="form-group"><label>${t("form.plan.type")} ${tip(t("tip.plan.type"))}</label><select id="m-plan-type">
              <option value="key" ${(p.type || "key") === "key" ? "selected" : ""}>Key</option>
              <option value="team" ${p.type === "team" ? "selected" : ""}>Team</option>
            </select></div>
            <div class="form-group"><label>${t("form.plan.member_plan")} ${tip(t("tip.plan.member_plan"))}</label><input id="m-plan-member-plan" value="${esc(p.member_plan || "")}"></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("plan_card.simple_limits")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.plan.concurrency")} ${tip(t("tip.plan.concurrency"))}</label><input id="m-plan-concurrency" type="number" value="${p.concurrency_limit || ""}"></div>
            <div class="form-group"><label>${t("form.plan.rpm")} ${tip(t("tip.plan.rpm"))}</label><input id="m-plan-rpm" type="number" value="${p.rpm_limit || ""}"></div>
            <div class="form-group"><label>${t("form.plan.tpm")} ${tip(t("tip.plan.tpm"))}</label><input id="m-plan-tpm" type="number" value="${p.tpm_limit || ""}"></div>
            <div class="form-group"><label>${t("form.plan.total_token")} ${tip(t("tip.plan.total_token"))}</label><input id="m-plan-total-token" type="number" value="${p.total_token_limit || ""}"></div>
            <div class="form-group"><label>${t("form.plan.total_cost")} ${tip(t("tip.plan.total_cost"))}</label><input id="m-plan-total-cost" type="number" step="0.01" value="${p.total_cost_limit || ""}"></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("plan_card.window_limits")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.plan.windows")} ${tip(t("tip.plan.windows"))}</label><div id="m-plan-windows-container" class="wl-editor"></div></div>
          </div>
        </div>
        <div class="form-card form-card-full">
          <div class="form-card-title">${t("plan_card.schedule")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.plan.schedule")} ${tip(t("tip.plan.schedule"))}</label><div id="m-plan-schedule-container" class="schedule-editor"></div><div id="m-plan-schedule-warning" class="schedule-warning"></div></div>
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-plan-submit">${p.name ? t("action.update") : t("action.create")}</button>
      </div>
    `;
    showModal(__html, { xwide: true });

    // ── Window-limits sub-editor ──────────────────────────
    // A plan has exactly ONE window_limits entry. Pass the first item only.
    // normalizeWindowLimit accepts both array and object forms so legacy DB
    // rows written as `[[100, null, null, 60]]` still display correctly.
    const windowsContainer = document.getElementById("m-plan-windows-container");
    const wlRows = Array.isArray(p.window_limits) && p.window_limits.length
      ? [normalizeWindowLimit(p.window_limits[0])].filter(Boolean)
      : [];
    renderWindowLimitsEditor(windowsContainer, wlRows, "wl");

    // ── Schedule sub-editor ───────────────────────────────
    // Each slot card = one ScheduleSlot {hours, concurrency, rpm, tpm, window_limits}.
    // hours is rendered as two <input type="time">; on submit we join them
    // back into the "HH:MM-HH:MM" string the backend expects.
    const scheduleContainer = document.getElementById("m-plan-schedule-container");
    const scheduleWarning = document.getElementById("m-plan-schedule-warning");
    const slotRows = Array.isArray(p.schedule) ? p.schedule.slice() : [];
    renderScheduleEditor(scheduleContainer, scheduleWarning, slotRows);

    // Re-run schedule overlap validation on every input change so the
    // warning surfaces live (not only at submit time).
    const revalidate = () => {
      const slots = collectSchedule(scheduleContainer);
      renderScheduleWarning(scheduleWarning, scheduleContainer, slots);
    };
    scheduleContainer.addEventListener("input", revalidate);
    revalidate();

    document.getElementById("m-plan-submit").addEventListener("click", async () => {
      try {
        const windows = collectWindowLimits(windowsContainer);
        const schedule = collectSchedule(scheduleContainer);
        const conflicts = validateScheduleOverlap(schedule);
        if (conflicts.length) {
          renderScheduleWarning(scheduleWarning, scheduleContainer, schedule);
          // Surface the first conflict to the user as an alert so they don't
          // have to scroll to spot the red border.
          const c = conflicts[0];
          alert(t("form.plan.schedule_conflict", { i: c.i + 1, j: c.j + 1 }));
          return;
        }
        await api("/admin/plans", {
          method: "PUT",
          body: JSON.stringify({
            name: document.getElementById("m-plan-name").value,
            type: document.getElementById("m-plan-type").value,
            member_plan: document.getElementById("m-plan-member-plan").value || null,
            concurrency_limit: document.getElementById("m-plan-concurrency").value ? Number(document.getElementById("m-plan-concurrency").value) : null,
            rpm_limit: document.getElementById("m-plan-rpm").value ? Number(document.getElementById("m-plan-rpm").value) : null,
            tpm_limit: document.getElementById("m-plan-tpm").value ? Number(document.getElementById("m-plan-tpm").value) : null,
            total_token_limit: document.getElementById("m-plan-total-token").value ? Number(document.getElementById("m-plan-total-token").value) : null,
            total_cost_limit: document.getElementById("m-plan-total-cost").value ? Number(document.getElementById("m-plan-total-cost").value) : null,
            window_limits: windows,
            schedule,
          }),
        });
        hideModal();
        invalidateCaches();
        loadPlans();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  // ── Window-limits editor helpers ─────────────────────────
  // Renders a single 4-field row: counts / tokens / costs / window_secs.
  // Each plan has exactly ONE window_limits entry; each schedule slot has
  // exactly ONE too. No add/remove buttons — the row count is fixed at 1
  // so the UI matches the backend's effective_limits() logic (which picks the
  // slot's window_limits[0] or falls back to the plan's window_limits[0]).
  // If `rows` is empty, a blank row is rendered so the user can fill it in.
  function renderWindowLimitsEditor(container, rows, prefix) {
    if (!container) return;
    const w = rows && rows.length ? rows[0] : { counts: null, tokens: null, costs: null, window_secs: 60 };
    container.innerHTML = `
      <div class="wl-row" data-wl-row="0">
        <label class="wl-cell">
          <span class="wl-cell-label">${esc(t("form.plan.window_counts"))}</span>
          <input type="number" min="0" step="1" class="wl-input" data-wl-field="counts"
            value="${w.counts == null ? "" : esc(String(w.counts))}" placeholder="—">
        </label>
        <label class="wl-cell">
          <span class="wl-cell-label">${esc(t("form.plan.window_tokens"))}</span>
          <input type="number" min="0" step="1" class="wl-input" data-wl-field="tokens"
            value="${w.tokens == null ? "" : esc(String(w.tokens))}" placeholder="—">
        </label>
        <label class="wl-cell">
          <span class="wl-cell-label">${esc(t("form.plan.window_costs"))}</span>
          <input type="number" min="0" step="0.01" class="wl-input" data-wl-field="costs"
            value="${w.costs == null ? "" : esc(String(w.costs))}" placeholder="—">
        </label>
        <label class="wl-cell wl-cell-secs">
          <span class="wl-cell-label">${esc(t("form.plan.window_secs"))}</span>
          <input type="number" min="1" step="1" class="wl-input" data-wl-field="window_secs"
            value="${w.window_secs == null ? "" : esc(String(w.window_secs))}" placeholder="60">
        </label>
      </div>`;
  }

  // Collect window_limits from a sub-editor container. Returns [] when the
  // single row is entirely empty (no limits set), otherwise [{...}].
  function collectWindowLimits(container) {
    if (!container) return [];
    const row = container.querySelector("[data-wl-row]");
    if (!row) return [];
    const get = (f) => {
      const el = row.querySelector(`[data-wl-field="${f}"]`);
      const v = el && el.value.trim();
      if (!v) return null;
      return f === "costs" ? Number(v) : Math.max(0, Math.floor(Number(v)));
    };
    const counts = get("counts");
    const tokens = get("tokens");
    const costs = get("costs");
    const secsRaw = row.querySelector('[data-wl-field="window_secs"]');
    const secsVal = secsRaw && secsRaw.value.trim();
    const window_secs = secsVal ? Math.max(1, Math.floor(Number(secsVal))) : 60;
    // window_secs alone is meaningless — only emit an entry if at least one
    // limit dimension is set. Otherwise the backend would treat the plan /
    // slot as having a window cap when the user actually left it blank.
    if (counts == null && tokens == null && costs == null) return [];
    return [{ counts, tokens, costs, window_secs }];
  }

  // ── Schedule sub-editor helpers ─────────────────────────
  function renderScheduleEditor(container, warningEl, slots) {
    if (!container) return;
    // Note: signature is (slot, idx) so it can be passed directly to
    // Array.prototype.map (which calls back with (element, index)).
    // Swapping these two would render "Slot [object Object]1" and read all
    // field values off the number index — silent data-loss bug.
    const renderSlot = (s, idx) => {
      s = s || {};
      // Parse hours "H:MM-HH:MM" (backend tolerates single-digit hours like
      // "9:00-21:00") into start/end for <input type="time">, which REQUIRES
      // the strict "HH:MM" 2-digit form. Without zero-pad the input renders
      // empty and the user thinks their config was lost.
      let start = "", end = "";
      if (s.hours && s.hours.includes("-")) {
        const [a, b] = s.hours.split("-");
        start = padTime((a || "").trim());
        end = padTime((b || "").trim());
      }
      const crossBadge = start && end && toMinutes(end) <= toMinutes(start)
        ? `<span class="slot-cross-badge">${esc(t("form.plan.slot_cross_midnight"))}</span>` : "";
      // Per-slot window-limits: a slot has at most ONE entry — render it as
      // a single row, no add/remove buttons.
      const wlRows = Array.isArray(s.window_limits) ? s.window_limits.map(normalizeWindowLimit).filter(Boolean) : [];
      return `
        <div class="schedule-slot-card" data-slot-idx="${idx}">
          <div class="slot-card-header">
            <span class="slot-card-title">${esc("Slot " + (idx + 1))}</span>
            <span class="slot-time">
              <input type="time" step="600" class="slot-time-input" data-slot-field="start" value="${esc(start)}" aria-label="${esc(t("form.plan.slot_start"))}">
              <span class="slot-dash">—</span>
              <input type="time" step="600" class="slot-time-input" data-slot-field="end" value="${esc(end)}" aria-label="${esc(t("form.plan.slot_end"))}">
              ${crossBadge}
            </span>
            <button type="button" class="slot-remove" aria-label="${esc(t("form.plan.remove_row"))}">×</button>
          </div>
          <div class="slot-card-body">
            <div class="slot-card-grid">
              <label class="slot-cell">${esc(t("form.plan.concurrency"))}<input type="number" min="0" step="1" class="slot-input" data-slot-field="concurrency_limit"
                value="${s.concurrency_limit == null ? "" : esc(String(s.concurrency_limit))}"></label>
              <label class="slot-cell">${esc(t("form.plan.rpm"))}<input type="number" min="0" step="1" class="slot-input" data-slot-field="rpm_limit"
                value="${s.rpm_limit == null ? "" : esc(String(s.rpm_limit))}"></label>
              <label class="slot-cell">${esc(t("form.plan.tpm"))}<input type="number" min="0" step="1" class="slot-input" data-slot-field="tpm_limit"
                value="${s.tpm_limit == null ? "" : esc(String(s.tpm_limit))}"></label>
            </div>
            <div class="slot-card-section">
              <div class="slot-section-label">${esc(t("form.plan.windows"))} ${tip(t("tip.plan.windows"))}</div>
              <div class="slot-wl-editor" data-slot-wl="${idx}"></div>
            </div>
          </div>
        </div>`;
    };
    const slotHtml = slots.map(renderSlot).join("");
    container.innerHTML = slotHtml + `<button type="button" class="slot-add btn-secondary btn-small">${esc(t("form.plan.add_slot"))}</button>`;
    // Wire up per-slot window-limits sub-editors.
    container.querySelectorAll("[data-slot-wl]").forEach((el) => {
      const slotIdx = Number(el.getAttribute("data-slot-wl"));
      const wlRows = Array.isArray(slots[slotIdx] && slots[slotIdx].window_limits)
        ? slots[slotIdx].window_limits.map(normalizeWindowLimit).filter(Boolean)
        : [];
      renderWindowLimitsEditor(el, wlRows, "slot-" + slotIdx + "-wl");
    });
    // Wire up remove buttons (after sub-editors render so children retain their
    // own listeners; removing the parent card tears them down automatically).
    container.querySelectorAll(".slot-remove").forEach((btn) => {
      btn.addEventListener("click", () => {
        const card = btn.closest("[data-slot-idx]");
        if (card) card.remove();
        renumberScheduleSlots(container);
        const slots2 = collectSchedule(container);
        renderScheduleWarning(warningEl, container, slots2);
      });
    });
    // Wire up add button.
    container.querySelector(".slot-add").addEventListener("click", () => {
      const nextIdx = container.querySelectorAll("[data-slot-idx]").length;
      container.insertAdjacentHTML("beforeend", renderSlot({}, nextIdx));
      const newCard = container.querySelector(`[data-slot-idx="${nextIdx}"]`);
      const wlHost = newCard.querySelector("[data-slot-wl]");
      renderWindowLimitsEditor(wlHost, [], "slot-" + nextIdx + "-wl");
      const rm = newCard.querySelector(".slot-remove");
      rm.addEventListener("click", () => {
        newCard.remove();
        renumberScheduleSlots(container);
        const slots2 = collectSchedule(container);
        renderScheduleWarning(warningEl, container, slots2);
      });
    });
  }

  // Pad "9:00" → "09:00" for <input type="time"> which requires strict HH:MM.
  // Tolerates already-padded values and odd whitespace.
  function padTime(hm) {
    if (!hm || !hm.includes(":")) return hm || "";
    const [h, ...rest] = hm.split(":");
    const m = rest.join(":");
    const hNum = parseInt(h, 10);
    if (isNaN(hNum)) return hm;
    return String(hNum).padStart(2, "0") + ":" + m;
  }

  // Renumber slot cards after add/remove so the "Slot N" labels stay in order.
  // Doesn't touch the underlying data — collectSchedule reads from current DOM.
  function renumberScheduleSlots(container) {
    if (!container) return;
    container.querySelectorAll("[data-slot-idx]").forEach((card, i) => {
      card.setAttribute("data-slot-idx", String(i));
      const title = card.querySelector(".slot-card-title");
      if (title) title.textContent = "Slot " + (i + 1);
      const wlHost = card.querySelector("[data-slot-wl]");
      if (wlHost) wlHost.setAttribute("data-slot-wl", String(i));
    });
  }

  // Read the schedule editor into the backend payload shape:
  // [{hours:"HH:MM-HH:MM", concurrency_limit, rpm_limit, tpm_limit, window_limits}, ...].
  function collectSchedule(container) {
    if (!container) return [];
    const out = [];
    container.querySelectorAll("[data-slot-idx]").forEach((card) => {
      const start = (card.querySelector('[data-slot-field="start"]') || {}).value || "";
      const end = (card.querySelector('[data-slot-field="end"]') || {}).value || "";
      const num = (f) => {
        const el = card.querySelector(`[data-slot-field="${f}"]`);
        const v = el && el.value.trim();
        if (!v) return null;
        return Math.max(0, Math.floor(Number(v)));
      };
      const wlHost = card.querySelector("[data-slot-wl]");
      const window_limits = collectWindowLimits(wlHost);
      out.push({
        hours: start && end ? start + "-" + end : "",
        concurrency_limit: num("concurrency_limit"),
        rpm_limit: num("rpm_limit"),
        tpm_limit: num("tpm_limit"),
        window_limits,
      });
    });
    return out;
  }

  // Convert "HH:MM" to minutes since midnight. Returns null on bad input.
  function toMinutes(hm) {
    if (!hm || !hm.includes(":")) return null;
    const [h, m] = hm.split(":").map((x) => parseInt(x, 10));
    if (isNaN(h) || isNaN(m)) return null;
    return h * 60 + m;
  }

  // Check overlap between schedule slots. Returns array of {i, j} conflict
  // pairs (0-indexed). Cross-midnight slots (end<=start) are split into
  // [start, 1440) ∪ [0, end); the standard interval-overlap test then applies.
  function validateScheduleOverlap(slots) {
    const ranges = slots
      .map((s) => {
        if (!s || !s.hours || !s.hours.includes("-")) return null;
        const [a, b] = s.hours.split("-");
        const start = toMinutes((a || "").trim());
        const end = toMinutes((b || "").trim());
        if (start == null || end == null) return null;
        if (start < end) return [[start, end]];
        if (start === end) return [[0, 1440]]; // empty range treats as full day
        return [[start, 1440], [0, end]];
      });
    const conflicts = [];
    for (let i = 0; i < ranges.length; i++) {
      if (!ranges[i]) continue;
      for (let j = i + 1; j < ranges.length; j++) {
        if (!ranges[j]) continue;
        const overlap = ranges[i].some((ra) =>
          ranges[j].some((rb) => Math.max(ra[0], rb[0]) < Math.min(ra[1], rb[1]))
        );
        if (overlap) conflicts.push({ i, j });
      }
    }
    return conflicts;
  }

  // Render the live overlap warning + apply/remove red border on conflicting
  // slot cards. Called on every input/change in the schedule editor.
  function renderScheduleWarning(warningEl, container, slots) {
    if (!warningEl || !container) return;
    const conflicts = validateScheduleOverlap(slots);
    container.querySelectorAll(".schedule-slot-card").forEach((card, idx) => {
      const inConflict = conflicts.some((c) => c.i === idx || c.j === idx);
      card.classList.toggle("slot-conflict", inConflict);
    });
    if (!conflicts.length) {
      warningEl.innerHTML = "";
      return;
    }
    const lines = conflicts
      .map((c) => "<div>" + esc(t("form.plan.schedule_conflict", { i: c.i + 1, j: c.j + 1 })) + "</div>")
      .join("");
    warningEl.innerHTML = lines;
  }

  window._editPlan = async (name) => {
    try {
      const data = await api("/admin/plans");
      const p = (data.plans || []).find((x) => x.name === name);
      if (!p) return;
      showNewPlanModal(p);
    } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
  };

  function showNewKeyModal() {
    showModal(`
      <h3>${t("form.key.title_create")}</h3>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("key_card.basic")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.key.alias")} ${tip(t("tip.key.alias"))}</label><input id="m-key-alias"></div>
            <div class="form-group"><label>${t("form.key.prefix")} ${tip(t("tip.key.prefix"))}</label><input id="m-key-prefix" placeholder="e.g. prod, TeamA, v2" pattern="[a-zA-Z0-9]{1,50}" maxlength="50"></div>
            <div class="form-group"><label>${t("form.key.tag")} ${tip(t("tip.key.tag"))}</label><input id="m-key-tag" placeholder="e.g. production, customer-acme, exp-2026Q1" maxlength="64"></div>
            <div class="form-group"><label>${t("form.key.user_id")} ${tip(t("tip.key.user_id"))}</label><input id="m-key-user"></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("key_card.assignment")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.key.team")} ${tip(t("tip.key.team"))}</label><select id="m-key-team"><option value="">${t("common.none_option")}</option></select></div>
            <div class="form-group"><label>${t("form.key.plan")} ${tip(t("tip.key.plan"))}</label><select id="m-key-plan"><option value="">${t("form.key.plan_default")}</option><option value="__no_plan__">${t("form.key.plan_no_plan")}</option></select></div>
            <div class="form-group field-full"><label>${t("form.key.models")} ${tip(t("tip.key.models"))}</label><div class="model-check-combo" id="m-key-models-combo"></div></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("key_card.limits")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.key.max_budget")} ${tip(t("tip.key.max_budget"))}</label><input id="m-key-budget" type="number" step="0.01"></div>
            <div class="form-group"><label>${t("form.key.rpm")} ${tip(t("tip.key.rpm"))}</label><input id="m-key-rpm" type="number"></div>
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-key-submit">${t("action.create")}</button>
      </div>
    `, { xwide: true });
    // Populate model checkbox combo
    getModelNames().then((names) => {
      const container = document.getElementById("m-key-models-combo");
      if (container) initModelCombo(container, [], names);
    });
    // Populate team dropdown — /admin/teams is POST-only, so teams list comes
    // from the quota overview cache (set by loadQuotaOverview). Fall back to
    // fetching overview on demand if cache is cold.
    const populateTeams = async () => {
      const sel = document.getElementById("m-key-team");
      if (!sel) return;
      let teams = window._teams;
      if (!teams) {
        try {
          const data = await api("/admin/quota/overview");
          teams = data.teams || [];
          window._teams = teams;
        } catch { teams = []; }
      }
      teams.forEach((t) => {
        const o = document.createElement("option");
        o.value = t.team_id;
        o.textContent = t.team_alias || t.team_id;
        sel.appendChild(o);
      });
    };
    populateTeams();
    getKeyPlanNames().then((names) => {
      const sel = document.getElementById("m-key-plan");
      if (sel) names.forEach((n) => { const o = document.createElement("option"); o.value = n; o.textContent = n; sel.appendChild(o); });
    });
    // Helper: convert select value to API payload. Three states:
    //   ""            → field omitted (use default_plan at runtime)
    //   "__no_plan__" → null (explicit opt-out, no default fallback)
    //   "{name}"      → name string
    const planPayload = () => {
      const v = document.getElementById("m-key-plan").value;
      if (v === "__no_plan__") return null;
      if (v === "") return undefined; // omitted from JSON body entirely
      return v;
    };
    document.getElementById("m-key-submit").addEventListener("click", async () => {
      try {
        const modelsVal = getComboModels("m-key-models-combo");
        const data = await api("/admin/keys", {
          method: "POST",
          body: JSON.stringify({
            key_alias: document.getElementById("m-key-alias").value.trim() || null,
            key_prefix: document.getElementById("m-key-prefix").value.trim() || null,
            tag: document.getElementById("m-key-tag").value.trim() || null,
            user_id: document.getElementById("m-key-user").value || null,
            team_id: document.getElementById("m-key-team").value || null,
            models: modelsVal || ["all-team-models"],
            max_budget: document.getElementById("m-key-budget").value ? Number(document.getElementById("m-key-budget").value) : null,
            rpm_limit: document.getElementById("m-key-rpm").value ? Number(document.getElementById("m-key-rpm").value) : null,
            ...(planPayload() === undefined ? {} : { plan_name: planPayload() }),
          }),
        });
        const rawKey = data.key;
        hideModal();
        showModal(`
          <h3>${t("form.key.created_title")}</h3>
          <p class="key-warning">${t("form.key.copy_warning")}</p>
          <div class="key-display">${esc(rawKey)}</div>
          <div class="modal-actions" style="justify-content:space-between">
            <button class="btn-secondary btn-inline" onclick="window._copyText(this,'${esc(rawKey)}')">${t("action.copy")}</button>
            <button class="btn-primary" onclick="hideModal(); window._loadKeysPage();">${t("action.done")}</button>
          </div>
        `);
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  function showImportHelpModal() {
    const jsonlTemplate =
`{"key_alias":"alice","key_name":"Alice Wang","key_prefix":"prod","tag":"production","user_id":"alice","team_id":"team-eng","models":["gpt-4","claude-3"],"rpm_limit":60,"tpm_limit":100000,"max_budget":100.0,"budget_duration":"30d","expires":"2026-12-31 23:59:59","metadata":{"env":"prod","tier":"paid"},"plan_name":"default"}
{"key_alias":"bob","key_prefix":"stg","tag":"staging","models":["all-team-models"],"team_id":"team-eng"}
{"key_alias":"ci-runner","key_prefix":"ci","tag":"automation","models":["gpt-4"],"rpm_limit":30}`;
    const csvTemplate =
`key_alias,key_name,key_prefix,tag,user_id,team_id,models,rpm_limit,tpm_limit,max_budget,budget_duration,expires,metadata,plan_name
alice,Alice Wang,prod,production,alice,team-eng,"gpt-4|claude-3",60,100000,100.0,30d,"2026-12-31 23:59:59","{""env"":""prod"",""tier"":""paid""}",default
bob,,stg,staging,,team-eng,all-team-models,,,,,,,
ci-runner,,ci,automation,,,gpt-4,30,,,,,,`;
    const fieldsTable = t("keys.import_help.fields_table");
    showModal(`
      <h3>${t("keys.import_help.title")}</h3>
      <p class="muted">${t("keys.import_help.intro")}</p>

      <h4>${t("keys.import_help.fields_title")}</h4>
      ${fieldsTable}

      <h4>${t("keys.import_help.jsonl_title")} <span class="muted" style="font-size:11px">${t("keys.import_help.copy_hint")}</span></h4>
      <pre id="help-jsonl" style="background:var(--surface3);padding:8px;border-radius:4px;font-size:11px;overflow-x:auto;max-height:200px">${esc(jsonlTemplate)}</pre>
      <button class="btn-small" onclick="window._copyText(this, document.getElementById('help-jsonl').textContent)">${t("keys.import_help.copy_jsonl")}</button>

      <h4>${t("keys.import_help.csv_title")}</h4>
      <pre id="help-csv" style="background:var(--surface3);padding:8px;border-radius:4px;font-size:11px;overflow-x:auto;max-height:200px">${esc(csvTemplate)}</pre>
      <button class="btn-small" onclick="window._copyText(this, document.getElementById('help-csv').textContent)">${t("keys.import_help.copy_csv")}</button>

      <div class="modal-actions">
        <button class="btn-primary" onclick="hideModal()">${t("action.close")}</button>
      </div>
    `, { xwide: true });
  }

  function showImportKeysModal() {
    showModal(`
      <h3>${t("keys.import.title")}</h3>
      <p class="muted">${t("keys.import.intro")}</p>
      <div class="form-group">
        <label>${t("keys.import.file_label")}</label>
        <input type="file" id="m-import-file" accept=".jsonl,.csv">
      </div>
      <details style="margin:8px 0">
        <summary class="muted" style="cursor:pointer">${t("keys.import_help.format_ref")}</summary>
        <pre style="background:var(--surface3);padding:8px;border-radius:4px;font-size:11px;overflow-x:auto">${t("keys.import.sample_block")}</pre>
      </details>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-import-submit">${t("keys.import.submit")}</button>
      </div>
    `, { xwide: true });
    document.getElementById("m-import-submit").addEventListener("click", async () => {
      const fileInput = document.getElementById("m-import-file");
      const file = fileInput && fileInput.files && fileInput.files[0];
      if (!file) { alert(t("keys.import.no_file")); return; }
      const fd = new FormData();
      fd.append("file", file);
      try {
        const resp = await fetch("/dashboard/api/admin/keys/import", {
          method: "POST",
          body: fd,
          credentials: "include",
        });
        const data = await resp.json();
        if (!resp.ok) {
          alert(t("keys.import.failed", { reason: data.error || resp.status }));
          return;
        }
        renderImportResult(data);
      } catch (err) { alert(t("keys.import.error", { reason: err.message })); }
    });
  }

  // Skip reasons returned by the batch/import endpoint. Map known machine
  // reasons to i18n labels; unknown reasons fall back to the raw string.
  const IMPORT_SKIP_REASON_KEYS = {
    invalid_prefix: "keys.import.reason.invalid_prefix",
    invalid_tag: "keys.import.reason.invalid_tag",
    invalid_limits: "keys.import.reason.invalid_limits",
    duplicate: "keys.import.reason.duplicate",
    invalid_plan: "keys.import.reason.invalid_plan",
    assignment_failed: "keys.import.reason.assignment_failed",
    rollback_failed: "keys.import.reason.rollback_failed",
    db_error: "keys.import.reason.db_error",
  };
  function importSkipReasonLabel(reason) {
    const key = IMPORT_SKIP_REASON_KEYS[reason];
    return key ? t(key) : reason;
  }

  function renderImportResult(data) {
    const createdRows = (data.created || []).map((c) => `<tr>
      <td class="mono">${esc(c.key_alias || "-")}</td>
      <td class="mono" style="font-size:11px">${esc(c.key)}</td>
      <td><button class="btn-small" onclick="window._copyText(this,'${esc(c.key)}')">${t("action.copy")}</button></td>
    </tr>`).join("");
    const skippedRows = (data.skipped || []).map((s) => `<tr>
      <td>${esc(s.key_alias || "-")}</td>
      <td class="muted">${esc(importSkipReasonLabel(s.reason))}</td>
    </tr>`).join("");
    const parseErrorRows = (data.parse_errors || []).map((e) => `<tr>
      <td class="mono">${t("keys.import.line_n", { n: e.line })}</td>
      <td class="muted">${esc(e.reason)}</td>
    </tr>`).join("");
    // Download button: server returns a same-format attachment with the
    // generated api_key column/field appended. We trigger it client-side
    // via Blob so we don't need a second round-trip.
    const dl = data.download;
    const downloadBlock = (dl && dl.content) ? `
      <div class="form-card" style="margin:12px 0;background:var(--surface3)">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:12px">
          <div>
            <div style="font-weight:600">${t("keys.import.download_ready")}</div>
            <div class="muted" style="font-size:12px;margin-top:4px">
              ${t("keys.import.download_hint", { rows: dl.rows, file: `<code>${esc(dl.filename)}</code>` })}
            </div>
          </div>
          <button class="btn-primary" id="m-import-download">${t("keys.import.download_btn")}</button>
        </div>
      </div>` : "";
    showModal(`
      <h3>${t("keys.import.result_title")}</h3>
      <p>${t("keys.import.result_summary", {
        file: `<code>${esc(data.file_name)}</code>`,
        parsed: `<b>${data.parsed}</b>`,
        created: `<b style="color:var(--success)">${data.created_count}</b>`,
        skipped: `<b style="color:var(--danger)">${data.skipped_count}</b>`,
      })}</p>
      ${downloadBlock}
      ${data.created && data.created.length ? `
        <h4>${t("keys.import.created_title")} <span class="muted" style="font-size:11px">${t("keys.import.copy_now_hint")}</span></h4>
        <table style="width:100%">
          <tr><th>${t("keys.import.col_alias")}</th><th>${t("keys.import.col_raw_key")}</th><th></th></tr>
          ${createdRows}
        </table>` : ""}
      ${data.skipped && data.skipped.length ? `
        <h4>${t("keys.import.skipped_title")}</h4>
        <table style="width:100%">
          <tr><th>${t("keys.import.col_alias")}</th><th>${t("keys.import.col_reason")}</th></tr>
          ${skippedRows}
        </table>` : ""}
      ${data.parse_errors && data.parse_errors.length ? `
        <h4>${t("keys.import.parse_errors_title")}</h4>
        <table style="width:100%">
          <tr><th>${t("keys.import.col_location")}</th><th>${t("keys.import.col_reason")}</th></tr>
          ${parseErrorRows}
        </table>` : ""}
      <div class="modal-actions">
        <button class="btn-primary" onclick="hideModal(); window._loadKeysPage();">${t("action.done")}</button>
      </div>
    `, { xwide: true });
    if (dl && dl.content) {
      const btn = document.getElementById("m-import-download");
      if (btn) btn.addEventListener("click", () => {
        const blob = new Blob([dl.content], { type: dl.mime || "text/plain" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = dl.filename;
        document.body.appendChild(a);
        a.click();
        document.body.removeChild(a);
        URL.revokeObjectURL(url);
      });
    }
  }

  async function showEditKeyModal(key) {
    const existingModels = Array.isArray(key.models) ? key.models : [];
    const isVip = key.metadata && key.metadata.vip === true;
    const isPromptLogExcluded = (window._promptLogExcludedKeys || []).includes(key.token_hash);
    // Plans drive the assignment dropdown — load before rendering so the
    // <select> can populate synchronously.
    // Build team options for the editable team_id select. Uses window._teams
    // cache (populated by loadQuotaOverview); falls back to fetching overview
    // if cold. The first option is "no team" (value=""), which sets team_id
    // to NULL via the backend's empty-string→NULL translation.
    const teamOptionsHtml = await (async () => {
      let teams = window._teams;
      if (!teams) {
        try {
          const data = await api("/admin/quota/overview");
          teams = data.teams || [];
          window._teams = teams;
        } catch { teams = []; }
      }
      const opts = [`<option value="">${t("common.none_option")}</option>`];
      teams.forEach((tm) => {
        const sel = (tm.team_id === key.team_id) ? "selected" : "";
        opts.push(`<option value="${esc(tm.team_id)}" ${sel}>${esc(tm.team_alias || tm.team_id)}</option>`);
      });
      return opts.join("");
    })();
    const planNames = await getKeyPlanNames();
    // Three plan-assignment states map to <select> values:
    //   ""              → no DB row (follows default_plan at runtime)
    //   "__no_plan__"   → row with plan_name IS NULL (explicit opt-out)
    //   "{plan_name}"   → row with plan_name = name
    let currentPlanSel = "";
    if (key.plan_assignment_kind === "no_plan") {
      currentPlanSel = "__no_plan__";
    } else if (key.plan_assignment_kind === "plan") {
      currentPlanSel = key.plan_name || "";
    }
    const planOptions = [
        { value: "", label: t("form.key.plan_default") },
        { value: "__no_plan__", label: t("form.key.plan_no_plan") },
      ]
      .concat(planNames.map((n) => ({ value: n, label: n })))
      .map((o) => `<option value="${esc(o.value)}" ${o.value === currentPlanSel ? "selected" : ""}>${esc(o.label)}</option>`)
      .join("");
    const __html = `
      <h3>${t("form.key.title_edit")}</h3>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("key_card.basic")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.key.key_name")} ${tip(t("tip.key.key_name"))}</label><input id="m-edit-key-name" value="${esc(key.key_name || "")}"></div>
            <div class="form-group"><label>${t("form.key.alias")} ${tip(t("tip.key.alias_short"))}</label><input id="m-edit-alias" value="${esc(key.key_alias || "")}"></div>
            <div class="form-group"><label>${t("form.key.user_id")} ${tip(t("tip.key.user_id_short"))}</label><input id="m-edit-user" value="${esc(key.user_id || "")}"></div>
            <div class="form-group"><label>${t("form.key.team_id")} ${tip(t("tip.key.team_id"))}</label><select id="m-edit-team" style="background:var(--surface3)">${teamOptionsHtml}</select></div>
            <div class="form-group"><label>${t("form.key.prefix")} ${tip(t("tip.key.prefix_readonly"))}</label><input value="${esc(key.key_prefix ? "sk-" + key.key_prefix + "-***" : "sk-***")}" readonly style="background:var(--surface3);cursor:not-allowed;font-family:var(--mono);font-size:12px"></div>
            <div class="form-group field-full"><label>${t("form.key.tag")} ${tip(t("tip.key.tag_clearable"))}</label><input id="m-edit-tag" value="${esc(key.tag || "")}" maxlength="64"></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("key_card.assignment")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.key.models")} ${tip(t("tip.key.models"))}</label><div class="model-check-combo" id="m-edit-models-combo"></div></div>
            <div class="form-group field-full"><label>${t("form.key.plan")} ${tip(t("tip.key.plan_edit"))}</label><select id="m-edit-plan">${planOptions}</select></div>
          </div>
        </div>
        <div class="form-card">
          <div class="form-card-title">${t("key_card.limits")}</div>
          <div class="form-card-grid">
            <div class="form-group"><label>${t("form.key.rpm")} ${tip(t("tip.key.rpm_edit"))}</label><input id="m-edit-rpm" type="number" min="0" value="${key.rpm_limit != null ? key.rpm_limit : ""}"></div>
            <div class="form-group"><label>${t("form.key.tpm")} ${tip(t("tip.key.tpm_edit"))}</label><input id="m-edit-tpm" type="number" min="0" value="${key.tpm_limit != null ? key.tpm_limit : ""}"></div>
            <div class="form-group"><label>${t("form.key.max_budget")} ${tip(t("tip.key.max_budget_edit"))}</label><input id="m-edit-budget" type="number" step="0.01" min="0" value="${key.max_budget != null ? key.max_budget : ""}"></div>
            <div class="form-group"><label>${t("form.key.budget_duration")} ${tip(t("tip.key.budget_duration"))}</label><input id="m-edit-budget-duration" value="${esc(key.budget_duration || "")}" placeholder="1d / 7d / 30d"></div>
            <div class="form-group field-full"><label>${t("form.key.expires")} ${tip(t("tip.key.expires"))}</label><input id="m-edit-expires" value="${esc(key.expires || "")}" placeholder="2026-12-31 23:59:59" style="font-family:var(--mono);font-size:12px"></div>
            <div class="form-group field-full"><label>${t("form.key.vip")} ${tip(t("tip.key.vip"))}</label><div style="display:flex;align-items:center;gap:8px;padding-top:4px"><input type="checkbox" id="m-edit-vip" ${isVip ? "checked" : ""}><span style="font-weight:600;color:var(--warn);white-space:nowrap">${t("form.key.vip_label")}</span></div></div>
            <div class="form-group field-full"><label>${t("form.key.prompt_log")} ${tip(t("tip.key.prompt_log"))}</label><div style="display:flex;align-items:center;gap:8px;padding-top:4px"><input type="checkbox" id="m-edit-no-prompt-log" ${isPromptLogExcluded ? "checked" : ""}><span style="font-weight:600;color:var(--danger);white-space:nowrap">${t("form.key.prompt_log_label")}</span></div></div>
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-edit-submit">${t("action.save")}</button>
      </div>
    `;
    showModal(__html, { xwide: true });
    // Populate model checkbox combo with existing models pre-checked
    getModelNames().then((names) => {
      const container = document.getElementById("m-edit-models-combo");
      if (container) initModelCombo(container, existingModels, names);
    });
    document.getElementById("m-edit-submit").addEventListener("click", async () => {
      try {
        const keyNameVal = document.getElementById("m-edit-key-name").value.trim();
        const aliasVal = document.getElementById("m-edit-alias").value.trim();
        const userVal = document.getElementById("m-edit-user").value.trim();
        const tagVal = document.getElementById("m-edit-tag").value.trim();
        const modelsVal = getComboModels("m-edit-models-combo");
        const vipChecked = document.getElementById("m-edit-vip").checked;
        const budgetDurVal = document.getElementById("m-edit-budget-duration").value.trim();
        const expiresVal = document.getElementById("m-edit-expires").value.trim();
        // Preserve existing metadata fields, only update vip flag.
        const existingMeta = key.metadata && typeof key.metadata === "object" ? key.metadata : {};
        const body = {
          key_name: keyNameVal || null,
          key_alias: aliasVal || null,
          user_id: userVal || null,
          // team_id: empty string = remove from team (NULL), value = move to
          // that team. Always send the select's value so COALESCE+CASE on the
          // backend writes NULL or the new id — null would skip the update.
          team_id: document.getElementById("m-edit-team").value,
          // tag: empty string clears, null leaves untouched. Always send the
          // trimmed value so COALESCE on the backend either writes "" or the
          // new label — never silently preserves stale tag.
          tag: tagVal,
          models: modelsVal || ["all-team-models"],
          max_budget: document.getElementById("m-edit-budget").value ? Number(document.getElementById("m-edit-budget").value) : null,
          rpm_limit: document.getElementById("m-edit-rpm").value ? Number(document.getElementById("m-edit-rpm").value) : null,
          tpm_limit: document.getElementById("m-edit-tpm").value ? Number(document.getElementById("m-edit-tpm").value) : null,
          // budget_duration/expires: empty string means "clear" (not "skip"),
          // so send "" rather than null when the user wiped the field.
          budget_duration: budgetDurVal,
          expires: expiresVal || null,
          metadata: Object.assign({}, existingMeta, { vip: vipChecked }),
        };
        await api(`/admin/keys/${encodeURIComponent(key.token_hash)}`, {
          method: "PUT",
          body: JSON.stringify(body),
        });
        // Plan assignment lives in a separate table (boom_key_plan_assignment)
        // so it has its own endpoints. Sync only when the dropdown changed —
        // avoids a spurious POST/DELETE churn on every save. These are part
        // of the same user-initiated save, so skipConfirm avoids re-prompting
        // (the user already confirmed via the PUT above).
        //   ""            → DELETE (row goes away, follows default_plan)
        //   "__no_plan__" → POST with plan_name=null (explicit opt-out)
        //   "{name}"      → POST with plan_name=name
        const newPlanSel = document.getElementById("m-edit-plan").value;
        if (newPlanSel !== currentPlanSel) {
          if (newPlanSel === "") {
            await api(`/admin/assignments/${encodeURIComponent(key.token_hash)}`, { method: "DELETE", skipConfirm: true });
          } else if (newPlanSel === "__no_plan__") {
            await api("/admin/assignments", {
              method: "POST",
              body: JSON.stringify({ key_hash: key.token_hash, plan_name: null }),
              skipConfirm: true,
            });
          } else {
            await api("/admin/assignments", {
              method: "POST",
              body: JSON.stringify({ key_hash: key.token_hash, plan_name: newPlanSel }),
              skipConfirm: true,
            });
          }
        }
        // Update prompt log exclusion for this key.
        const noPromptLog = document.getElementById("m-edit-no-prompt-log").checked;
        if (noPromptLog !== isPromptLogExcluded) {
          await api("/admin/prompt-log/key", {
            method: "POST",
            body: JSON.stringify({ key_hash: key.token_hash, excluded: noPromptLog }),
            skipConfirm: true,
          });
        }
        hideModal();
        loadKeys();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  }

  // ── Admin: Quota Management ───────────────────────────
  // Two views share the same #admin-quota section:
  //   #/admin/quota                       → overview (team cards)
  //   #/admin/quota/team/{team_id}        → team detail (paginated keys)
  //   #/admin/quota/unassigned            → unassigned keys (paginated)

  let quotaKeysPage = 1;
  let quotaKeysSearch = "";
  let quotaKeysSort = "cost";
  let quotaKeysSearchTimer = null;

  async function loadQuota() {
    const hash = location.hash || "";
    if (hash.includes("/admin/quota/team/")) {
      const m = hash.match(/\/admin\/quota\/team\/([^/?#]+)/);
      const tid = m ? decodeURIComponent(m[1]) : null;
      if (tid) { renderQuotaTeamDetail(tid); return; }
    } else if (hash.includes("/admin/quota/unassigned")) {
      renderQuotaUnassigned();
      return;
    }
    loadQuotaOverview();
  }

  async function loadQuotaOverview() {
    const wrap = document.getElementById("quota-overview-wrap");
    if (!wrap) return;
    loadDecisionBaseBar();
    wrap.innerHTML = '<p class="loading">' + t("common.loading") + '</p>';
    try {
      // Load prompt-log status alongside — to know which teams are excluded.
      try {
        const plData = await api("/admin/prompt-log/status");
        window._promptLogExcludedTeams = plData.excluded_teams || [];
      } catch { window._promptLogExcludedTeams = []; }
      // Cache default_team_plan + explicit assignments for the create/edit modal.
      // We don't have list_teams anymore — derive from quota overview teams.
      const data = await api("/admin/quota/overview");
      const assignments = {};
      const defaultTeamPlan = (data.default_team_plan) || null;
      (data.teams || []).forEach((tm) => {
        if (tm.plan_explicit && tm.plan_name) assignments[tm.team_id] = tm.plan_name;
      });
      window._teamPlanState = { default_team_plan: defaultTeamPlan, assignments };
      // Cache teams list for the key-creation modal dropdown.
      window._teams = data.teams || [];
      // Cache the no-team rollup for the unassigned detail metrics strip.
      window._noTeamRollup = data.no_team || {};
      // Cache the team-plan names list once for the plan dropdowns.
      // On fetch failure stay uncached — a transient error (session race,
      // instance restart) must not poison the dropdowns until page reload.
      if (!window._teamPlanNames) {
        try { window._teamPlanNames = await getTeamPlanNames(); } catch { /* retry next load */ }
      }
      // Cache model names once for the toolbar model filter + card controls.
      if (!window._allModelNames) {
        try { window._allModelNames = await getModelNames(); } catch { /* retry next load */ }
      }
      renderQuotaOverview(data);
    } catch (err) {
      wrap.innerHTML = `<p class="error-msg">${t("common.failed_to_load", { what: t("quota.title"), message: esc(err.message) })}</p>`;
    }
  }

  // Decision-base switch (boom_config KV, DB-authoritative). Shared = every
  // instance admits against the global base + its own unpushed increments;
  // local = each instance enforces independently. Counter deltas push
  // incrementally in BOTH modes — the switch only gates the pull step.
  // No-DB mode hides the bar (endpoint 400s, quota page is DB-only anyway).
  async function loadDecisionBaseBar() {
    const wrap = document.getElementById("quota-decision-base-wrap");
    if (!wrap) return;
    let shared = false;
    try {
      shared = !!(await api("/admin/decision-base")).shared;
    } catch { wrap.innerHTML = ""; return; }
    wrap.innerHTML = `
      <div class="decision-base-bar">
        <label class="decision-base-label">
          <input type="checkbox" id="quota-decision-base-chk" ${shared ? "checked" : ""}>
          <span>${t("quota.decision_base_label")}</span>
        </label>
        <span class="decision-base-mode">${shared ? t("quota.decision_base_shared") : t("quota.decision_base_local")}</span>
        <span class="decision-base-tip">${t("quota.decision_base_tip")}</span>
      </div>`;
    const chk = document.getElementById("quota-decision-base-chk");
    chk.addEventListener("change", async () => {
      const target = chk.checked;
      try {
        await api("/admin/decision-base", {
          method: "PUT",
          body: JSON.stringify({ shared: target }),
        });
        loadDecisionBaseBar();
      } catch (e) {
        chk.checked = !target;
        if (String(e.message || "") !== t("common.canceled")) alert(e.message || "failed");
      }
    });
  }

  // Render the team's effective limits as a compact tag strip. The plan name
  // itself lives in the card's plan dropdown (summary line), so this block
  // carries only the numeric spec. Unset dimensions show "∞" so the operator
  // can tell "unlimited" apart from "not applicable".
  function renderTeamEffectiveLimits(el) {
    const INF = "∞";
    const fmtOrInf = (v, fmt) => (v == null ? INF : fmt(v));
    const fmtNum = (v) => formatNumber(Number(v));
    const fmtCost = (v) => "¥" + (Number(v) || 0).toLocaleString(undefined, { maximumFractionDigits: 2 });

    if (!el) {
      return `<div class="team-limits-block">
        <div class="plan-tags"><span class="muted">${esc(t("quota.team_limits_empty") || "—")}</span></div>
      </div>`;
    }

    // Aggregate window_limits by secs → {counts, tokens, costs}.
    // rpm_limit / tpm_limit are 60s-window shorthands; merge them into the 60s
    // bucket if not already set there (so we render one combined 60s tag).
    const bySecs = new Map();
    (el.window_limits || []).forEach((w) => {
      const [counts, tokens, costs, secs] = w;
      if (!bySecs.has(secs)) bySecs.set(secs, {});
      const e = bySecs.get(secs);
      if (counts != null) e.counts = counts;
      if (tokens != null) e.tokens = tokens;
      if (costs != null) e.costs = costs;
    });
    // Ensure a 60s bucket always exists — RPM/TPM live there. If plan didn't
    // configure either and no 60s window_limits entry exists, we still show
    // the 60s slot as "∞" so the operator sees that short-window dimension
    // is unrestricted (rather than silently absent).
    if (!bySecs.has(60)) bySecs.set(60, {});
    const min60 = bySecs.get(60);
    if (min60.counts == null && el.rpm_limit != null) min60.counts = el.rpm_limit;
    if (min60.tokens == null && el.tpm_limit != null) min60.tokens = el.tpm_limit;

    const tags = [];
    // Concurrency
    tags.push(`<span class="plan-tag"><span class="plan-tag-label">${esc(t("plan.dim.concurrency"))}</span><span class="plan-tag-value">${fmtOrInf(el.concurrency_limit, fmtNum)}</span></span>`);
    // Windows sorted by secs ascending (always includes 60s due to above).
    const sortedSecs = [...bySecs.keys()].sort((a, b) => a - b);
    sortedSecs.forEach((secs) => {
      const e = bySecs.get(secs);
      const label = secs === 60 ? "60s" : formatDuration(secs);
      const parts = [];
      if (e.counts != null) parts.push(`${fmtNum(e.counts)} ${t("quota.col.counts_short") || "req"}`);
      if (e.tokens != null) parts.push(`${fmtNum(e.tokens)} tok`);
      if (e.costs != null) parts.push(fmtCost(e.costs));
      tags.push(`<span class="plan-tag"><span class="plan-tag-label">${esc(label)}</span><span class="plan-tag-value">${esc(parts.join(" / ") || INF)}</span></span>`);
    });
    // Cumulative totals
    tags.push(`<span class="plan-tag"><span class="plan-tag-label">${esc(t("plan.dim.total_tokens"))}</span><span class="plan-tag-value">${fmtOrInf(el.total_token_limit, fmtNum)}</span></span>`);
    tags.push(`<span class="plan-tag"><span class="plan-tag-label">${esc(t("plan.dim.total_cost") || "Total Cost")}</span><span class="plan-tag-value">${fmtOrInf(el.total_cost_limit, fmtCost)}</span></span>`);

    return `<div class="team-limits-block">
      <div class="plan-tags">${tags.join("")}</div>
    </div>`;
  }

  // ── Team page: client-side view state ──────────────────
  // Teams are a small set (tens, not thousands) — filter/sort/pagination run
  // entirely client-side by toggling card visibility; no server round-trip.
  const quotaTeamView = { query: "", sort: "default", plan: "", model: "", page: 1 };
  const quotaTeamPageSize = 20;
  let teamControlSeq = 0;
  const teamNameOrder = new Intl.Collator("zh-CN", { numeric: true });

  // Pinyin initial for the team avatar chip. Latin letters pass through
  // uppercased; CJK characters walk pinyin-family boundaries with the
  // zh-CN pinyin collator (each boundary char starts a syllable family).
  function teamInitial(name) {
    const first = String(name || "").trim().charAt(0);
    if (!first) return "T";
    if (/[a-z]/i.test(first)) return first.toUpperCase();
    if (/[一-鿿]/.test(first)) {
      const collator = new Intl.Collator("zh-CN-u-co-pinyin");
      const starts = ["阿","八","擦","搭","蛾","发","噶","哈","击","喀","垃","妈","拿","哦","啪","期","然","撒","塌","挖","昔","压","匝"];
      const letters = "ABCDEFGHJKLMNOPQRSTWXYZ";
      let result = "A";
      starts.forEach((v, i) => { if (collator.compare(first, v) >= 0) result = letters[i]; });
      return result;
    }
    return first;
  }

  function teamChevron() {
    return '<svg class="team-chevron" viewBox="0 0 16 16" aria-hidden="true"><path d="m4 6 4 4 4-4"/></svg>';
  }

  function teamDisplayName(tm) {
    return tm.team_alias || tm.team_id;
  }

  // Styled replacement for the native confirm() — used by this page's card
  // actions only (menu items, inline control changes). All other pages keep
  // the native confirm() inside api().
  function uiConfirm(message, opts = {}) {
    return new Promise((resolve) => {
      let settled = false;
      const overlay = document.getElementById("modal-overlay");
      const settle = (v) => {
        if (settled) return;
        settled = true;
        overlay.removeEventListener("click", onOverlay);
        resolve(v);
      };
      showModal(`
        <h3>${esc(opts.title || t("action.confirm"))}</h3>
        <p class="ui-confirm-message">${message}</p>
        <div class="modal-actions">
          <button class="btn-secondary btn-inline" id="ui-confirm-cancel">${esc(t("action.cancel"))}</button>
          <button class="${opts.danger ? "btn-danger" : "btn-primary"}" id="ui-confirm-ok">${esc(opts.confirmLabel || t("action.confirm"))}</button>
        </div>
      `);
      document.getElementById("ui-confirm-cancel").addEventListener("click", () => { hideModal(); settle(false); });
      document.getElementById("ui-confirm-ok").addEventListener("click", () => { hideModal(); settle(true); });
      // The overlay click dismisses the modal via the existing handler —
      // hook it so the promise settles false instead of hanging forever.
      const onOverlay = () => setTimeout(() => {
        if (document.getElementById("modal-overlay").classList.contains("hidden")) settle(false);
      }, 0);
      overlay.addEventListener("click", onOverlay);
    });
  }

  function teamDefaultPlanLabel() {
    const tps = window._teamPlanState || { default_team_plan: null };
    return t("quota.team_plan_default") + (tps.default_team_plan ? " (" + tps.default_team_plan + ")" : "");
  }

  // Allowed-models multi-select (details/summary popup — pure CSS, no JS
  // positioning). Full access = empty models array OR ["all-team-models"]
  // (litellm semantic, CLAUDE.md); submits [] for full access, else the
  // checked model list.
  function teamModelsControlHTML(tm) {
    const models = Array.isArray(tm.models) ? tm.models : [];
    const isFull = models.length === 0 || models.includes("all-team-models");
    const allNames = window._allModelNames || [];
    const label = isFull ? t("quota.team_models_all") : models.join(", ");
    return `<details class="team-model-select" data-team="${esc(tm.team_id)}">
      <summary class="team-value" aria-label="${esc(t("quota.team_models_title"))}"><span title="${esc(label)}">${esc(label)}</span>${teamChevron()}</summary>
      <div class="team-model-options">
        <label><input type="checkbox" value="all-team-models" ${isFull ? "checked" : ""}><span>${esc(t("quota.team_models_all"))}</span></label>
        <div class="team-dropdown-divider"></div>
        ${allNames.map((n) => `<label><input type="checkbox" value="${esc(n)}" ${!isFull && models.includes(n) ? "checked" : ""}><span>${esc(n)}</span></label>`).join("")}
      </div>
    </details>`;
  }

  // Reset a models control back to `models` (server truth) — used when the
  // user cancels the change confirmation or the PUT fails.
  function restoreTeamModelChecks(control, models) {
    const list = Array.isArray(models) ? models : [];
    const isFull = list.length === 0 || list.includes("all-team-models");
    const allCb = control.querySelector('input[value="all-team-models"]');
    allCb.checked = isFull;
    control.querySelectorAll('input[type="checkbox"]:not([value="all-team-models"])').forEach((cb) => {
      cb.checked = !isFull && list.includes(cb.value);
      cb.disabled = isFull;
    });
    const label = control.querySelector("summary > span");
    const text = isFull ? t("quota.team_models_all") : list.join(", ");
    label.textContent = text;
    label.title = text;
  }

  // Plan radio dropdown. value="" = follow default_team_plan.
  function teamPlanControlHTML(tm) {
    const names = [...(window._teamPlanNames || [])];
    const explicit = !!(tm.plan_explicit && tm.plan_name);
    if (explicit && !names.includes(tm.plan_name)) names.push(tm.plan_name);
    const radioName = "team-plan-" + ++teamControlSeq;
    const display = explicit ? tm.plan_name : teamDefaultPlanLabel();
    return `<details class="team-plan-dropdown" data-team="${esc(tm.team_id)}">
      <summary class="team-value" aria-label="${esc(t("teams.col.plan"))}"><span title="${esc(display)}">${esc(display)}</span>${teamChevron()}</summary>
      <div class="team-plan-options" role="group" aria-label="${esc(t("teams.col.plan"))}">
        <label><input type="radio" name="${radioName}" value="" ${explicit ? "" : "checked"}><span>${esc(teamDefaultPlanLabel())}</span></label>
        ${names.map((n) => `<label><input type="radio" name="${radioName}" value="${esc(n)}" ${explicit && n === tm.plan_name ? "checked" : ""}><span>${esc(n)}</span></label>`).join("")}
      </div>
    </details>`;
  }

  function teamCardHTML(tm) {
    const displayName = teamDisplayName(tm);
    const tokens = Number(tm.total_input_tokens || 0) + Number(tm.total_output_tokens || 0);
    const keyCount = Number(tm.key_count || 0);
    const isExcluded = (window._promptLogExcludedTeams || []).includes(tm.team_id);
    const menuDots = '<svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="5" r="2.2" fill="currentColor" stroke="none"/><circle cx="12" cy="12" r="2.2" fill="currentColor" stroke="none"/><circle cx="12" cy="19" r="2.2" fill="currentColor" stroke="none"/></svg>';
    return `<section class="team-card" data-team="${esc(tm.team_id)}">
      <div class="team-card-head">
        <span class="team-symbol" aria-hidden="true">${esc(teamInitial(displayName))}</span>
        <div class="team-card-title">
          <button type="button" class="team-name" data-team-action="detail" title="${esc(tm.team_id)}">${esc(displayName)}</button>
          ${tm.team_alias ? `<p class="team-card-id">${esc(tm.team_id)}</p>` : ""}
        </div>
        <details class="team-menu">
          <summary aria-label="${esc(displayName)} · ${esc(t("quota.menu.operations"))}">${menuDots}</summary>
          <div class="team-menu-pop">
            <button type="button" data-team-action="detail">${esc(t("quota.menu.detail"))}</button>
            <button type="button" data-team-action="rename">${esc(t("quota.menu.rename"))}</button>
            <button type="button" data-team-action="log" role="switch" aria-checked="${isExcluded ? "false" : "true"}"><span>${esc(t("quota.menu.prompt_log"))}</span><span class="team-switch${isExcluded ? "" : " on"}"></span></button>
            <details class="team-operations">
              <summary>${esc(t("quota.menu.operations"))}<span aria-hidden="true">›</span></summary>
              <div>
                <button type="button" data-team-action="reset_cumulative">${esc(t("quota.reset_cumulative"))}</button>
                <button type="button" data-team-action="reset_windows">${esc(t("quota.reset_windows"))}</button>
                <button type="button" data-team-action="reset_all">${esc(t("quota.reset_all"))}</button>
              </div>
            </details>
            <button type="button" data-team-action="delete" class="team-danger"${keyCount > 0 ? ` disabled title="${esc(t("alert.cannot_delete_team", { count: keyCount }))}"` : ""}>${esc(t("quota.menu.delete"))}</button>
          </div>
        </details>
      </div>
      <div class="team-card-body">
        <div class="team-metrics">
          <div><span>${esc(t("quota.card_keys"))}</span><strong>${keyCount}</strong></div>
          <div><span>${esc(t("quota.col.tokens"))}</span><strong title="${esc(tokens.toLocaleString())}">${esc(formatNumber(tokens))}</strong></div>
          <div><span>${esc(t("quota.col.cost"))}</span><strong>$${esc(tm.total_cost || "0")}</strong></div>
        </div>
        <div class="team-config"><span class="team-label">${esc(t("quota.team_models_title"))}</span>${teamModelsControlHTML(tm)}</div>
        <div class="team-config"><span class="team-label">${esc(t("teams.col.plan"))}</span>${teamPlanControlHTML(tm)}</div>
        ${renderTeamEffectiveLimits(tm.effective_limits)}
      </div>
    </section>`;
  }

  function teamToolbarDropdown(field, label, entries) {
    const selected = quotaTeamView[field];
    const current = entries.find(([v]) => v === selected);
    const display = current ? current[1] : entries[0][1];
    return `<details class="team-toolbar-dropdown" data-team-field="${field}">
      <summary aria-label="${esc(label)}"><span>${esc(display)}</span>${teamChevron()}</summary>
      <div class="team-dropdown-options" role="group" aria-label="${esc(label)}">
        ${entries.map(([value, text]) => `<button type="button" data-team-option="${esc(value)}" aria-pressed="${value === selected}">${esc(text)}</button>`).join("")}
      </div>
    </details>`;
  }

  function teamPagerHTML(page, count) {
    if (!count) return "";
    const pages = Math.ceil(count / quotaTeamPageSize);
    const info = `<span class="team-page-count">${esc(t("quota.pager_info", { from: (page - 1) * quotaTeamPageSize + 1, to: Math.min(page * quotaTeamPageSize, count), count }))}</span>`;
    if (pages <= 1) return info;
    const btn = (value, label, extra = "") => `<button type="button" data-team-page="${value}"${extra}>${esc(label)}</button>`;
    const numbers = Array.from({ length: pages }, (_, i) => btn(i + 1, i + 1, i + 1 === page ? ' aria-current="page"' : "")).join("");
    return info + `<div class="team-page-buttons">
      ${btn(page - 1, t("quota.pager_prev"), page === 1 ? " disabled" : "")}${numbers}
      ${btn(page + 1, t("quota.pager_next"), page === pages ? " disabled" : "")}
    </div>`;
  }

  function renderQuotaOverview(data) {
    const wrap = document.getElementById("quota-overview-wrap");
    const teams = data.teams || [];
    const noTeam = data.no_team || {};
    renderTeamsSummary(teams, noTeam);

    const planEntries = [["", t("quota.filter.all_plans")], ...(window._teamPlanNames || []).map((n) => [n, n])];
    const modelEntries = [["", t("quota.filter.all_models")], ...(window._allModelNames || []).map((n) => [n, n])];
    const sortEntries = [
      ["default", t("quota.sort.default")],
      ["name", t("quota.sort.name")],
      ["keys", t("quota.sort.keys")],
      ["cost", t("quota.sort.cost")],
    ];

    const ntTokens = Number(noTeam.total_input_tokens || 0) + Number(noTeam.total_output_tokens || 0);
    wrap.innerHTML = `
      <div class="team-toolbar">
        <input type="search" id="team-search" class="search-input team-search" placeholder="${esc(t("quota.search_placeholder"))}" value="${esc(quotaTeamView.query)}" aria-label="${esc(t("quota.search_placeholder"))}">
        ${teamToolbarDropdown("plan", t("quota.filter_plan"), planEntries)}
        ${teamToolbarDropdown("model", t("quota.filter_model"), modelEntries)}
        ${teamToolbarDropdown("sort", t("quota.filter_sort"), sortEntries)}
        <span id="team-count" class="team-count" role="status"></span>
        <button type="button" class="btn-primary team-add" id="team-add">${esc(t("quota.create_team"))}</button>
      </div>
      <div class="team-grid" id="team-grid">${teams.map(teamCardHTML).join("")}</div>
      <div id="team-pagination" class="team-pagination" hidden></div>
      <section class="team-empty" id="team-empty" hidden></section>
      <section class="team-card team-card-unassigned">
        <div class="team-card-head">
          <span class="team-symbol team-symbol-muted" aria-hidden="true">∅</span>
          <div class="team-card-title"><button type="button" class="team-name" data-team-action="unassigned">${esc(t("quota.no_team_header"))}</button></div>
        </div>
        <div class="team-card-body">
          <div class="team-metrics">
            <div><span>${esc(t("quota.card_keys"))}</span><strong>${Number(noTeam.key_count || 0)}</strong></div>
            <div><span>${esc(t("quota.col.tokens"))}</span><strong title="${esc(ntTokens.toLocaleString())}">${esc(formatNumber(ntTokens))}</strong></div>
            <div><span>${esc(t("quota.col.cost"))}</span><strong>$${esc(noTeam.total_cost || "0")}</strong></div>
          </div>
          <div class="team-card-actions">
            <button class="btn-small" onclick="location.hash='#/admin/quota/unassigned'">${esc(t("quota.view_detail"))}</button>
          </div>
        </div>
      </section>`;
    bindQuotaTeamPage();
  }

  // Filter/sort/paginate by toggling card visibility — the cards Map keeps
  // DOM nodes stable so open dropdowns/checkbox state survive filtering.
  function bindQuotaTeamPage() {
    const wrap = document.getElementById("quota-overview-wrap");
    const grid = document.getElementById("team-grid");
    if (!wrap || !grid) return;
    const cards = new Map([...grid.children].map((card) => [card.dataset.team, card]));
    const paginationEl = document.getElementById("team-pagination");
    const countEl = document.getElementById("team-count");
    const emptyEl = document.getElementById("team-empty");

    const updateTeamView = () => {
      const teams = window._teams || [];
      const tps = window._teamPlanState || { default_team_plan: null };
      const query = quotaTeamView.query.trim().toLocaleLowerCase();
      const list = teams.filter((tm) => {
        if (query) {
          const alias = String(tm.team_alias || "").toLocaleLowerCase();
          const id = String(tm.team_id).toLocaleLowerCase();
          if (!alias.includes(query) && !id.includes(query)) return false;
        }
        if (quotaTeamView.plan) {
          const eff = tm.plan_explicit ? tm.plan_name : (tps.default_team_plan || "");
          if (eff !== quotaTeamView.plan) return false;
        }
        if (quotaTeamView.model) {
          const models = Array.isArray(tm.models) ? tm.models : [];
          const full = models.length === 0 || models.includes("all-team-models");
          if (!full && !models.includes(quotaTeamView.model)) return false;
        }
        return true;
      });
      if (quotaTeamView.sort === "name") {
        list.sort((a, b) => teamNameOrder.compare(teamDisplayName(a), teamDisplayName(b)));
      } else if (quotaTeamView.sort === "keys") {
        list.sort((a, b) => (b.key_count || 0) - (a.key_count || 0));
      } else if (quotaTeamView.sort === "cost") {
        list.sort((a, b) => (Number(b.total_cost) || 0) - (Number(a.total_cost) || 0));
      }
      const pages = Math.max(1, Math.ceil(list.length / quotaTeamPageSize));
      quotaTeamView.page = Math.min(quotaTeamView.page, pages);
      const pageItems = list.slice((quotaTeamView.page - 1) * quotaTeamPageSize, quotaTeamView.page * quotaTeamPageSize);
      const visible = new Set(pageItems.map((tm) => tm.team_id));
      cards.forEach((card, id) => { card.hidden = !visible.has(id); });
      pageItems.forEach((tm) => grid.appendChild(cards.get(tm.team_id)));
      countEl.textContent = (query || quotaTeamView.plan || quotaTeamView.model)
        ? t("quota.count_shown", { shown: list.length, total: teams.length })
        : "";
      const empty = list.length === 0;
      emptyEl.hidden = !empty;
      if (empty) emptyEl.innerHTML = `<p>${esc(teams.length ? t("quota.empty_filtered") : t("quota.empty_teams"))}</p>`;
      paginationEl.hidden = empty;
      paginationEl.innerHTML = empty ? "" : teamPagerHTML(quotaTeamView.page, list.length);
    };

    document.getElementById("team-search").addEventListener("input", (e) => {
      quotaTeamView.query = e.target.value;
      quotaTeamView.page = 1;
      updateTeamView();
    });
    wrap.querySelectorAll(".team-toolbar-dropdown").forEach((dropdown) => {
      const trigger = dropdown.querySelector("summary");
      const options = dropdown.querySelectorAll("[data-team-option]");
      options.forEach((option) => option.addEventListener("click", () => {
        quotaTeamView[dropdown.dataset.teamField] = option.dataset.teamOption;
        quotaTeamView.page = 1;
        trigger.firstElementChild.textContent = option.textContent;
        options.forEach((item) => item.setAttribute("aria-pressed", String(item === option)));
        dropdown.open = false;
        trigger.focus();
        updateTeamView();
      }));
    });
    paginationEl.addEventListener("click", (e) => {
      const button = e.target.closest("[data-team-page]");
      if (!button || button.disabled || button.hasAttribute("aria-current")) return;
      quotaTeamView.page = Number(button.dataset.teamPage);
      updateTeamView();
      paginationEl.querySelector('[aria-current="page"]')?.focus({ preventScroll: true });
      grid.scrollIntoView({ block: "start" });
    });
    document.getElementById("team-add").addEventListener("click", () => showCreateTeamModal());

    bindTeamModelControls(updateTeamView);
    bindTeamPlanControls();
    updateTeamView();
  }

  // Inline allowed-models editing: checkbox change → styled confirm →
  // PUT /admin/teams/{id} {models} (partial update, alias untouched via
  // COALESCE). On cancel/failure the control rolls back to server truth.
  function bindTeamModelControls(updateTeamView) {
    document.querySelectorAll(".team-model-select").forEach((control) => {
      const teamId = control.dataset.team;
      const allCb = control.querySelector('input[value="all-team-models"]');
      const modelCbs = [...control.querySelectorAll('input[type="checkbox"]:not([value="all-team-models"])')];
      if (allCb.checked) modelCbs.forEach((cb) => (cb.disabled = true));
      control.addEventListener("change", async () => {
        const team = (window._teams || []).find((x) => x.team_id === teamId);
        const selected = modelCbs.filter((cb) => cb.checked).map((cb) => cb.value);
        // Full access (all-models checked or nothing checked) submits []
        // per litellm semantic — an empty selection is NOT "no models".
        const newValue = (allCb.checked || selected.length === 0) ? [] : selected;
        modelCbs.forEach((cb) => (cb.disabled = allCb.checked));
        const label = control.querySelector("summary > span");
        const preview = (allCb.checked || selected.length === 0) ? t("quota.team_models_all") : selected.join(", ");
        label.textContent = preview;
        label.title = preview;
        const ok = await uiConfirm(
          t("quota.confirm.change_models", { team: team ? teamDisplayName(team) : teamId }),
          { title: t("quota.team_models_title"), confirmLabel: t("action.save") }
        );
        if (!ok) { restoreTeamModelChecks(control, team ? team.models : []); return; }
        try {
          await api("/admin/teams/" + encodeURIComponent(teamId), {
            method: "PUT",
            body: JSON.stringify({ models: newValue }),
            skipConfirm: true,
          });
          // Models-only PUT changes no server-side aggregates; patch the
          // cache in place so the model filter stays truthful without a
          // full refetch.
          if (team) team.models = newValue;
          if (quotaTeamView.model) updateTeamView();
        } catch (err) {
          alert(t("common.error_prefix", { message: err.message }));
          restoreTeamModelChecks(control, team ? team.models : []);
        }
      });
    });
  }

  // Inline plan editing: radio change → styled confirm → POST/DELETE
  // /admin/team-assignments (window._changeTeamPlan reloads the overview —
  // effective limits come from the server and can't be patched locally).
  function bindTeamPlanControls() {
    document.querySelectorAll(".team-plan-dropdown").forEach((control) => {
      const teamId = control.dataset.team;
      const radios = [...control.querySelectorAll('input[type="radio"]')];
      const label = control.querySelector("summary > span");
      let lastChecked = radios.find((r) => r.checked);
      const revert = () => {
        if (lastChecked) lastChecked.checked = true;
        const text = lastChecked && lastChecked.value ? lastChecked.value : teamDefaultPlanLabel();
        label.textContent = text;
        label.title = text;
      };
      radios.forEach((radio) => radio.addEventListener("change", async () => {
        if (!radio.checked) return;
        const team = (window._teams || []).find((x) => x.team_id === teamId);
        const planDisp = radio.value || teamDefaultPlanLabel();
        const ok = await uiConfirm(
          t("quota.confirm.change_plan", { team: team ? teamDisplayName(team) : teamId, plan: planDisp }),
          { title: t("teams.col.plan"), confirmLabel: t("action.save") }
        );
        if (!ok) { revert(); return; }
        const success = await window._changeTeamPlan(teamId, radio.value);
        if (success) lastChecked = radio;
        else revert();
      }));
    });
  }

  // Registered ONCE at load: #quota-overview-wrap persists across renders —
  // a per-render listener would stack and fire duplicate confirms. Covers
  // team cards (menu items, name link) and the unassigned card.
  document.getElementById("quota-overview-wrap").addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-team-action]");
    if (!btn) return;
    const action = btn.dataset.teamAction;
    if (action === "unassigned") { location.hash = "#/admin/quota/unassigned"; return; }
    const card = btn.closest("[data-team]");
    if (!card) return;
    const teamId = card.dataset.team;
    const team = (window._teams || []).find((x) => x.team_id === teamId);
    const displayName = team ? teamDisplayName(team) : teamId;
    const menu = btn.closest(".team-menu");
    if (menu) menu.open = false;

    if (action === "detail") {
      location.hash = "#/admin/quota/team/" + encodeURIComponent(teamId);
      return;
    }
    if (action === "rename") { window._renameTeam(teamId); return; }
    if (action === "log") {
      const isExcluded = (window._promptLogExcludedTeams || []).includes(teamId);
      const stateKey = isExcluded ? "quota.confirm.toggle_log_on" : "quota.confirm.toggle_log_off";
      const ok = await uiConfirm(
        t("quota.confirm.toggle_log", { state: t(stateKey), team: displayName }),
        { confirmLabel: t(stateKey) }
      );
      if (!ok) return;
      try {
        await api("/admin/prompt-log/team", {
          method: "POST",
          body: JSON.stringify({ team_id: teamId, excluded: !isExcluded }),
          skipConfirm: true,
        });
        loadQuotaOverview();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
      return;
    }
    if (action === "reset_cumulative" || action === "reset_windows" || action === "reset_all") {
      const scope = action.replace("reset_", "");
      const ok = await uiConfirm(t("quota.confirm_reset_team_" + scope), { danger: scope === "all" });
      if (!ok) return;
      const suffix = scope === "all" ? "" : "/" + scope;
      try {
        await api(`/admin/quota/reset/team/${encodeURIComponent(teamId)}${suffix}`, { method: "POST", skipConfirm: true });
        loadQuotaOverview();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
      return;
    }
    if (action === "delete") {
      const keyCount = Number((team && team.key_count) || 0);
      if (keyCount > 0) { alert(t("alert.cannot_delete_team", { count: keyCount })); return; }
      const ok = await uiConfirm(
        t("quota.confirm.delete_team", { team: displayName }),
        { danger: true, confirmLabel: t("action.delete") }
      );
      if (!ok) return;
      try {
        await api("/admin/teams/" + encodeURIComponent(teamId), { method: "DELETE", skipConfirm: true });
        loadQuotaOverview();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
      return;
    }
  });

  // Close any open card menu / dropdown when clicking elsewhere or pressing
  // Escape (details popups are pure CSS; registered once at load).
  document.addEventListener("click", (e) => {
    document.querySelectorAll(".team-menu[open], .team-toolbar-dropdown[open], .team-model-select[open], .team-plan-dropdown[open]").forEach((d) => {
      if (!d.contains(e.target)) d.open = false;
    });
  });
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    document.querySelectorAll(".team-menu[open], .team-toolbar-dropdown[open], .team-model-select[open], .team-plan-dropdown[open]").forEach((d) => {
      d.open = false;
      const s = d.querySelector("summary");
      if (s) s.focus();
    });
  });

  async function renderQuotaTeamDetail(teamId) {
    await _renderQuotaKeysView({ teamId, titleSuffix: t("quota.teams_header") });
  }

  // Totals strip above the quota overview — team-stat-card shape (icon chip
  // + main value + breakdown foot). Lifetime口径, fleet-wide: the value sums
  // include the no-team rollup (most keys are unassigned; a "总量" card that
  // silently skips them would read 0 on a busy fleet). The feet then break
  // out the unassigned share.
  function renderTeamsSummary(teams, noTeam) {
    const wrap = document.getElementById("teams-summary-wrap");
    if (!wrap) return;
    const fmtCompact = (v) =>
      v >= 1e9 ? (v / 1e9).toFixed(1) + "B" : v >= 1e6 ? (v / 1e6).toFixed(1) + "M" : v >= 1e3 ? (v / 1e3).toFixed(1) + "K" : String(v);
    let keyCount = 0, inTok = 0, outTok = 0, cost = 0;
    teams.forEach((tm) => {
      keyCount += Number(tm.key_count || 0);
      inTok += Number(tm.total_input_tokens || 0);
      outTok += Number(tm.total_output_tokens || 0);
      cost += Number(tm.total_cost || 0);
    });
    const unassignedKeys = Number(noTeam.key_count || 0);
    const unassignedCost = Number(noTeam.total_cost || 0);
    inTok += Number(noTeam.total_input_tokens || 0);
    outTok += Number(noTeam.total_output_tokens || 0);
    cost += unassignedCost;
    const icons = {
      count: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M17 21v-2a4 4 0 0 0-4-4H5a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M23 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75"/></svg>',
      spend: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M20 12a8 8 0 1 1-16 0 8 8 0 0 1 16 0Z"/><path d="M8.5 6.5 12 12l3.5-5.5"/><path d="M8.5 12h7M8.5 15h7M12 12v6"/></svg>',
      tokens: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="6" rx="8" ry="3"/><path d="M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6"/><path d="M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3"/></svg>',
    };
    const cards = [
      {
        key: "count", value: String(teams.length),
        foot: t("teams.summary.count_foot", { keys: formatNumber(keyCount), unassigned: formatNumber(unassignedKeys) }),
      },
      {
        key: "spend", value: "¥" + (cost >= 1e4 ? fmtCompact(cost) : cost.toLocaleString(undefined, { maximumFractionDigits: 2 })),
        title: "¥" + cost.toLocaleString(undefined, { maximumFractionDigits: 2 }),
        foot: t("teams.summary.spend_foot", { cost: unassignedCost.toLocaleString(undefined, { maximumFractionDigits: 2 }) }),
      },
      {
        key: "tokens", value: fmtCompact(inTok + outTok), title: (inTok + outTok).toLocaleString(),
        foot: t("teams.summary.tokens_foot", { input: fmtCompact(inTok), output: fmtCompact(outTok) }),
      },
    ];
    wrap.innerHTML = cards.map((c) => `
      <article class="team-stat-card">
        <div class="team-stat-head"><span>${esc(t("teams.summary." + c.key))}</span><span class="team-stat-icon" aria-hidden="true">${icons[c.key]}</span></div>
        <div class="team-stat-value"><strong title="${esc(c.title || c.value)}">${esc(c.value)}</strong></div>
        <div class="team-stat-foot">${esc(c.foot)}</div>
      </article>`).join("");
  }

  async function renderQuotaUnassigned() {
    await _renderQuotaKeysView({ teamId: null, titleSuffix: t("quota.no_team_header") });
  }

  // Warm the overview caches (teams list, no-team rollup, plan state) for
  // deep links that land on a detail view before the overview ever loaded.
  async function warmQuotaCaches() {
    try {
      const data = await api("/admin/quota/overview");
      window._teams = data.teams || [];
      window._noTeamRollup = data.no_team || {};
      const assignments = {};
      (data.teams || []).forEach((tm) => {
        if (tm.plan_explicit && tm.plan_name) assignments[tm.team_id] = tm.plan_name;
      });
      window._teamPlanState = { default_team_plan: data.default_team_plan || null, assignments };
      return data;
    } catch { return null; }
  }

  async function _renderQuotaKeysView({ teamId, titleSuffix }) {
    const wrap = document.getElementById("quota-overview-wrap");
    if (!wrap) return;
    quotaKeysPage = 1;
    quotaKeysSearch = "";

    const needFetch = teamId
      ? !(window._teams || []).some((x) => x.team_id === teamId)
      : !window._noTeamRollup || Object.keys(window._noTeamRollup).length === 0;
    if (needFetch) await warmQuotaCaches();
    const src = teamId
      ? (window._teams || []).find((x) => x.team_id === teamId) || null
      : window._noTeamRollup || null;

    const headingHtml = (() => {
      if (!teamId) {
        return `<div class="team-detail-heading"><div><h1>${esc(titleSuffix)}</h1></div></div>`;
      }
      const name = src ? (src.team_alias || src.team_id) : teamId;
      const tps = window._teamPlanState || { default_team_plan: null };
      const planDisp = src ? (src.plan_explicit ? src.plan_name : (tps.default_team_plan || t("quota.team_plan_default"))) : "";
      const models = src ? (Array.isArray(src.models) ? src.models : []) : [];
      const isFull = models.length === 0 || models.includes("all-team-models");
      const modelsDisp = isFull ? t("quota.team_models_all") : models.join(", ");
      const sub = src ? `${esc(t("teams.col.plan"))}: ${esc(planDisp)} · ${esc(t("quota.team_models_title"))}: ${esc(modelsDisp)}` : "";
      return `<div class="team-detail-heading">
        <span class="team-symbol" aria-hidden="true">${esc(teamInitial(name))}</span>
        <div><h1>${esc(name)}</h1>${sub ? `<p>${sub}</p>` : ""}</div>
      </div>`;
    })();

    const metricsHtml = src ? `
      <div class="team-metrics team-detail-metrics">
        <div><span>${esc(t("quota.card_keys"))}</span><strong>${Number(src.key_count || 0)}</strong></div>
        <div><span>${esc(t("quota.col.tokens"))}</span><strong>${esc(formatNumber(Number(src.total_input_tokens || 0) + Number(src.total_output_tokens || 0)))}</strong></div>
        <div><span>${esc(t("quota.col.cost"))}</span><strong>$${esc(src.total_cost || "0")}</strong></div>
      </div>` : "";

    wrap.innerHTML = `
      <a href="#/admin/quota" class="team-back">${esc(t("quota.back_to_overview"))}</a>
      ${headingHtml}
      ${metricsHtml}
      <div class="keys-toolbar">
        <input type="text" id="quota-keys-search" placeholder="${esc(t("keys.search_placeholder"))}" class="search-input">
        <select id="quota-keys-sort" class="search-input" style="max-width:160px">
          <option value="cost">${t("quota.sort.cost")}</option>
          <option value="tokens">${t("quota.sort.tokens")}</option>
          <option value="alias">${t("quota.sort.alias")}</option>
        </select>
        ${teamId ? `<select class="search-input" style="max-width:140px" id="quota-team-action-top" onchange="window._quotaTeamAction('${esc(teamId)}', this.value); this.value=''">
          <option value="">${esc(t("quota.actions_label"))}</option>
          <option value="cumulative">${esc(t("quota.reset_cumulative"))}</option>
          <option value="windows">${esc(t("quota.reset_windows"))}</option>
          <option value="all">${esc(t("quota.reset_all"))}</option>
        </select>` : ""}
      </div>
      <div id="quota-keys-table-wrap"></div>
      <div id="quota-keys-pagination" class="pagination"></div>
    `;

    document.getElementById("quota-keys-search").addEventListener("input", (e) => {
      clearTimeout(quotaKeysSearchTimer);
      quotaKeysSearchTimer = setTimeout(() => {
        quotaKeysSearch = e.target.value.trim();
        quotaKeysPage = 1;
        _loadQuotaKeys(teamId);
      }, 300);
    });
    document.getElementById("quota-keys-sort").value = quotaKeysSort;
    document.getElementById("quota-keys-sort").addEventListener("change", (e) => {
      quotaKeysSort = e.target.value;
      quotaKeysPage = 1;
      _loadQuotaKeys(teamId);
    });

    await _loadQuotaKeys(teamId);
  }

  async function _loadQuotaKeys(teamId) {
    const wrap = document.getElementById("quota-keys-table-wrap");
    if (!wrap) return;
    wrap.innerHTML = '<p class="loading">' + t("common.loading") + '</p>';
    let url = teamId
      ? `/admin/quota/team/${encodeURIComponent(teamId)}?page=${quotaKeysPage}&per_page=50&sort=${encodeURIComponent(quotaKeysSort)}`
      : `/admin/quota/unassigned?page=${quotaKeysPage}&per_page=50&sort=${encodeURIComponent(quotaKeysSort)}`;
    if (quotaKeysSearch) url += `&search=${encodeURIComponent(quotaKeysSearch)}`;
    try {
      const data = await api(url);
      _renderQuotaKeysTable(data, teamId);
      _renderQuotaKeysPagination(data);
    } catch (err) {
      wrap.innerHTML = `<p class="error-msg">${t("common.failed_to_load", { what: t("quota.title"), message: esc(err.message) })}</p>`;
    }
  }

  function _renderQuotaKeysTable(data, teamId) {
    const wrap = document.getElementById("quota-keys-table-wrap");
    const keys = data.keys || [];
    if (keys.length === 0) {
      wrap.innerHTML = "<p>" + (teamId ? t("quota.empty") : t("quota.empty_no_team")) + "</p>";
      return;
    }
    wrap.innerHTML = `<table>
      <tr>
        <th>${t("quota.col.alias")}</th>
        <th>${t("quota.col.plan")}</th>
        <th class="num">${t("quota.col.concurrency")}</th>
        <th class="num">${t("quota.col.tokens")}</th>
        <th class="num">${t("quota.col.cost")}</th>
        <th>${t("quota.col.actions")}</th>
      </tr>
      ${keys.map((k) => {
        const tokens = Number(k.total_input_tokens || 0) + Number(k.total_output_tokens || 0);
        const removeBtn = teamId
          ? `<button class="btn-small btn-secondary" onclick="window._removeKeyFromTeam('${esc(k.token)}', this)">${t("quota.remove_from_team")}</button>`
          : "";
        return `<tr class="quota-key-row" data-token="${esc(k.token)}">
          <td>
            <strong>${esc(k.key_alias || k.key_name || k.token_prefix)}</strong>
            ${k.user_id ? `<br><span class="muted">${esc(k.user_id)}</span>` : ""}
            ${k.blocked ? `<br><span class="badge-danger">blocked</span>` : ""}
          </td>
          <td>${renderKeyPlanCell(k)}</td>
          <td class="num">${k.concurrency || 0}</td>
          <td class="num">${formatNumber(tokens)}</td>
          <td class="num">$${esc(k.total_cost || "0")}</td>
          <td>
            <button class="btn-small" onclick="window._quotaToggleWindows('${esc(k.token)}', this)">${t("quota.expand_windows")}</button>
            ${removeBtn}
            <select class="search-input" style="max-width:120px" onchange="window._quotaKeyAction('${esc(k.token)}', this.value); this.value=''">
              <option value="">${esc(t("quota.actions_label"))}</option>
              <option value="cumulative">${esc(t("quota.reset_cumulative"))}</option>
              <option value="windows">${esc(t("quota.reset_windows"))}</option>
              <option value="all">${esc(t("quota.reset_all"))}</option>
            </select>
          </td>
        </tr>
        <tr class="quota-windows-row" id="quota-windows-${esc(k.token)}" style="display:none">
          <td colspan="6"><div class="quota-windows-content"><span class="loading">${esc(t("common.loading"))}</span></div></td>
        </tr>`;
      }).join("")}
    </table>`;
  }

  function _renderQuotaKeysPagination(data) {
    const el = document.getElementById("quota-keys-pagination");
    if (!el) return;
    const pages = Math.ceil((data.total || 0) / (data.per_page || 50));
    if (pages <= 1) { el.innerHTML = ""; return; }
    el.innerHTML = `
      <button ${data.page <= 1 ? "disabled" : ""} onclick="window._quotaKeysPrev()">&lt;</button>
      <span>${t("common.page_of", { page: data.page, total: pages, count: data.total, unit: t("keys.title") })}</span>
      <button ${data.page >= pages ? "disabled" : ""} onclick="window._quotaKeysNext()">&gt;</button>
    `;
  }

  window._quotaKeysPrev = () => { quotaKeysPage = Math.max(1, quotaKeysPage - 1); _loadQuotaKeys(_currentQuotaTeamId()); };
  window._quotaKeysNext = () => { quotaKeysPage += 1; _loadQuotaKeys(_currentQuotaTeamId()); };
  function _currentQuotaTeamId() {
    const hash = location.hash || "";
    const m = hash.match(/\/admin\/quota\/team\/([^/?#]+)/);
    return m ? decodeURIComponent(m[1]) : null;
  }

  window._quotaToggleWindows = async (token, btn) => {
    const row = document.getElementById("quota-windows-" + token);
    if (!row) return;
    const showing = row.style.display !== "none";
    if (showing) {
      row.style.display = "none";
      btn.textContent = t("quota.expand_windows");
      return;
    }
    row.style.display = "";
    btn.textContent = t("quota.collapse_windows");
    const content = row.querySelector(".quota-windows-content");
    content.innerHTML = '<span class="loading">' + t("common.loading") + '</span>';
    try {
      const data = await api(`/admin/quota/key/${encodeURIComponent(token)}/windows`);
      content.innerHTML = _renderWindowsBlock(data);
    } catch (err) {
      content.innerHTML = `<span class="error-msg">${esc(err.message)}</span>`;
    }
  };

  // Reuse the user-side multi-dim window card layout.
  function _renderWindowsBlock(data) {
    const windows = data.windows || [];
    if (windows.length === 0) return '<p class="muted">' + t("req.no_active_windows") + '</p>';
    return windows.map((w) => {
      const isRpm = w.window_secs === 60;
      const label = isRpm ? "RPM (60s)" : t("plan.window_limit_label", { duration: formatDuration(w.window_secs) });
      const remaining = w.remaining_secs || 0;
      const dims = w.dims || {};
      const dimKeys = ["counts", "tokens", "costs"].filter((k) => dims[k]);
      const dimHtml = dimKeys.map((k) => {
        const d = dims[k];
        let cur, limit, display;
        if (k === "costs") {
          cur = Number(d.current_micros || 0);
          limit = Number(d.limit_micros || 0);
          display = "¥" + (d.current || "0") + " / " + (limit > 0 ? "¥" + (d.limit || "0") : t("common.unlimited"));
        } else {
          cur = Number(d.current || 0);
          limit = Number(d.limit || 0);
          display = formatNumber(cur) + " / " + (limit > 0 ? formatNumber(limit) : t("common.unlimited"));
        }
        const pct = limit > 0 ? Math.min(100, (cur / limit) * 100) : 0;
        const cls = pct >= 90 ? "danger" : pct >= 70 ? "warn" : "";
        return `
          <div class="dim-row">
            <span class="dim-label">${esc(t("plan.dim." + k))}</span>
            <div class="progress-bar"><div class="progress-fill ${cls}" style="width:${pct}%"></div></div>
            <span class="dim-value">${esc(display)}</span>
          </div>`;
      }).join("");
      return `<div class="usage-limit-card usage-limit-wide">
        <div class="usage-limit-title">${esc(label)}</div>
        ${dimHtml}
        <div class="usage-limit-reset">${t("req.resets_in", { time: formatCountdown(remaining) })}</div>
      </div>`;
    }).join("");
  }

  window._quotaKeyAction = async (token, scope) => {
    if (!scope) return;
    const suffix = scope === "all" ? "" : `/${scope}`;
    try {
      await api(`/admin/quota/reset/key/${encodeURIComponent(token)}${suffix}`, { method: "POST" });
      const tid = _currentQuotaTeamId();
      _loadQuotaKeys(tid);
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message }));
    }
  };

  // Remove a key from its team by PUTting team_id="" (backend translates
  // empty string to NULL). Only shown on team detail pages (teamId set).
  window._removeKeyFromTeam = async (token, btn) => {
    btn.disabled = true;
    try {
      await api(`/admin/keys/${encodeURIComponent(token)}`, {
        method: "PUT",
        body: JSON.stringify({ team_id: "" }),
      });
      const tid = _currentQuotaTeamId();
      _loadQuotaKeys(tid);
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message }));
    } finally {
      btn.disabled = false;
    }
  };

  window._quotaTeamAction = async (teamId, scope) => {
    if (!scope) return;
    // Same styled-confirm contract as the card "..." menu — the native
    // confirm() inside api() would double-prompt.
    const ok = await uiConfirm(t("quota.confirm_reset_team_" + scope), { danger: scope === "all" });
    if (!ok) return;
    const suffix = scope === "all" ? "" : `/${scope}`;
    try {
      await api(`/admin/quota/reset/team/${encodeURIComponent(teamId)}${suffix}`, { method: "POST", skipConfirm: true });
      // Refresh either detail page (if on team detail) or overview (if on overview).
      if (location.hash.includes("/admin/quota/team/")) {
        _loadQuotaKeys(teamId);
      } else {
        loadQuotaOverview();
      }
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message }));
    }
  };

  // ── Admin: Team helpers (cards live in quota overview) ──
  window.showCreateTeamModal = function(prefill) {
    const p = prefill || {};
    // Explicit plan state cached from last quota_overview load.
    const tps = window._teamPlanState || { default_team_plan: null, assignments: {} };
    const currentExplicit = p.team_id ? (tps.assignments[p.team_id] || "") : "";
    showModal(`
      <h3>${p.team_id ? t("form.team.title_edit") : t("form.team.title_create")}</h3>
      <div class="form-grid">
        <div class="form-card">
          <div class="form-card-title">${t("team_card.basic")}</div>
          <div class="form-card-grid">
            <div class="form-group field-full"><label>${t("form.team.id")} ${tip(t("tip.team.id"))}</label><input id="m-team-id" value="${esc(p.team_id || "")}" ${p.team_id ? "readonly" : ""} required></div>
            <div class="form-group"><label>${t("form.team.alias")} ${tip(t("tip.team.alias"))}</label><input id="m-team-alias" value="${esc(p.team_alias || "")}"></div>
            <div class="form-group"><label>${t("teams.col.plan")} ${tip(t("tip.team.plan"))}</label>
              <select id="m-team-plan">
                <option value="">${esc(t("teams.plan_use_default"))}${tps.default_team_plan ? " (" + tps.default_team_plan + ")" : ""}</option>
              </select>
            </div>
            <div class="form-group field-full"><label>${t("form.team.models")} ${tip(t("tip.team.models"))}</label><div class="model-check-combo" id="m-team-models-combo"></div></div>
          </div>
        </div>
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" onclick="hideModal()">${t("action.cancel")}</button>
        <button class="btn-primary" id="m-team-submit">${p.team_id ? t("action.update") : t("action.create")}</button>
      </div>
    `, { xwide: true });
    getModelNames().then((names) => {
      const container = document.getElementById("m-team-models-combo");
      if (container) initModelCombo(container, p.models || [], names, true);
    });
    getTeamPlanNames().then((names) => {
      const sel = document.getElementById("m-team-plan");
      if (!sel) return;
      names.forEach((n) => {
        const o = document.createElement("option");
        o.value = n;
        o.textContent = n;
        if (n === currentExplicit) o.selected = true;
        sel.appendChild(o);
      });
    });
    document.getElementById("m-team-submit").addEventListener("click", async () => {
      try {
        const modelsVal = getComboModels("m-team-models-combo");
        const body = {
          team_id: document.getElementById("m-team-id").value.trim(),
          team_alias: document.getElementById("m-team-alias").value.trim() || null,
          // Team full-access submits `[]` (empty array) per litellm semantic.
          // Legacy rows with ["all-team-models"] still render as full-access
          // via teamModelsControlHTML — no migration needed.
          models: modelsVal || [],
        };
        const selectedPlan = document.getElementById("m-team-plan").value;
        if (p.team_id) {
          // The modal is itself the explicit intent — skip the native
          // confirm() that api() would show on writes.
          await api("/admin/teams/" + encodeURIComponent(p.team_id), {
            method: "PUT",
            body: JSON.stringify({
              team_alias: body.team_alias,
              models: body.models,
            }),
            skipConfirm: true,
          });
          // Follow-up team-assignment calls are part of the same user-initiated
          // save — skipConfirm avoids re-prompting (PUT above already confirmed).
          if (selectedPlan && selectedPlan !== currentExplicit) {
            await api("/admin/team-assignments", {
              method: "POST",
              body: JSON.stringify({ team_id: p.team_id, plan_name: selectedPlan }),
              skipConfirm: true,
            });
          } else if (!selectedPlan && currentExplicit) {
            await api("/admin/team-assignments/" + encodeURIComponent(p.team_id), {
              method: "DELETE",
              skipConfirm: true,
            });
          }
        } else {
          await api("/admin/teams", { method: "POST", body: JSON.stringify(body), skipConfirm: true });
          if (selectedPlan) {
            await api("/admin/team-assignments", {
              method: "POST",
              body: JSON.stringify({ team_id: body.team_id, plan_name: selectedPlan }),
              skipConfirm: true,
            });
          }
        }
        hideModal();
        loadQuotaOverview();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    });
  };

  // Plan radio change (card inline control): POST or DELETE the
  // team-assignment. value="" means "use default_team_plan" (delete
  // explicit assignment). Confirm + skipConfirm — the styled confirm already
  // ran in the caller (bindTeamPlanControls).
  window._changeTeamPlan = async (teamId, value) => {
    try {
      if (value) {
        await api("/admin/team-assignments", {
          method: "POST",
          body: JSON.stringify({ team_id: teamId, plan_name: value }),
          skipConfirm: true,
        });
      } else {
        await api("/admin/team-assignments/" + encodeURIComponent(teamId), {
          method: "DELETE",
          skipConfirm: true,
        });
      }
      // Effective limits are server-computed — reload to refresh them.
      loadQuotaOverview();
      return true;
    } catch (err) {
      alert(t("common.error_prefix", { message: err.message }));
      return false;
    }
  };

  // Rename modal ("..." menu → Rename). PUT is a partial update — alias only,
  // models untouched via COALESCE.
  window._renameTeam = (teamId) => {
    const team = (window._teams || []).find((x) => x.team_id === teamId);
    if (!team) return;
    showModal(`
      <h3>${esc(t("quota.rename.title"))}</h3>
      <div class="form-group">
        <label>${esc(t("quota.rename.label"))}</label>
        <input id="m-rename-alias" value="${esc(team.team_alias || "")}" maxlength="80">
      </div>
      <div class="modal-actions">
        <button class="btn-secondary btn-inline" id="m-rename-cancel">${esc(t("action.cancel"))}</button>
        <button class="btn-primary" id="m-rename-submit">${esc(t("action.save"))}</button>
      </div>
    `);
    const input = document.getElementById("m-rename-alias");
    input.focus();
    input.select();
    document.getElementById("m-rename-cancel").addEventListener("click", hideModal);
    const submit = async () => {
      try {
        await api("/admin/teams/" + encodeURIComponent(teamId), {
          method: "PUT",
          body: JSON.stringify({ team_alias: input.value.trim() || null }),
          skipConfirm: true,
        });
        hideModal();
        loadQuotaOverview();
      } catch (err) { alert(t("common.error_prefix", { message: err.message })); }
    };
    document.getElementById("m-rename-submit").addEventListener("click", submit);
    input.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); submit(); } });
  };

  // ── Admin: Logs ──────────────────────────────────────
  let logsPage = 1;
  let logsFilters = {};
  let logsFiltersSetup = false;
  // Time window for the logs query: "1h" / "6h" / "24h" (default) / "3d" / "7d" / "30d" / "all".
  // Keeps the backend filters bounded to an indexed created_at range
  // instead of scanning the whole log table.
  let logsRange = "24h";
  // AbortController for the in-flight logs request (Cancel button).
  let logsAbort = null;
  // Monotonic token used by loadLogs to drop stale responses. Each call
  // bumps the token; when the awaited fetch returns, if its captured token
  // no longer equals the live one, the response is discarded — so a slow
  // earlier request can't overwrite a newer one's render. Without this,
  // a slow "page 1" response could land after a pagination click and clobber
  // the table, or a hashchange re-entering admin-logs could race an in-flight
  // Apply.
  let logsLoadToken = 0;
  let logsKeySuggestTimer = null;
  let logsKeySuggestToken = 0;

  function hideLogsKeySuggestions() {
    const box = document.getElementById("logs-key-suggestions");
    if (box) {
      box.classList.add("hidden");
      box.innerHTML = "";
    }
  }

  async function fetchLogsKeySuggestions(term) {
    const box = document.getElementById("logs-key-suggestions");
    if (!box) return;
    const myToken = ++logsKeySuggestToken;
    try {
      const data = await api(`/admin/keys?search=${encodeURIComponent(term)}&per_page=10`);
      if (myToken !== logsKeySuggestToken) return;
      const keys = (data && Array.isArray(data.keys)) ? data.keys : [];
      if (keys.length === 0) {
        hideLogsKeySuggestions();
        return;
      }
      box.innerHTML = keys.map((k) => {
        const label = k.key_alias || k.key_name || k.token_prefix || "";
        const prefix = k.token_prefix || "";
        return `<button type="button" class="logs-key-suggestion-item" data-token-hash="${esc(k.token_hash || "")}" data-label="${esc(label)}">` +
          `<span class="logs-key-suggestion-alias">${esc(label)}</span>` +
          `<span class="logs-key-suggestion-prefix">${esc(prefix)}</span>` +
        `</button>`;
      }).join("");
      box.classList.remove("hidden");
    } catch (_) {
      if (myToken === logsKeySuggestToken) hideLogsKeySuggestions();
    }
  }

  function setupLogsFilters() {
    if (logsFiltersSetup) return;
    logsFiltersSetup = true;
    const table = document.getElementById("logs-table");
    if (!table) return;
    // Event delegation on the static table — filter inputs are in <thead>.
    // Typing only updates state; the query fires on Apply / Enter, not on
    // every keystroke (each keystroke is a full server round-trip).
    // For key_alias, typing also queries active keys as suggestions so selecting
    // a specific key filters by indexed key_hash (fast, exact-key semantics)
    // while plain Enter keeps strict historical log-row key_alias matching.
    table.addEventListener("input", (e) => {
      if (!e.target.classList.contains("col-filter")) return;
      const col = e.target.dataset.col;
      const val = e.target.value.trim();
      if (col === "key_alias") {
        delete logsFilters.key_hash;
        if (e.target.classList) e.target.classList.remove("key-hash-pinned");
        clearTimeout(logsKeySuggestTimer);
        if (val.length >= 2) {
          logsKeySuggestTimer = setTimeout(() => fetchLogsKeySuggestions(val), 250);
        } else {
          logsKeySuggestToken++;
          hideLogsKeySuggestions();
        }
      }
      if (val) { logsFilters[col] = val; } else { delete logsFilters[col]; }
    });
    table.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        hideLogsKeySuggestions();
        return;
      }
      if (e.key === "Enter" && e.target.classList.contains("col-filter")) {
        e.preventDefault();
        hideLogsKeySuggestions();
        logsPage = 1;
        loadLogs();
      }
    });
    const sugBox = document.getElementById("logs-key-suggestions");
    if (sugBox) {
      sugBox.addEventListener("click", (e) => {
        const item = e.target && e.target.closest
          ? e.target.closest(".logs-key-suggestion-item")
          : e.target;
        if (!item || !item.dataset || !item.dataset.tokenHash) return;
        const hash = item.dataset.tokenHash;
        const label = item.dataset.label || "";
        delete logsFilters.key_alias;
        logsFilters.key_hash = hash;
        const inp = document.getElementById("logs-filter-key-alias");
        if (inp) {
          inp.value = label;
          if (inp.classList) inp.classList.add("key-hash-pinned");
        }
        hideLogsKeySuggestions();
        logsPage = 1;
        loadLogs();
      });
    }
    const applyBtn = document.getElementById("btn-apply-logs-filters");
    if (applyBtn) {
      applyBtn.addEventListener("click", () => {
        hideLogsKeySuggestions();
        logsPage = 1;
        loadLogs();
      });
    }
    const rangeSelect = document.getElementById("logs-range");
    if (rangeSelect) {
      rangeSelect.value = logsRange;
      rangeSelect.addEventListener("change", () => {
        logsRange = rangeSelect.value;
        logsPage = 1;
        loadLogs();
      });
    }
    const cancelBtn = document.getElementById("btn-logs-cancel");
    if (cancelBtn) {
      cancelBtn.addEventListener("click", () => {
        if (logsAbort) logsAbort.abort();
      });
    }
    const resetBtn = document.getElementById("btn-reset-logs-filters");
    if (resetBtn) {
      resetBtn.addEventListener("click", () => {
        logsFilters = {};
        logsPage = 1;
        logsRange = "24h";
        if (rangeSelect) rangeSelect.value = logsRange;
        clearTimeout(logsKeySuggestTimer);
        logsKeySuggestToken++;
        hideLogsKeySuggestions();
        // Clear all filter input values.
        table.querySelectorAll(".col-filter").forEach((inp) => {
          inp.value = "";
          if (inp.classList) inp.classList.remove("key-hash-pinned");
        });
        loadLogs();
      });
    }
  }

  async function loadLogs(page) {
    if (page !== undefined) logsPage = page;
    // Capture this request's token. When the fetch returns, if it doesn't
    // match the live token, a newer request has superseded this one — drop
    // the result on the floor so it can't clobber a fresher render.
    const myToken = ++logsLoadToken;
    // Abort the previous in-flight request — user-initiated via the Cancel
    // button, or implicitly superseded by this new one. Note the HTTP abort
    // does NOT cancel the SQL on the server; the backend's 10s
    // statement_timeout is what bounds DB work. This just frees the client.
    if (logsAbort) logsAbort.abort();
    logsAbort = new AbortController();
    const cancelBtn = document.getElementById("btn-logs-cancel");
    if (cancelBtn) cancelBtn.classList.remove("hidden");
    try {
      let url = `/admin/logs?page=${logsPage}&per_page=50&range=${encodeURIComponent(logsRange)}`;
      for (const [k, v] of Object.entries(logsFilters)) {
        url += `&${encodeURIComponent(k)}=${encodeURIComponent(v)}`;
      }
      const data = await api(url, { signal: logsAbort.signal, timeoutMs: 120000 });
      if (myToken !== logsLoadToken) return;
      renderLogsTable(data.logs || []);
      renderLogsPagination(data);
    } catch (err) {
      if (err && err.name === "AbortError") return;
      if (myToken !== logsLoadToken) return;
      const tbody = document.getElementById("logs-tbody");
      // Backend statement_timeout (10s) fired — guide the user to narrow
      // the window instead of retrying the same "all time" query.
      const hint = String(err.message || "").includes("query timeout");
      const msg = hint ? t("logs.timeout") : esc(err.message);
      if (tbody) tbody.innerHTML = `<tr><td colspan="15" class="no-results">${hint ? msg : t("logs.failed", { message: msg })}</td></tr>`;
      const pg = document.getElementById("logs-pagination");
      if (pg) pg.innerHTML = "";
    } finally {
      if (myToken === logsLoadToken && cancelBtn) cancelBtn.classList.add("hidden");
    }
  }

  function renderLogsTable(logs) {
    const tbody = document.getElementById("logs-tbody");
    if (!tbody) return;
    if (logs.length === 0) {
      tbody.innerHTML = '<tr><td colspan="15" class="no-results">' + t("common.no_matching", { what: t("logs.title").toLowerCase() }) + '</td></tr>';
      return;
    }
    tbody.innerHTML = logs.map((l) => {
        const etype = l.error_type || "";
        const isDebuggable = debugEnabled && l.request_id && (
          etype === "upstream_error" || etype === "provider_error" || etype === "timeout" || etype === "client_blocked" || etype === "context_length_exceeded"
        );
        const errorCell = l.error_message
          ? (isDebuggable
            ? '<a href="#" onclick="event.preventDefault();window._showDebugError(\'' + esc(l.request_id) + '\')" style="color:var(--primary);text-decoration:underline;cursor:pointer" title="' + esc(l.error_message) + '">' + esc(etype.substring(0, 20)) + '</a>'
            : '<span style="color:var(--danger)" title="' + esc(l.error_message) + '">' + esc(etype.substring(0, 20)) + '</span>')
          : "-";
        const detailCell = promptLogEnabled && l.request_id
          ? '<button class="btn-small" onclick="window._viewPromptLog(\'' + esc(l.request_id) + '\',\'' + esc(l.instance_id || "") + '\')">' + t("action.view") + '</button>'
          : "-";
        // Time + IP merged into one stacked cell — halves the lead-column
        // width without dropping information: the full year lives in the
        // title tooltip, the IP stays on its own (filterable) line.
        var timeIpCell =
          '<div class="log-timeip" title="' + esc(formatTimestamp(l.created_at) + (l.client_ip ? " · " + l.client_ip : "")) + '">' +
            '<span class="log-timeip-ts">' + esc(compactTs(l.created_at)) + '</span>' +
            '<span class="log-timeip-ip">' + esc(l.client_ip || "-") + '</span>' +
          '</div>';
        // Model: split into model_name + deployment_id
        var modelVal = esc(l.model || "-");
        var modelCell;
        if (l.model && l.model.includes(":")) {
          var parts = l.model.split(":");
          modelCell = '<span class="log-model-name">' + esc(parts[0]) + '</span>' +
            '<span class="log-model-sep">:</span>' +
            '<span class="log-model-deploy">' + esc(parts.slice(1).join(":")) + '</span>';
        } else {
          modelCell = '<span class="log-model-name">' + modelVal + '</span>';
        }
        // Prefix hit rate = cached_tokens / input_tokens * 100, truncated to
        // 1 decimal and capped at 99.9 (no rounding to 100%). "-" if missing.
        var pct = (l.cached_tokens != null && l.input_tokens > 0)
          ? fmtPrefixHit(l.cached_tokens / l.input_tokens * 100)
          : "-";
        // IN/OUT: show input and output tokens in one cell, slash-separated.
        var inOutCell = (l.input_tokens != null || l.output_tokens != null)
          ? formatNumber(l.input_tokens) + " / " + formatNumber(l.output_tokens)
          : "- / -";
        var kvCell = '<span class="mono">' + esc(pct) + "</span>";
        // Instance: the serving gateway instance, chipped in its theme color.
        var instCell = l.instance_id ? instanceChip(l.instance_id) : "-";
        return `<tr>
        <td>${timeIpCell}</td>
        <td>${esc(l.team_alias || l.team_id || "-")}</td>
        <td>${esc(l.key_alias || l.key_name || "-")}</td>
        <td>${instCell}</td>
        <td>${modelCell}</td>
        <td class="mono">${esc(l.api_path)}</td>
        <td>${l.status_code >= 400 ? '<span style="color:var(--danger)">' + l.status_code + '</span>' : l.status_code}</td>
        <td>${l.is_stream ? t("common.yes") : t("common.no")}</td>
        <td class="mono num">${inOutCell}</td>
        <td class="mono num">${kvCell}</td>
        <td class="num">${l.duration_ms != null ? l.duration_ms + "ms" : "-"}</td>
        <td class="num">${l.ttft_ms != null ? l.ttft_ms + "ms" : "-"}</td>
        <td class="num">${l.queue_wait_ms != null ? l.queue_wait_ms + "ms" : "-"}</td>
        <td>${errorCell}</td>
        <td>${detailCell}</td>
      </tr>`;
    }).join("");
  }

  function renderLogsPagination(data) {
    const el = document.getElementById("logs-pagination");
    // total is a bounded exact count (min(real, 50k)); append "+" when the
    // cap was hit so "1000+" reads as "at least", not an exact figure.
    const suffix = data.total_capped ? "+" : "";
    const pages = Math.max(1, Math.ceil((data.total || 0) / (data.per_page || 50)));
    el.innerHTML = `
      <button ${data.page <= 1 ? "disabled" : ""} onclick="window._loadLogsPage(${data.page - 1})">&lt;</button>
      <span>${t("common.page_of", { page: data.page, total: pages + suffix, count: data.total + suffix, unit: t("logs.title") })}</span>
      <button ${!data.has_next ? "disabled" : ""} onclick="window._loadLogsPage(${data.page + 1})">&gt;</button>
    `;
  }

  window._loadLogsPage = (p) => loadLogs(p);

  // ── Debug page: KVC DFX table ─────────────────────
  // The KVC DFX table no longer requires the `debug-tools` compile
  // feature — it reads the standard /admin/logs endpoint which is
  // always registered. Both nav entry and table render unconditionally.

  // Filter state for the KVC DFX table (mirrors the Logs page filter pattern).
  var kvcFilters = {};
  var kvcFiltersTimer = null;
  var kvcPage = 1;

  // Table shell (header + filter row). Built once; only <tbody> is re-rendered
  // on each load so an active filter input keeps focus.
  function kvcDfxShellHtml() {
    return '<table class="data-table" id="kvc-dfx-table"><thead>' +
      '<tr>' +
        '<th>Time</th><th>IP</th><th>Team</th><th>Key</th><th>Model</th><th>Path</th>' +
        '<th>Status</th><th>Stream</th><th>IN/OUT</th><th>Prefix Hit</th>' +
        '<th>Policy</th><th>Instance</th><th>Req Bytes</th><th>Duration</th><th>TTFT</th><th>Error</th><th>Detail</th>' +
      '</tr>' +
      '<tr class="filter-row">' +
        '<td></td>' +
        '<td><input class="col-filter" data-col="client_ip" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="team_alias" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="key_alias" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="model" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="api_path" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="status_code" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="stream" placeholder="filter"></td>' +
        '<td></td><td></td>' +
        '<td><input class="col-filter" data-col="policy" placeholder="filter"></td>' +
        '<td><input class="col-filter" data-col="instance_id" placeholder="filter"></td>' +
        '<td></td><td></td><td></td>' +
        '<td><input class="col-filter" data-col="error" placeholder="filter"></td>' +
        '<td></td>' +
      '</tr>' +
      '</thead><tbody id="kvc-dfx-tbody"></tbody></table>' +
      '<div id="kvc-dfx-pagination" class="pagination"></div>';
  }

  function renderKvcDfxRow(l) {
    var inOut = (l.input_tokens != null || l.output_tokens != null)
      ? formatNumber(l.input_tokens) + " / " + formatNumber(l.output_tokens) : "- / -";
    var pct = (l.cached_tokens != null && l.input_tokens > 0)
      ? fmtPrefixHit(l.cached_tokens / l.input_tokens * 100) : "-";
    var trieHit = (l.kv_hit_blocks != null && l.kv_input_blocks != null && l.kv_input_blocks > 0)
      ? (l.kv_hit_blocks / l.kv_input_blocks * 100).toFixed(1) + "%" : "-";
    var trieFill = (l.trie_blocks != null && l.trie_max_blocks != null && l.trie_max_blocks > 0)
      ? (l.trie_blocks / l.trie_max_blocks * 100).toFixed(2) + "%" : "-";
    var modelVal = esc(l.model || "-");
    if (l.model && l.model.includes(":")) {
      var mp = l.model.split(":");
      modelVal = '<span class="log-model-name">' + esc(mp[0]) + '</span><span class="log-model-sep">:</span><span class="log-model-deploy">' + esc(mp.slice(1).join(":")) + '</span>';
    }
    // Error + Detail cells mirror the main Logs page so a filtered problem
    // row can jump straight to the full error detail / request body: the
    // error type links to the debug error viewer when the debug toggle is
    // on; the Detail column opens the prompt-log entry.
    var etype = l.error_type || "";
    var isDebuggable = debugEnabled && l.request_id && (
      etype === "upstream_error" || etype === "provider_error" || etype === "timeout" || etype === "client_blocked" || etype === "context_length_exceeded"
    );
    var errorCell = l.error_message
      ? (isDebuggable
        ? '<a href="#" onclick="event.preventDefault();window._showDebugError(\'' + esc(l.request_id) + '\')" style="color:var(--primary);text-decoration:underline;cursor:pointer" title="' + esc(l.error_message) + '">' + esc(etype.substring(0, 20)) + '</a>'
        : '<span style="color:var(--danger)" title="' + esc(l.error_message) + '">' + esc(etype.substring(0, 20)) + '</span>')
      : "-";
    var detailCell = promptLogEnabled && l.request_id
      ? '<button class="btn-small" onclick="window._viewPromptLog(\'' + esc(l.request_id) + '\',\'' + esc(l.instance_id || "") + '\')">' + t("action.view") + '</button>'
      : "-";
    // Trie-Hit and Trie Fill are folded into the Prefix Hit cell.
    var prefixCell =
      '<div class="kvc-pct">' + esc(pct) + '</div>' +
      '<div class="kvc-sub">Trie-Hit ' + esc(trieHit) + '</div>' +
      '<div class="kvc-sub">Trie Fill ' + esc(trieFill) + '</div>';
    return '<tr>' +
      '<td class="mono">' + esc(formatTimestamp(l.created_at)) + '</td>' +
      '<td class="mono">' + esc(l.client_ip || "-") + '</td>' +
      '<td>' + esc(l.team_alias || l.team_id || "-") + '</td>' +
      '<td>' + esc(l.key_alias || l.key_name || "-") + '</td>' +
      '<td>' + modelVal + '</td>' +
      '<td class="mono">' + esc(l.api_path) + '</td>' +
      '<td>' + (l.status_code >= 400 ? '<span style="color:var(--danger)">' + l.status_code + '</span>' : l.status_code) + '</td>' +
      '<td>' + (l.is_stream ? t("common.yes") : t("common.no")) + '</td>' +
      '<td class="mono">' + inOut + '</td>' +
      '<td class="mono kvc-prefix">' + prefixCell + '</td>' +
      '<td class="mono">' + esc(l.policy || "-") + '</td>' +
      '<td class="mono">' + (l.instance_id ? instanceChip(l.instance_id) : "-") + '</td>' +
      '<td class="mono">' + (l.request_tokens != null ? formatNumber(l.request_tokens) : "-") + '</td>' +
      '<td>' + (l.duration_ms != null ? l.duration_ms + "ms" : "-") + '</td>' +
      '<td>' + (l.ttft_ms != null ? l.ttft_ms + "ms" : "-") + '</td>' +
      '<td class="mono">' + errorCell + '</td>' +
      '<td>' + detailCell + '</td>' +
      '</tr>';
  }

  function setupKvcFilters() {
    var table = document.getElementById("kvc-dfx-table");
    if (!table) return;
    // Debounced column filters forwarded to /admin/logs as query params.
    table.addEventListener("input", function(e) {
      if (!e.target.classList.contains("col-filter")) return;
      var inp = e.target;
      clearTimeout(kvcFiltersTimer);
      kvcFiltersTimer = setTimeout(function() {
        var col = inp.dataset.col;
        var val = inp.value.trim();
        if (val) { kvcFilters[col] = val; } else { delete kvcFilters[col]; }
        loadKvcDfx(1);
      }, 400);
    });
    var resetBtn = document.getElementById("btn-reset-kvc-filters");
    if (resetBtn) {
      resetBtn.addEventListener("click", function() {
        kvcFilters = {};
        table.querySelectorAll(".col-filter").forEach(function(inp) { inp.value = ""; });
        loadKvcDfx(1);
      });
    }
  }

  async function loadKvcDfx(page) {
    if (page !== undefined) kvcPage = page;
    var wrap = document.getElementById("kvc-dfx-wrap");
    if (!wrap) return;
    if (!document.getElementById("kvc-dfx-table")) {
      wrap.innerHTML = kvcDfxShellHtml();
      setupKvcFilters();
    }
    var tbody = document.getElementById("kvc-dfx-tbody");
    if (!tbody) return;
    try {
      var url = "/admin/logs?page=" + kvcPage + "&per_page=50&skip_count=true";
      for (var k in kvcFilters) {
        url += "&" + encodeURIComponent(k) + "=" + encodeURIComponent(kvcFilters[k]);
      }
      var data = await api(url);
      var rows = data.logs || [];
      tbody.innerHTML = rows.length
        ? rows.map(renderKvcDfxRow).join("")
        : '<tr><td colspan="17" class="muted">No logs.</td></tr>';
      renderKvcPagination(data);
    } catch (e) {
      tbody.innerHTML = '<tr><td colspan="17" class="muted">Failed to load: ' + esc(String(e)) + '</td></tr>';
    }
  }

  function renderKvcPagination(data) {
    var el = document.getElementById("kvc-dfx-pagination");
    if (!el) return;
    if (!data || data.page == null) { el.innerHTML = ""; return; }
    el.innerHTML =
      '<button ' + (data.page <= 1 ? "disabled" : "") +
        ' onclick="window._loadKvcDfxPage(' + (data.page - 1) + ')">&lt;</button>' +
      '<span>' + t("common.page_only", { page: data.page }) + '</span>' +
      '<button ' + (!data.has_next ? "disabled" : "") +
        ' onclick="window._loadKvcDfxPage(' + (data.page + 1) + ')">&gt;</button>';
  }

  window._loadKvcDfxPage = function(p) { loadKvcDfx(p); };

  // ── Prompt Log Entry Viewer ──────────────────────────
  // instanceId: the boom_request_log row's instance_id. Empty/absent → the
  // entry is fetched from THIS instance; a peer id → the dashboard proxies
  // to that instance (prompt-log segments are instance-local).
  window._viewPromptLog = async function(requestId, instanceId) {
    showModal('<div style="text-align:center;padding:40px">' + t("common.loading") + '</div>', { wide: true });
    try {
      const params = new URLSearchParams();
      if (instanceId) params.set("instance_id", instanceId);
      const data = await api("/admin/prompt-log/entry/" + encodeURIComponent(requestId) + (params.toString() ? "?" + params : ""));
      const containerId = "plj-" + Date.now();
      // Serialize once — the Raw view and the download button share it.
      const rawJson = JSON.stringify(data, null, 2);
      showModal(
        '<div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:12px">' +
        '<h3 style="margin:0">' + t("logs.detail_title") + '</h3>' +
        '<div style="display:flex;gap:6px">' +
        '<button class="btn-small" id="' + containerId + '-collapse">' + t("action.collapse_all") + '</button>' +
        '<button class="btn-small" id="' + containerId + '-expand">' + t("action.expand_all") + '</button>' +
        '<button class="btn-small" id="' + containerId + '-raw">' + t("action.raw_json") + '</button>' +
        '<button class="btn-small" id="' + containerId + '-download">' + t("action.download") + '</button>' +
        '</div></div>' +
        '<div id="' + containerId + '" style="max-height:72vh;overflow:auto;background:var(--surface2);color:var(--text);padding:16px;border-radius:8px;font-size:13px;line-height:1.5;font-family:var(--mono)"></div>' +
        '<pre id="' + containerId + '-rawpre" style="display:none;max-height:72vh;overflow:auto;background:var(--surface2);color:var(--text);padding:16px;border-radius:8px;font-size:13px;line-height:1.5;white-space:pre-wrap;word-break:break-word;font-family:var(--mono)">' + esc(rawJson) + '</pre>',
        { wide: true }
      );
      const tree = document.getElementById(containerId);
      renderJsonTree(data, tree);
      document.getElementById(containerId + "-collapse").onclick = () => {
        tree.querySelectorAll(".jvt-toggle.open").forEach(el => el.click());
      };
      document.getElementById(containerId + "-expand").onclick = () => {
        tree.querySelectorAll(".jvt-toggle:not(.open)").forEach(el => el.click());
      };
      document.getElementById(containerId + "-raw").onclick = (e) => {
        const rawPre = document.getElementById(containerId + "-rawpre");
        const showing = rawPre.style.display !== "none";
        rawPre.style.display = showing ? "none" : "block";
        tree.style.display = showing ? "block" : "none";
        e.target.textContent = showing ? t("action.raw_json") : t("action.tree_view");
      };
      document.getElementById(containerId + "-download").onclick = () => {
        const blob = new Blob([rawJson], { type: "application/json" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = "prompt-log-" + requestId + ".json";
        document.body.appendChild(a);
        a.click();
        document.body.removeChild(a);
        URL.revokeObjectURL(url);
      };
    } catch (err) {
      showModal('<div style="padding:20px;color:var(--danger)">' + t("logs.failed_prompt", { message: esc(err.message) }) + '</div>', { wide: true });
    }
  };

  // JSON tree renderer with collapsible nodes.
  function renderJsonTree(val, container, depth) {
    depth = depth || 0;
    const maxDepth = 3; // auto-expand up to this depth
    if (val === null || val === undefined) {
      container.appendChild(document.createTextNode("null"));
      return;
    }
    if (typeof val === "boolean" || typeof val === "number") {
      container.appendChild(document.createTextNode(String(val)));
      return;
    }
    if (typeof val === "string") {
      // Long strings (likely content): truncate with expand
      if (val.length > 500) {
        const short = document.createElement("span");
        short.className = "jvt-str-preview";
        short.textContent = JSON.stringify(val.substring(0, 200)) + ' … (' + t("common.char_count", { n: val.length }) + ')';
        short.title = t("common.click_to_show");
        short.style.cursor = "pointer";
        short.style.color = "var(--info)";
        const full = document.createElement("span");
        full.className = "jvt-str-full";
        full.style.display = "none";
        full.textContent = JSON.stringify(val);
        short.onclick = () => { short.style.display = "none"; full.style.display = "inline"; };
        full.onclick = () => { full.style.display = "none"; short.style.display = "inline"; };
        full.style.cursor = "pointer";
        full.style.color = "var(--info)";
        container.appendChild(short);
        container.appendChild(full);
      } else {
        const s = document.createElement("span");
        s.style.color = "var(--info)";
        s.textContent = JSON.stringify(val);
        container.appendChild(s);
      }
      return;
    }
    const isArr = Array.isArray(val);
    const entries = isArr ? val.map((v, i) => [i, v]) : Object.entries(val);
    if (entries.length === 0) {
      container.appendChild(document.createTextNode(isArr ? "[]" : "{}"));
      return;
    }
    // Collapsible block
    const toggle = document.createElement("span");
    toggle.className = "jvt-toggle" + (depth < maxDepth ? " open" : "");
    toggle.textContent = depth < maxDepth ? "▼" : "▶";
    toggle.style.cursor = "pointer";
    toggle.style.userSelect = "none";
    toggle.style.marginRight = "4px";
    toggle.style.color = "var(--text3)";

    const summary = document.createElement("span");
    summary.className = "jvt-summary";
    summary.textContent = isArr ? "[" + t("common.items_count", { n: entries.length }) + "]" : "{" + t("common.keys_count", { n: entries.length }) + "}";
    summary.style.color = "var(--text3)";
    summary.style.marginRight = "4px";
    summary.style.display = depth < maxDepth ? "none" : "inline";

    const body = document.createElement("div");
    body.className = "jvt-body";
    body.style.display = depth < maxDepth ? "block" : "none";
    body.style.marginLeft = "16px";
    body.style.borderLeft = "1px solid var(--border)";
    body.style.paddingLeft = "8px";

    entries.forEach(function(entry) {
      var line = document.createElement("div");
      line.style.marginTop = "2px";
      if (!isArr) {
        var keySpan = document.createElement("span");
        keySpan.style.color = "var(--primary)";
        keySpan.textContent = JSON.stringify(entry[0]) + ": ";
        line.appendChild(keySpan);
      }
      renderJsonTree(entry[1], line, depth + 1);
      body.appendChild(line);
    });

    var closing = document.createElement("span");
    closing.className = "jvt-close";
    closing.textContent = isArr ? "]" : "}";
    closing.style.color = "var(--text3)";

    toggle.onclick = function() {
      var isOpen = toggle.classList.toggle("open");
      toggle.textContent = isOpen ? "▼" : "▶";
      body.style.display = isOpen ? "block" : "none";
      closing.style.display = isOpen ? "none" : "inline";
      summary.style.display = isOpen ? "none" : "inline";
    };

    container.appendChild(toggle);
    container.appendChild(summary);
    container.appendChild(document.createTextNode(isArr ? "[" : "{"));
    container.appendChild(body);
    container.appendChild(closing);
    container.appendChild(document.createTextNode("\n"));
  }

  // ── Model Checkbox Combo ──────────────────────────────
  // Renders a custom multi-select dropdown with checkboxes.
  // - "all-team-models" option: when checked, overrides to full access
  // - Individual model checkboxes for fine-grained control
  // - Shows currently selected models in a display area

  function initModelCombo(container, existingModels, allNames, isTeam = false) {
    const checked = new Set(existingModels || []);
    const isFullAccess = checked.size === 0 || checked.has("all-team-models");
    // Key form: "all-team-models" is litellm semantic (inherit team's models).
    // Team form: full-access is stored as empty array — show generic label.
    const fullAccessLabel = isTeam ? t("plans.team_full_access") : t("plans.full_access");

    // Build HTML
    container.innerHTML = `
      <div class="mcc-display">${isFullAccess ? fullAccessLabel : (existingModels || []).map((m) => esc(m)).join(", ") || t("plans.no_models")}</div>
      <div class="mcc-dropdown hidden">
        <label class="mcc-item mcc-item-all"><input type="checkbox" value="all-team-models" ${isFullAccess ? "checked" : ""}> ${fullAccessLabel}</label>
        <div class="mcc-divider"></div>
        ${allNames.map((n) => `<label class="mcc-item"><input type="checkbox" value="${esc(n)}" ${!isFullAccess && checked.has(n) ? "checked" : ""}> ${esc(n)}</label>`).join("")}
      </div>
    `;

    const display = container.querySelector(".mcc-display");
    const dropdown = container.querySelector(".mcc-dropdown");
    const allCb = container.querySelector('.mcc-item-all input[type="checkbox"]');
    const modelCbs = container.querySelectorAll('.mcc-item:not(.mcc-item-all) input[type="checkbox"]');

    // Toggle dropdown
    display.addEventListener("click", (e) => {
      e.stopPropagation();
      // Close other combos
      document.querySelectorAll(".mcc-dropdown").forEach((d) => {
        if (d !== dropdown) d.classList.add("hidden");
      });
      dropdown.classList.toggle("hidden");
    });

    // Close on outside click
    const closeHandler = (e) => {
      if (!container.contains(e.target)) dropdown.classList.add("hidden");
    };
    document.addEventListener("click", closeHandler);

    // all-team-models checkbox: toggles full access
    allCb.addEventListener("change", () => {
      if (allCb.checked) {
        modelCbs.forEach((cb) => { cb.checked = false; cb.disabled = true; });
      } else {
        modelCbs.forEach((cb) => { cb.disabled = false; });
      }
      refreshDisplay();
    });

    // Individual model checkbox
    modelCbs.forEach((cb) => {
      cb.addEventListener("change", () => {
        // If any individual model is checked, uncheck all-team-models
        const anyChecked = Array.from(modelCbs).some((c) => c.checked);
        if (anyChecked) {
          allCb.checked = false;
          modelCbs.forEach((c) => { c.disabled = false; });
        }
        refreshDisplay();
      });
    });

    // If full access initially, disable individual checkboxes
    if (isFullAccess) {
      modelCbs.forEach((cb) => { cb.disabled = true; });
    }

    function refreshDisplay() {
      if (allCb.checked) {
        display.textContent = fullAccessLabel;
      } else {
        const selected = Array.from(modelCbs).filter((c) => c.checked).map((c) => c.value);
        display.textContent = selected.length > 0 ? selected.join(", ") : t("plans.no_models_selected");
      }
    }
  }

  // Read the final models selection from a combo container.
  // Returns null (unrestricted) if all-team-models is checked,
  // array of model names if specific models are checked,
  // null if nothing is checked.
  function getComboModels(containerId) {
    const container = document.getElementById(containerId);
    if (!container) return null;
    const allCb = container.querySelector('.mcc-item-all input[type="checkbox"]');
    const modelCbs = container.querySelectorAll('.mcc-item:not(.mcc-item-all) input[type="checkbox"]');
    if (allCb && allCb.checked) return null; // full access = null/unrestricted
    const selected = Array.from(modelCbs).filter((c) => c.checked).map((c) => c.value);
    return selected.length > 0 ? selected : null;
  }

  // ── Helpers ───────────────────────────────────────────
  function esc(s) {
    const d = document.createElement("div");
    d.textContent = s;
    // innerHTML only escapes & < > in text nodes; quotes must be escaped
    // manually so interpolated values can't break out of HTML attributes.
    return d.innerHTML.replace(/"/g, "&quot;").replace(/'/g, "&#39;");
  }

  // Map model name → vendor slug for the logo endpoint
  // (/dashboard/assets/vendor/:name). Match is substring + case-insensitive,
  // so "GLM-5.1" / "glm-xx" / "xxGlmxx" all hit GLM. Vendors with model
  // families that don't contain the brand name as substring keep explicit
  // aliases (e.g. cogvlm/cogview/thinking → GLM, abab/emotion → MiniMax,
  // qwq → Qwen, moonshot → Kimi).
  const VENDOR_PATTERNS = [
    { slug: "glm",      needles: ["glm", "chatglm", "cogvlm", "cogview", "thinking"] },
    { slug: "minimax",  needles: ["minimax", "abab", "emotion", "speech-0"] },
    { slug: "qwen",     needles: ["qwen", "qwq"] },
    { slug: "deepseek", needles: ["deepseek"] },
    { slug: "kimi",     needles: ["kimi", "moonshot"] },
    { slug: "mimo",     needles: ["mimo"] },
  ];
  function vendorOf(model) {
    const s = (model || "").toLowerCase();
    for (const v of VENDOR_PATTERNS) {
      for (const n of v.needles) {
        if (s.indexOf(n) !== -1) return v.slug;
      }
    }
    return "default";
  }

  // Two-line deployment cell: [logo] + bold model name + faded deployment_id.
  // Replaces the old "model:deployment_id" flat concatenation.
  // instanceCount (optional): when a model group has >1 backend instances,
  // append a "×N" marker so the group size is visible on the header row.
  function renderDeployCell(model, deploymentId, instanceCount, badgeHtml) {
    const v = vendorOf(model);
    const countTag = instanceCount > 1
      ? '<span class="grp-count" data-tip="' + t("stats.inflight.grp_instances", { n: instanceCount }) + '">×' + instanceCount + '</span>'
      : '';
    return '' +
      '<div class="deploy-cell">' +
        '<img class="vendor-logo" src="/dashboard/assets/vendor/' + v + '" alt="' + v + '">' +
        '<div class="deploy-text">' +
          '<div class="deploy-model">' + esc(model) + countTag + (badgeHtml || '') + '</div>' +
          (deploymentId ? '<div class="deploy-id">' + esc(deploymentId) + '</div>' : '') +
        '</div>' +
      '</div>';
  }

  // ISO 8601 (e.g. "2026-07-13T17:50:00Z") → "2026-07-13 17:50:00".
  // Falls back to the raw string when Date can't parse it.
  function formatRangeISO(iso) {
    if (!iso) return "";
    const d = new Date(iso);
    if (isNaN(d.getTime())) return String(iso);
    const p = (n, w) => String(n).padStart(w || 2, "0");
    return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate())
         + " " + p(d.getHours()) + ":" + p(d.getMinutes()) + ":" + p(d.getSeconds());
  }

  // Place the formatted time range next to the section title (`<h2>`).
  // target = "rate" | "agent" — matches `data-target` on `.range-controls`.
  // Removes the span when from/to are falsy so stale ranges don't linger.
  function setRangeWindowNote(target, from, to) {
    const controls = document.querySelector(`.range-controls[data-target="${target}"]`);
    const header = controls && controls.parentElement;
    if (!header) return;
    let span = header.querySelector(".range-window-note");
    if (!from || !to) {
      if (span) span.remove();
      return;
    }
    if (!span) {
      span = document.createElement("span");
      span.className = "range-window-note";
      header.appendChild(span);
    }
    span.textContent = formatRangeISO(from) + " → " + formatRangeISO(to);
  }

  function formatDuration(secs) {
    if (secs < 60) return secs + "s";
    if (secs < 3600) return (secs / 60) + "min";
    if (secs < 86400) return (secs / 3600) + "h";
    return (secs / 86400) + "d";
  }

  // Normalize a window_limits entry into {counts, tokens, costs, window_secs}.
  // Accepts the verbose object form ({counts, tokens, costs, window_secs}),
  // the 4-element compact array ([counts, tokens, costs, window_secs]), and
  // the legacy 2-element array ([count, window_secs]) for backward compat.
  // Returns null if the entry is not a usable shape.
  function normalizeWindowLimit(w) {
    if (w == null) return null;
    if (Array.isArray(w)) {
      if (w.length === 4) {
        return { counts: w[0], tokens: w[1], costs: w[2], window_secs: w[3] };
      }
      if (w.length === 2) {
        return { counts: w[0], tokens: null, costs: null, window_secs: w[1] };
      }
      return null;
    }
    if (typeof w === "object") {
      return {
        counts: w.counts ?? null,
        tokens: w.tokens ?? null,
        costs: w.costs == null ? null : w.costs,
        window_secs: w.window_secs,
      };
    }
    return null;
  }

  function formatCountdown(secs) {
    if (secs <= 0) return "-";
    secs = Math.round(secs);
    const h = Math.floor(secs / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = secs % 60;
    return h + ":" + String(m).padStart(2, "0") + ":" + String(s).padStart(2, "0");
  }

  function formatNumber(n) {
    if (n >= 1_000_000) return (n / 1_000_000).toFixed(2) + "M";
    if (n >= 1_000) return (n / 1_000).toFixed(1) + "K";
    return String(n);
  }

  // Cost formatter — accepts Number or String (backend sends spend/total_cost
  // as Decimal.to_string() to preserve precision; we parse back to Number here
  // for display. Values >= ¥1 use 2dp; smaller positive values use 4dp so
  // sub-cent usage still shows meaningful digits.)
  function fmtCost(s) {
    const v = Number(s) || 0;
    if (v >= 1) return "¥" + v.toFixed(2);
    if (v > 0) return "¥" + v.toFixed(4);
    return "¥0";
  }

  function formatTimestamp(iso) {
    if (!iso) return "-";
    const d = new Date(iso);
    const pad = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ` +
           `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  }

  // Logs-table compact stamp: "MM-DD HH:mm:ss". The year is folded into the
  // cell's title tooltip and reappears in the text only for cross-year rows
  // (range=all can reach back into the previous year).
  function compactTs(iso) {
    if (!iso) return "-";
    const d = new Date(iso);
    const pad = (n) => String(n).padStart(2, "0");
    const rest = pad(d.getMonth() + 1) + "-" + pad(d.getDate()) + " " +
      `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
    return d.getFullYear() === new Date().getFullYear() ? rest : d.getFullYear() + "-" + rest;
  }

  // Format a prefix hit-rate percentage. Truncate to 1 decimal (no rounding)
  // and cap at 99.9 so we never display "100%" — cached_tokens can equal
  // input_tokens in healthy cases, but rounding 99.95 upward would mislead.
  function fmtPrefixHit(num) {
    if (num == null) return "-";
    var v = Math.floor(num * 10) / 10;
    if (v > 99.9) v = 99.9;
    return v.toFixed(1) + "%";
  }

  // Ordered series palette for per-instance chart segments. The accent leads
  // (single-instance models keep the brand color); the rest spread across
  // distinct hues with mid lightness so they read on both light and dark
  // themes. 12–15 are darker siblings of earlier hues, placed far from their
  // bright counterpart in segment order so a >12-instance stack stays
  // distinguishable. Index comes from the chart's fixed alphabetical
  // segmentOrder, so colors are stable within a chart.
  var DEPLOYMENT_SERIES = [
    "var(--primary)", // 0  cyan — brand accent
    "#ef4444",        // 1  red
    "#f97316",        // 2  orange
    "#eab308",        // 3  yellow
    "#84cc16",        // 4  lime
    "#16a34a",        // 5  green
    "#14b8a6",        // 6  teal
    "#a855f7",        // 7  purple
    "#ec4899",        // 8  pink
    "#4f46e5",        // 9  indigo
    "#3b82f6",        // 10 blue
    "#94a3b8",        // 11 slate (neutral break)
    "#b45309",        // 12 amber-brown
    "#a21caf",        // 13 fuchsia (deep sibling of 8)
    "#1d4ed8",        // 14 blue-700 (deep sibling of 10)
    "#7e22ce",        // 15 violet-700 (deep sibling of 7)
  ];
  function deploymentColor(index) {
    return DEPLOYMENT_SERIES[index % DEPLOYMENT_SERIES.length];
  }})();
