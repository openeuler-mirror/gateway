#!/usr/bin/env node
// smoke_frontend.js — 前端渲染冒烟测试（无依赖，node 直接跑）。
//
// 背景：node --check 只查语法，抓不到未定义引用（PR1 的 header_row 事故）。
// 本脚本从 app.js 提取目标函数，stub 掉 document/t/esc 等外部符号后真实执行，
// 断言关键输出。改 renderModelsTable / renderCardRollback / 池徽标后必须跑：
//
//   node scripts/smoke_frontend.js
//
// 覆盖：池视图分组（无层分布文本）、徽标四态（关闭/未加入/混配/激活/无回落目标）、
// 价格列头对齐（无 num 右对齐）、回落卡片模型勾选列表、空配置 unchecked。

const fs = require('fs');
const path = require('path');

const APP = path.join(__dirname, '..', 'crates', 'boom-dashboard', 'src', 'frontend', 'app.js');
const src = fs.readFileSync(APP, 'utf8');

// ── stubs ─────────────────────────────────────────────────────────
const t = (k, o) => (o ? k.replace(/\{(\w+)\}/g, (_, n) => o[n]) : k);
const esc = (s) => String(s);
const renderDeployCell = (name) => esc(name);
const visibilityBadgeFor = () => '';
const vendorOf = () => 'default';
const tip = (k) => `[${k}]`;
const el = { innerHTML: '', checked: false, indeterminate: false, disabled: false, closest: () => null };
const document = { getElementById: () => el, querySelectorAll: () => [] };

function fail(msg) { console.error('SMOKE FAIL: ' + msg); process.exit(1); }

// ── extract + eval function blocks ────────────────────────────────
function loadBlock(startMarker, endMarker, returns) {
  const start = src.indexOf(startMarker);
  const end = src.indexOf(endMarker);
  if (start < 0 || end < 0 || end <= start) fail(`block not found: ${startMarker}`);
  const block = src.slice(start, end);
  // setupModelsFilter 桩:上游 !144 视觉重构后 renderModelsTable 会调用它
  const noop = () => {};
  const identity = (m) => m;  // applyModelFilters 桩:无过滤态,原样返回
  return new Function('t', 'esc', 'tip', 'renderDeployCell', 'visibilityBadgeFor', 'vendorOf', 'document', 'window', 'setupModelsFilter', 'refreshModelsVendorOptions', 'applyModelFilters',
    block + `\nreturn { ${returns} };`
  )(t, esc, tip, renderDeployCell, visibilityBadgeFor, vendorOf, document, globalThis, noop, noop, identity);
}

const pool = loadBlock('  function renderModelsTable', '  async function showNewModelModal',
  'renderModelsTable');


// ── fixtures（API 行不再含 rollback_enabled——声明是唯一参与信号）──
const models = [
  { id: '1', model_name: 'glm-5.3', litellm_model: 'openai/glm-5.3', enabled: true, max_context_tokens: 204800, quota_count_ratio: 1, timeout: 1200, source: 'db' },
  { id: '2', model_name: 'glm-5.3', litellm_model: 'openai/glm-5.3', enabled: true, max_context_tokens: 204800, quota_count_ratio: 1, timeout: 1200, source: 'db' },
  { id: '3', model_name: 'glm-5.3', litellm_model: 'openai/glm-5.3', enabled: false, auto_disabled: true, max_context_tokens: 1048576, quota_count_ratio: 1, timeout: 1200, source: 'db' },
  { id: '4', model_name: 'qwen3', litellm_model: 'openai/qwen3', enabled: true, quota_count_ratio: 1, timeout: 1200, source: 'db' }, // 全未声明
];

// ── 1. rowspan 分组表(在途请求风格)+ 静态状态行 ────────────────
pool.renderModelsTable(models, {});
const html = el.innerHTML;
// 开关全删:无 rb-switch/checked/任何 toggle 接线
if (html.includes('rb-switch')) fail('pool toggle must be removed');
if (html.includes('checkbox')) fail('no checkbox in the models table');
if (html.includes('_togglePoolRollback')) fail('toggle handler must be removed');
if (html.includes('pool-header')) fail('pool header rows replaced by rowspan blocks');
// 模型块:2 池 → 2 个 model-block;glm rowspan=3+1告警行=4,qwen rowspan=1
const blocks = html.match(/class="model-block[^"]*"/g) || [];
if (blocks.length !== 2) fail(`2 pools → 2 model-block cells, got ${blocks.length}`);
if (!html.includes('rowspan="4"')) fail('glm block spans 3 dep rows + 1 warning row');
if (!html.includes('rowspan="1"')) fail('qwen block spans its single row');
// 状态行已移至 Debug → Rollback(模型页不再渲染任何回退状态键)
if (html.includes('state_active') || html.includes('state_unconfigured')
  || html.includes('rollbackPoolState') || html.includes('rb-state')) {
  fail('rollback state line must live in the Debug pane, not the models table');
}
// 模型格内容存在(名称+计数),无状态行
if (!html.includes('model-name')) fail('model name span present');
if (!html.includes('model-count')) fail('instance count present');
// 斑马按块:qwen(第二块)行带 dep-alt,glm 行不带
const bRows = html.match(/class="pool-dep grp-b/g) || [];
if (bRows.length !== 1) fail(`zebra by GROUP: only qwen rows carry grp-b, got ${bRows.length}`);
const aRows = html.match(/class="pool-dep grp-a/g) || [];
if (aRows.length !== 3) fail(`first group rows carry grp-a, got ${aRows.length}`);
// 告警行跟随块色且 colspan=11
if (!html.includes('colspan="11"')) fail('warning row colspan follows 11 columns');

// 空表不崩
pool.renderModelsTable([], {});
if (!el.innerHTML.includes('models.empty')) fail('empty state renders');

// 价格列头不再右对齐
if (html.includes('<th class="num">models.col.cost</th>')) fail('cost header must not carry .num');

// ── 2. Config 卡片已移除（回落配置全部在模型部署页）───────────────
if (src.includes('renderCardRollback')) fail('renderCardRollback should be removed from app.js');

// ── 3. Rollback 统计树：错误码子行 × 全部 9 个标题 ────────────────
// fixture 是 boom-core/examples/dump_snapshot.rs 的真实输出（后端
// error_codes key 形态的唯一真相源），勿手改 —— 重新生成：
//   cargo run -p boom-core --example dump_snapshot
const rb = loadBlock('  function renderRollbackStats(data) {', '  // 维测④的后端调用',
  'renderRollbackStats');
// 链语义词表 fixture(dump_snapshot 同源数字,不变式成立):
// inv1: 6 = 4+2  inv2: 2+2 = 1+1+1+1  inv3: 4 = 1+2+1 / 1 = 1+0+0
const rbSnapshot = {
  triggers: 6, s1_selected: 4, s1_no_candidate: 2,
  s1_success: 1, s1_error: 2, s1_guard_error: 1,
  s2_unset: 1, s2_no_target: 1, s2_gate_skipped: 1,
  s2_selected: 1, s2_success: 1, s2_error: 0, s2_guard_error: 0,
  passthrough_400: 1, passthrough_400_inert: 2, affinity_direct: 1,
  models: {
    "glm-5.3": {
      events: {
        trigger: 6, s1_selected: 4, s1_no_candidate: 2,
        s1_success: 1, s1_error: 2, s1_guard_error: 1,
        s2_unset: 1, s2_no_target: 1, s2_gate_skipped: 1,
        s2_selected: 1, s2_success: 1, passthrough_400: 1,
        passthrough_400_inert: 2, affinity_direct: 1,
      },
      error_codes: {
        "s1_success:InputTokenExceeded": 1,
        "s1_error:internal HTTP(500)": 1,
        "s2_no_target:internal HTTP(500)": 1,
        "s2_gate_skipped:InputTokenExceeded": 1,
        "passthrough_400:InputTokenExceeded": 1,
        "passthrough_400_inert:InputTokenExceeded": 2,
      },
      deploys: {
        "s1_success:InputTokenExceeded|d-small→d-big": 1,
        "s1_error:internal HTTP(500)|d-small→d-bad": 1,
        "s2_success:InputTokenExceeded|d-small→d-big2": 1,
        "s2_no_target:internal HTTP(500)|d-small": 1,
        "s2_gate_skipped:InputTokenExceeded|d-mid": 1,
        "passthrough_400:InputTokenExceeded|d-small": 1,
        "passthrough_400_inert:InputTokenExceeded|d-solo": 2,
      },
      avg_retry_ms: 42,
    },
    // 链外-only 模型：无链事件、只有 inert 400 透传——决策分解必须渲染
    // 该节点（2026-12-01 修复前被 total>0||ok>0 过滤掉）。
    "solo-ctx": {
      events: { passthrough_400_inert: 1 },
      error_codes: { "passthrough_400_inert:InputTokenExceeded": 1 },
      deploys: { "passthrough_400_inert:InputTokenExceeded|d-solo": 1 },
      avg_retry_ms: null,
    },
  },
  pools: [
    { model: "glm-5.3", stage1: {ok: true, reason: ""}, context: {ok: true, reason: "", pool_rescue: "full", cross_ok: false},
      stage2: {ok: false, reason: "unset", plain: false}, rollback_target: null,
      deployments: [
        { deployment_id: "d-200k-a", max_context_tokens: 204800, enabled: true },
        { deployment_id: "d-1m", max_context_tokens: 1048576, enabled: true },
      ] },
    { model: "glm-mixed", stage1: {ok: true, reason: ""}, context: {ok: true, reason: "", pool_rescue: "fallback", cross_ok: false},
      stage2: {ok: true, reason: "", plain: false}, rollback_target: "glm-5.3",
      deployments: [
        { deployment_id: "d-decl", max_context_tokens: 200000, enabled: true },
        { deployment_id: "d-undecl2", max_context_tokens: null, enabled: true },
      ] },
    { model: "qwen3-8b", stage1: {ok: false, reason: "single"}, context: {ok: false, reason: "single", pool_rescue: "none", cross_ok: true},
      stage2: {ok: true, reason: "", plain: true}, rollback_targets: ["glm-5.3"], rollback_target: "glm-5.3",
      deployments: [
        { deployment_id: "d-undecl", max_context_tokens: null, enabled: false },
      ] },
    { model: "rb-multi", stage1: {ok: true, reason: ""}, context: {ok: true, reason: "", pool_rescue: "fallback", cross_ok: true},
      stage2: {ok: true, reason: "", plain: false}, rollback_targets: ["rb-t1", "rb-t2", "rb-t3", "rb-t4", "rb-t5"],
      deployments: [
        { deployment_id: "d-multi-f", max_context_tokens: null, enabled: true },
      ] },
  ],
};
rb.renderRollbackStats(rbSnapshot);
const rbHtml = el.innerHTML;

// ── 全局卡片:两跳行 + 链结局 + 自检 ✓(fixture 不变式成立) ──
for (const key of ['debug.rollback.s1_label', 'debug.rollback.s2_label',
                   'debug.rollback.rescued', 'debug.rollback.fail_label',
                   'debug.rollback.inert_label']) {
  if (!rbHtml.includes(key)) fail(`chain card line missing: ${key}`);
}
if (!rbHtml.includes('✓')) fail('invariant checkmarks missing');

// ── per-model 树:模型为节点,事件子行,错误码/部署边嵌套 ──
const statsHtml = rbHtml.split('debug.rollback.pools_title')[0];
const nodes = statsHtml.split('<div class="rb-tree-node">').slice(1);
if (nodes.length !== 2) fail(`2 per-model nodes expected (glm-5.3 + 链外-only solo-ctx), got ${nodes.length}`);
const modelNode = nodes.find(n => n.includes('glm-5.3')) || '';
if (!modelNode) fail('model node label missing');
// 链外-only 模型必须渲染:节点 + inert 标签 + 事件行(修复前被滤掉)
const inertNode = nodes.find(n => n.includes('solo-ctx')) || '';
if (!inertNode) fail('inert-only model node missing from decision tree (filter regression)');
if (!inertNode.includes('debug.rollback.inert_tag')) fail('inert tag on node head missing');
if (!inertNode.includes('debug.rb.event.passthrough_400_inert')) fail('inert event row missing');
if (!modelNode.includes('▸')) fail('model node expandable arrow missing');
// 事件行 = debug.rb.event.* 键(桩 t() 返回 key 原文)
for (const ev of ['s1_success', 's1_error', 's2_success', 's2_gate_skipped', 'passthrough_400']) {
  if (!modelNode.includes('debug.rb.event.' + ev)) fail(`event row missing: ${ev}`);
}
// 错误码子行 + 嵌套边(事件行下,rb-tree-sub / rb-tree-edge)
if (!modelNode.includes('rb-tree-sub')) fail('error-code sub-row missing');
if (!modelNode.includes('InputTokenExceeded')) fail('error code rendered');
if (!/rb-tree-edge[^>]*>.*d-small→d-big/.test(modelNode)) fail('deploy edge must nest under its code (rb-tree-edge)');
if (!modelNode.includes('d-small→d-big2')) fail('cross-model edge rendered');
if (rbHtml.includes('no per-model data')) fail('placeholder shown despite per-model data');
if (rbHtml.includes('debug.rollback.selftest_title')) fail('self-test form missing');

// ── Pool States:三能力标签 + 实例字段行(含模型级 rollback_target) ──
if (!rbHtml.includes('debug.rollback.pools_title')) fail('pool states section missing');
if (!rbHtml.includes('debug.rb.stage1_ok')) fail('stage1 ok label rendered');
if (!rbHtml.includes('debug.rb.s2_unset')) fail('stage2 unset label rendered');
if (!rbHtml.includes('debug.rb.stage1_single')) fail('stage1 single label rendered');
if (!rbHtml.includes('debug.rb.s2_plain')) fail('stage2 plain-ordering label rendered');
// context 标签态（§6.2，stage1 B 延伸）：full / fallback / cross-only（内联目标名）
if (!rbHtml.includes('debug.rb.ctx_ok')) fail('ctx full label rendered');
if (!rbHtml.includes('debug.rb.ctx_fallback')) fail('ctx fallback label rendered');
if (!rbHtml.includes('debug.rb.ctx_cross')) fail('ctx cross-only label rendered');
// multi-target: 树头前2+N（5 targets → "rb-t1|rb-t2 +3"），实例行全量逗号
// Stub t() returns key, not template — check the joined value directly
// (targetsText produces "rb-t1|rb-t2 +3" which gets esc()'d into the label)
if (!rbHtml.includes('rollback_targets</span> rb-t1, rb-t2, rb-t3, rb-t4, rb-t5')) fail('multi-target full list in instance rows');
// 目标名内联走 {target} 插值——桩 t() 只回键名，无法断言渲染文本；
// 该路径由真 i18n（手工/e2e）覆盖。
// tooltip（title 属性）带状态推导
if (!rbHtml.includes('title="')) fail('ctx tooltip title rendered');
if (!rbHtml.includes('debug.rollback.disabled')) fail('disabled marker rendered');
if (!rbHtml.includes('rollback_targets</span> glm-5.3')) fail('rollback_targets rendered on instance rows');
if (!rbHtml.includes('rollback_targets</span> <span class="muted">—')) fail('unset rollback_targets rendered as dash');
// 紧凑值 + 未声明 —
if (!rbHtml.includes('205K') && !rbHtml.includes('200K')) fail('compact 200K value rendered');
if (!rbHtml.includes('1M') && !rbHtml.includes('1049K')) fail('compact 1M value rendered');
if (!rbHtml.includes('d-undecl')) fail('per-deployment rows rendered');
if (!rbHtml.includes('rb-field-name')) fail('field-name label missing on instance rows');
if (!rbHtml.includes('—')) fail('unconfigured dash rendered');
// 可折叠结构
const poolsSeg = rbHtml.split('debug.rollback.pools_title')[1] || '';
if (!poolsSeg.includes('rb-tree-head')) fail('collapsible pool head missing');
if (!poolsSeg.includes("toggle('rb-open')") && !poolsSeg.includes('toggle(\'rb-open\')')) fail('collapse toggle wired');
console.log('SMOKE OK: rollback — chain card, per-model tree (event rows + code/edge nesting), three-label pool states');
console.log('SMOKE OK: rowspan grouped table (in-flight style), state line moved to Debug pane, toggle fully removed');

// ── 4. KVC DFX 表:Detail 列 + 错误详情链接(与主日志页同款) ─────
// 提取块引用闭包变量 debugEnabled / promptLogEnabled → 以参数注入。
const fmtPrefixHit = (v) => v.toFixed(1) + '%';
const formatNumber = (v) => String(v);
const formatTimestamp = (v) => String(v);
function loadKvcBlock(debugEnabled, promptLogEnabled) {
  return new Function('t', 'esc', 'formatTimestamp', 'formatNumber', 'fmtPrefixHit',
    'debugEnabled', 'promptLogEnabled', 'instanceChip',
    src.slice(src.indexOf('  function kvcDfxShellHtml() {'), src.indexOf('  function setupKvcFilters() {')) +
    '\nreturn { kvcDfxShellHtml, renderKvcDfxRow };'
  )(t, esc, formatTimestamp, formatNumber, fmtPrefixHit, debugEnabled, promptLogEnabled, (id) => String(id));
}
// 表头:16 列,Detail 在末尾;筛选行 16 格,10 个输入框不变
const kvcShell = loadKvcBlock(false, false).kvcDfxShellHtml();
if (!kvcShell.includes('<th>Detail</th>')) fail('KVC DFX header lacks Detail column');
if (!kvcShell.includes('<th>Instance</th>')) fail('KVC DFX header lacks Instance column');
if (!kvcShell.includes('data-col="instance_id"')) fail('instance filter input missing');
const shellCells = (kvcShell.match(/<td[>\s]/g) || []).length;
if (shellCells !== 17) fail(`filter row must have 17 cells, got ${shellCells}`);
if ((kvcShell.match(/col-filter/g) || []).length !== 10) fail('filter input count changed');
// debug 开 + prompt log 开:错误类型可点 → _showDebugError;Detail 有 View 按钮
const kvcOn = loadKvcBlock(true, true);
const errRow = kvcOn.renderKvcDfxRow({
  request_id: 'rid-1', key_hash: 'kh', team_alias: 'team-a', model: 'm1:d1', api_path: '/v1/chat/completions',
  instance_id: '127.0.0.1:8080',
  status_code: 502, error_type: 'upstream_error', error_message: 'boom', is_stream: true,
  input_tokens: 10, output_tokens: 2, cached_tokens: 4, kv_hit_blocks: 1, kv_input_blocks: 2,
  trie_blocks: 3, trie_max_blocks: 100, request_tokens: 100, duration_ms: 5, ttft_ms: 1, policy: 'rr+rollback',
});
if (!errRow.includes("window._showDebugError('rid-1')")) fail('error cell must link _showDebugError when debug on');
if (!errRow.includes("window._viewPromptLog('rid-1'")) fail('detail cell must offer prompt-log view');
if (!errRow.includes('127.0.0.1:8080')) fail('instance_id cell rendered');
if (!errRow.includes('action.view')) fail('detail cell button label');
// 两个开关都关:无链接、Detail 为 "-"
const errRowOff = loadKvcBlock(false, false).renderKvcDfxRow({
  request_id: 'rid-2', error_type: 'upstream_error', error_message: 'x', status_code: 500, model: 'm', api_path: '/p',
});
if (errRowOff.includes('_showDebugError')) fail('no debug link when debug off');
if (errRowOff.includes('_viewPromptLog')) fail('no view button when prompt log off');
// 回退 400 透传行(error_type=context_length_exceeded)同样可点——
// 后端 debug store 已把该类型纳入记录集
const ctxRow = kvcOn.renderKvcDfxRow({
  request_id: 'rid-ctx', key_hash: 'kh', model: 'm2:d1', api_path: '/v1/chat/completions',
  status_code: 400, error_type: 'context_length_exceeded', error_message: 'InputTokenExceeded', policy: 'rr',
});
if (!ctxRow.includes("window._showDebugError('rid-ctx')")) fail('context-length rows must link the debug viewer');
// 成功行:无错误 → Error 列 "-",Detail 仍有按钮
const okRow = kvcOn.renderKvcDfxRow({
  request_id: 'rid-3', key_hash: 'kh', model: 'm1:d2', api_path: '/v1/chat/completions',
  status_code: 200, is_stream: false, policy: 'rr',
});
if (!okRow.includes('>-</td>')) fail('success row renders');
if (!okRow.includes("window._viewPromptLog('rid-3'")) fail('success row detail cell present');
// 列数:每行 16 个 <td>
for (const row of [errRow, errRowOff, okRow]) {
  const tds = (row.match(/<td/g) || []).length;
  if (tds !== 17) fail(`row must render 17 cells, got ${tds}`);
}

console.log('SMOKE OK: KVC DFX detail column + debug-error link mirror the logs page');
