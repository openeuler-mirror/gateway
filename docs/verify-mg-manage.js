// Verify the Model Manage tab (batch editor) against the running gateway —
// round-3: model-level config split (boom_model_config) — gear modal on the
// group bar (visibility/teams/ratio/cost), model-level fields removed from
// instance rows + deploy modal + CSV (16 cols, deployment_model rename,
// legacy litellm_model import), no-diff toasts for preview/discard,
// topology as the third subtab (no popup).
const { chromium } = require('playwright');

const BASE = 'http://127.0.0.1:4000/dashboard/';
const results = [];
const errors = [];
function check(name, cond) {
  results.push(`${cond ? 'PASS' : 'FAIL'}  ${name}`);
  if (!cond) process.exitCode = 1;
}

let pageRef = null;
(async () => {
  const browser = await chromium.launch({ channel: 'chrome' });
  const page = await browser.newPage({ viewport: { width: 1560, height: 1000 } });
  pageRef = page;
  page.on('console', m => { if (m.type() === 'error') errors.push('CONSOLE: ' + m.text()); });
  page.on('pageerror', e => errors.push('PAGE: ' + e.message));
  let dialogSeen = false;
  page.on('dialog', d => { dialogSeen = true; d.accept(); });

  await page.goto(BASE);
  await page.click('#admin-toggle');
  await page.fill('#user_id', 'admin');
  await page.fill('#api_key', 'boom');
  await page.click('#login-btn');
  await page.waitForTimeout(800);

  // Enter models section and switch to the manage tab.
  await page.click('a.nav-link[data-section="admin-models"]');
  await page.waitForSelector('#models-subtabs');
  await page.click('#models-subtabs button[data-mpage="manage"]');
  await page.waitForSelector('#mg-table-wrap .mg-table', { timeout: 8000 });

  // 1) model icon = same vendor-logo <img> as the deployments page; no chevron.
  const iconCount = await page.$$eval('tr.mg-group .mg-model-ic', els => els.length);
  check('model icon on group bar', iconCount >= 1);
  const iconInfo = await page.$eval('tr.mg-group .mg-model-ic', el => ({ tag: el.tagName, src: el.getAttribute('src') || '' }));
  check('icon is vendor img', iconInfo.tag === 'IMG' && iconInfo.src.includes('/dashboard/assets/vendor/'));
  const vendorSlugs = await page.$$eval('tr.mg-group .mg-model-ic', els => els.map(el => el.getAttribute('src').split('/').pop()));
  check('vendor slugs resolve', vendorSlugs.every(s => s && !s.includes('undefined')));
  const chevCount = await page.$$eval('.mg-chevron', els => els.length);
  check('chevron removed', chevCount === 0);
  const groupCount = await page.$$eval('tr.mg-group', els => els.length);
  check('groups rendered', groupCount >= 1);

  // 2) clicking blank bar area (the td itself) expands the first group.
  await page.click('tr.mg-group >> nth=0 >> td');
  await page.waitForSelector('tr.mg-row', { timeout: 5000 });

  // 3) column layout: enabled switch first, deployment_id first text column;
  //    visibility is model-level now — no per-row select.
  const firstRowTds = await page.$$eval('tr.mg-row >> nth=0 >> td.mg-cell',
    tds => tds.map(td => td.querySelector('[data-mg-field]')?.dataset.mgField));
  check('first text column is deployment_id', firstRowTds[1] === 'deployment_id');
  check('no model_name input inline', !firstRowTds.includes('model_name'));
  check('provider select present', firstRowTds.includes('litellm_model') || firstRowTds.includes('_provider'));
  check('no visibility select in row', !firstRowTds.includes('visibility'));

  const row0 = page.locator('tr.mg-row').first();
  const sw = row0.locator('button.mg-en-sw');
  check('enabled is a switch button', await sw.count() === 1);
  check('no enabled checkbox', await row0.locator('input[data-mg-field="enabled"]').count() === 0);

  // 4) switch toggle → colored + live banner; revert → both clear.
  const swWasOn = await sw.evaluate(el => el.classList.contains('on'));
  await sw.click();
  await page.waitForTimeout(150);
  check('switch colored after toggle', await sw.evaluate(el => el.classList.contains('mg-f-changed')));
  const bannerHidden = await page.$eval('#mg-banner', el => el.hidden);
  const bannerTxt = await page.$eval('#mg-banner', el => el.textContent);
  check('green banner appears live', bannerHidden === false && /1/.test(bannerTxt));
  await sw.click();
  await page.waitForTimeout(150);
  check('switch color cleared after revert', await sw.evaluate(el => !el.classList.contains('mg-f-changed')));
  check('banner hides after revert', await page.$eval('#mg-banner', el => el.hidden) === true);

  // 4b) no-diff guard: preview/discard on a clean draft → toast, no confirm.
  await page.evaluate(() => { const c = document.getElementById('toast-container'); if (c) c.innerHTML = ''; });
  await page.click('#mg-preview');
  const pToast = await page.waitForSelector('#toast-container .toast', { timeout: 3000 }).catch(() => null);
  check('preview no-diff toast', !!pToast
    && /No pending changes to preview|当前没有修改差异，无需预览/.test(await pToast.evaluate(el => el.textContent)));
  await page.waitForTimeout(2800);
  await page.evaluate(() => { const c = document.getElementById('toast-container'); if (c) c.innerHTML = ''; });
  dialogSeen = false;
  await page.click('#mg-discard');
  const dToast = await page.waitForSelector('#toast-container .toast', { timeout: 3000 }).catch(() => null);
  check('discard no-diff toast', !!dToast
    && /No pending changes to discard|当前没有修改，无需放弃/.test(await dToast.evaluate(el => el.textContent)));
  check('clean discard opens no confirm', !dialogSeen);
  await page.waitForTimeout(2800);

  // 5) hidden fields: api_version + 3 AWS params absent from the more panel.
  await row0.locator('button[data-mg-act="more"]').click();
  await page.waitForSelector('tr.mg-more');
  for (const f of ['api_version', 'aws_region_name', 'aws_access_key_id', 'aws_secret_access_key']) {
    check(`${f} hidden in more panel`, await page.$(`tr.mg-more [data-mg-field="${f}"]`) === null);
  }

  // 6) model-level fields moved out of the instance row: teams picker +
  //    quota ratio gone from the more panel; gear lives on the group bar.
  check('no team picker in more panel', await page.$('tr.mg-more .mg-teams-wrap') === null);
  check('no quota_count_ratio in more panel', await page.$('tr.mg-more [data-mg-field="quota_count_ratio"]') === null);
  const gearCnt = await page.$$eval('tr.mg-group .mg-cfg-btn', els => els.length);
  check('model-config gear on group bars', gearCnt >= 1);

  // 7) rpm edit in more panel → colored; close panel → "⋯" button colored.
  const rowKey = await row0.locator('[data-mg-field]').first().getAttribute('data-mg-row');
  const rpmSel = `tr.mg-more [data-mg-row="${rowKey}"][data-mg-field="rpm"]`;
  const rpmInput = page.locator(rpmSel);
  check('rpm in more panel', await rpmInput.count() === 1);
  await rpmInput.fill('777');
  await page.waitForTimeout(200);
  check('rpm input colored after edit', await rpmInput.evaluate(el => el.classList.contains('mg-f-changed')));
  const moreBtn = row0.locator('button.mg-more-btn');
  check('more button colored while open', await moreBtn.evaluate(el => el.classList.contains('mg-f-changed')));
  await moreBtn.click(); // close panel
  await page.waitForTimeout(200);
  check('more button stays colored when collapsed', await moreBtn.evaluate(el => el.classList.contains('mg-f-changed')));

  // 8) sticky coloring across collapse/expand: bar + badge while collapsed.
  await page.click('tr.mg-group >> nth=0 >> td');
  await page.waitForTimeout(200);
  const groupBarCls = await page.$eval('tr.mg-group >> nth=0', el => el.className);
  check('group bar colored when collapsed', /mg-group-(dirty|fresh|dying)/.test(groupBarCls));
  const badge = await page.$eval('tr.mg-group >> nth=0', el => el.querySelector('.mg-dirty-badge')?.textContent || '');
  check('dirty badge shows count', badge === '1');
  await page.click('tr.mg-group >> nth=0 >> td');
  await page.waitForSelector('tr.mg-row');
  // re-open the more panel to check the rpm color persisted
  await row0.locator('button.mg-more-btn').click();
  await page.waitForTimeout(200);
  const rpmInput2 = page.locator(rpmSel);
  check('rpm still colored after collapse/expand', await rpmInput2.evaluate(el => el.classList.contains('mg-f-changed')));

  // 9) inline edit: api_base fill → input colored; toolbar + preview.
  const apiBaseInput = row0.locator('[data-mg-field="api_base"]');
  const origBase = await apiBaseInput.inputValue();
  await apiBaseInput.fill(origBase + 'x');
  check('api_base input colored', await apiBaseInput.evaluate(el => el.classList.contains('mg-f-changed')));
  const changesTxt = await page.$eval('#mg-changes', el => el.textContent);
  check('toolbar shows pending changes', /1/.test(changesTxt));
  await page.click('#mg-preview');
  await page.waitForSelector('#mg-overlay', { timeout: 5000 });
  const overlayTxt = await page.$eval('#mg-overlay', el => el.textContent);
  check('preview lists rpm diff', overlayTxt.includes('rpm'));
  check('preview lists api_base diff', overlayTxt.includes('api_base'));
  await page.click('#mg-overlay-cancel');

  // 10) discard all — colors, banner and more-hint cleared.
  await page.click('#mg-discard');
  await page.waitForTimeout(300);
  const clsAfterDiscard = await page.$eval('tr.mg-group >> nth=0', el => el.className);
  check('group bar cleared after discard', !/mg-group-(dirty|fresh|dying)/.test(clsAfterDiscard));
  check('banner cleared after discard', await page.$eval('#mg-banner', el => el.hidden) === true);
  const moreBtn2 = row0.locator('button.mg-more-btn');
  check('more button cleared after discard', await moreBtn2.evaluate(el => !el.classList.contains('mg-f-changed')));
  const commitDisabled = await page.$eval('#mg-commit', el => el.disabled);
  check('commit disabled when clean', commitDisabled === true);

  // 10b) new-model inline naming: + 新模型 → unnamed bar with input → type → group named.
  await page.click('#mg-add-model');
  await page.waitForSelector('tr.mg-group .mg-name-input', { timeout: 5000 });
  const nameInp = page.locator('tr.mg-group .mg-name-input');
  check('unnamed bar shows name input', await nameInp.count() === 1);
  check('name input auto-focused', await nameInp.evaluate(el => document.activeElement === el));
  await nameInp.fill('verify-tmp-model-x');
  await nameInp.evaluate(el => el.blur());
  await page.waitForTimeout(250);
  const namedBar = await page.$$eval('tr.mg-group', els => els.some(el => el.querySelector('.model-name')?.textContent.includes('verify-tmp-model-x')));
  check('group renamed after typing', namedBar);
  // rows inherit: open the first row under the renamed bar, read its more-panel model_name
  const tmpMoreBtn = await page.evaluateHandle(() => {
    const bar = Array.from(document.querySelectorAll('tr.mg-group')).find(el => el.textContent.includes('verify-tmp-model-x'));
    let sib = bar?.nextElementSibling;
    while (sib && !sib.classList.contains('mg-row')) sib = sib.nextElementSibling;
    return sib?.querySelector('button[data-mg-act="more"]');
  });
  await tmpMoreBtn.asElement().click();
  await page.waitForSelector('tr.mg-more');
  const tmpKey = await page.evaluate(() => {
    const bar = Array.from(document.querySelectorAll('tr.mg-group')).find(el => el.textContent.includes('verify-tmp-model-x'));
    let sib = bar?.nextElementSibling;
    while (sib && !sib.classList.contains('mg-row')) sib = sib.nextElementSibling;
    return sib?.querySelector('[data-mg-row]')?.dataset.mgRow;
  });
  const mnVal = await page.$eval(`tr.mg-more [data-mg-row="${tmpKey}"][data-mg-field="model_name"]`, el => el.value);
  check('rows inherit typed name', mnVal === 'verify-tmp-model-x');
  const tmpMoreBtn2 = await page.evaluateHandle(() => {
    const bar = Array.from(document.querySelectorAll('tr.mg-group')).find(el => el.textContent.includes('verify-tmp-model-x'));
    let sib = bar?.nextElementSibling;
    while (sib && !sib.classList.contains('mg-row')) sib = sib.nextElementSibling;
    return sib?.querySelector('button[data-mg-act="more"]');
  });
  await tmpMoreBtn2.asElement().click();
  await page.click('#mg-discard');
  await page.waitForTimeout(300);
  const tmpGone = await page.$$eval('tr.mg-group', els => !els.some(el => el.textContent.includes('verify-tmp-model-x')));
  check('tmp named group discarded', tmpGone);

  // 11) real atomic commit round-trip: edit rpm + commit + verify persisted.
  const rpmOpen = await page.$(rpmSel);
  if (!rpmOpen) {
    await row0.locator('button.mg-more-btn').click();
    await page.waitForTimeout(200);
  }
  const rpmInput3 = page.locator(rpmSel);
  const baseRpm = await rpmInput3.inputValue();
  const newRpm = String((parseInt(baseRpm || '0', 10) || 100) + 11);
  await rpmInput3.fill(newRpm);
  await page.click('#mg-commit');
  await page.waitForSelector('#mg-overlay', { timeout: 5000 });
  await page.click('#mg-overlay-commit');
  await page.waitForFunction(() => {
    const b = document.getElementById('mg-changes');
    return b && (b.textContent.includes('No pending') || b.textContent.includes('暂无未提交'));
  }, { timeout: 10000 });
  check('commit landed and draft cleared', true);

  const persisted = await page.evaluate(async ({ k }) => {
    const res = await fetch('/dashboard/api/admin/models');
    const data = await res.json();
    const row = (data.models || []).find(m => String(m.id) === k);
    return row ? String(row.rpm) : null;
  }, { k: rowKey });
  check('rpm persisted on server', persisted === newRpm);

  // restore original value (leave DB as found).
  const rpmOpen2 = await page.$(rpmSel);
  if (!rpmOpen2) {
    await row0.locator('button.mg-more-btn').click();
    await page.waitForTimeout(200);
  }
  await page.locator(rpmSel).fill(baseRpm);
  await page.click('#mg-commit');
  await page.waitForSelector('#mg-overlay', { timeout: 5000 });
  await page.click('#mg-overlay-commit');
  await page.waitForTimeout(1500);
  const restored = await page.evaluate(async ({ k }) => {
    const res = await fetch('/dashboard/api/admin/models');
    const data = await res.json();
    const row = (data.models || []).find(m => String(m.id) === k);
    return row ? String(row.rpm) : null;
  }, { k: rowKey });
  check('rpm restored to original', restored === String(baseRpm));

  // 10c) model-level config modal: gear on the group bar → PUT
  // /admin/model-config round-trip (ratio 7 → persisted → restored).
  const mcGroup = await page.evaluate(() => {
    const bar = Array.from(document.querySelectorAll('tr.mg-group'))
      .find(el => el.dataset.mgGroup && el.dataset.mgGroup !== '*' && el.querySelector('.mg-cfg-btn'));
    return bar ? bar.dataset.mgGroup : null;
  });
  check('editable non-wildcard group exists', !!mcGroup);
  if (mcGroup) {
    const cfgBefore = await page.evaluate(async (n) => {
      const data = await (await fetch('/dashboard/api/admin/models')).json();
      return (data.model_configs || []).find(c => c.model_name === n) || null;
    }, mcGroup);
    const origRatio = cfgBefore && cfgBefore.quota_count_ratio != null ? String(cfgBefore.quota_count_ratio) : '';
    const origVis = (cfgBefore && cfgBefore.visibility) || 'normal';
    const openGear = (n) => page.evaluate((name) => {
      const bar = Array.from(document.querySelectorAll('tr.mg-group')).find(el => el.dataset.mgGroup === name);
      bar.querySelector('.mg-cfg-btn').click();
    }, n);
    await openGear(mcGroup);
    await page.waitForSelector('#mg-mc-visibility', { timeout: 5000 });
    check('modal shows current visibility', await page.$eval('#mg-mc-visibility', el => el.value) === origVis);
    const shownRatio = await page.$eval('#mg-mc-ratio', el => el.value);
    check('modal shows current ratio', origRatio === '' ? shownRatio !== '' : shownRatio === origRatio);
    await page.fill('#mg-mc-ratio', '7');
    await page.click('#mg-mc-save');
    await page.waitForFunction(() => document.getElementById('modal-overlay').classList.contains('hidden'), { timeout: 8000 });
    const cfgAfter = await page.evaluate(async (n) => {
      const data = await (await fetch('/dashboard/api/admin/models')).json();
      return (data.model_configs || []).find(c => c.model_name === n) || null;
    }, mcGroup);
    check('model-config ratio persisted (7)', !!cfgAfter && Number(cfgAfter.quota_count_ratio) === 7);
    check('model-config visibility untouched', !!cfgAfter && (cfgAfter.visibility || 'normal') === origVis);
    // restore original ratio ('' clears → null → default 1).
    await openGear(mcGroup);
    await page.waitForSelector('#mg-mc-ratio', { timeout: 5000 });
    await page.fill('#mg-mc-ratio', origRatio);
    await page.click('#mg-mc-save');
    await page.waitForFunction(() => document.getElementById('modal-overlay').classList.contains('hidden'), { timeout: 8000 });
    const cfgRestored = await page.evaluate(async (n) => {
      const data = await (await fetch('/dashboard/api/admin/models')).json();
      return (data.model_configs || []).find(c => c.model_name === n) || null;
    }, mcGroup);
    const beforeRatio = cfgBefore ? cfgBefore.quota_count_ratio : null;
    check('model-config ratio restored', cfgRestored ? cfgRestored.quota_count_ratio == beforeRatio : cfgBefore === null);
  }

  // 10d) visibility badges on group bars (conditional: only assertable when
  // at least one non-normal model config exists on this gateway).
  const nonNormalNames = await page.evaluate(async () => {
    const data = await (await fetch('/dashboard/api/admin/models')).json();
    return (data.model_configs || [])
      .filter(c => c.visibility && c.visibility !== 'normal').map(c => c.model_name);
  });
  if (nonNormalNames.length) {
    const bars = await page.$$eval('tr.mg-group', els => els.map(el => ({
      g: el.dataset.mgGroup,
      badge: !!el.querySelector('.public-model-badge, .private-model-badge'),
    })));
    check('visibility badges on group bars',
      nonNormalNames.every(n => bars.some(b => b.g === n && b.badge)));
  } else {
    check('visibility badges on group bars (no non-normal configs)', true);
  }

  // 12) deploy modal: model-level fields removed (display-only hide).
  await page.click('#models-subtabs button[data-mpage="deployments"]');
  await page.waitForSelector('#models-table-wrap table', { timeout: 8000 });
  const firstModelId = await page.$eval('#models-table-wrap button[onclick*="_editModel"]', el => el.getAttribute('onclick').match(/'([^']+)'/)[1]);
  await page.evaluate((id) => window._editModel(id), firstModelId);
  await page.waitForSelector('#m-model-provider', { timeout: 5000 });
  check('aws card removed from modal', await page.$('#m-model-aws-card') === null);
  check('api_version removed from modal', await page.$('#m-model-api-version') === null);
  check('visibility removed from deploy modal', await page.$('#m-model-visibility') === null);
  check('cost_template removed from deploy modal', await page.$('#m-model-cost-template') === null);
  check('quota ratio removed from deploy modal', await page.$('#m-model-ratio') === null);
  await page.evaluate(() => window.hideModal ? window.hideModal() : document.querySelector('.modal-overlay')?.click());
  await page.waitForTimeout(300);

  // 13) topology: third subtab, canvas rendered in place (no popup).
  await page.click('#models-subtabs button[data-mpage="topology"]');
  await page.waitForSelector('#models-topology-pane:not([hidden])', { timeout: 8000 });
  check('manage pane hidden while topology active', await page.$eval('#models-manage-pane', el => el.hidden) === true);
  await page.waitForSelector('#models-topology-pane .mg-topo-inner .mg-topo-node', { timeout: 8000 });
  check('no popup box (embedded pane)', await page.$('.mg-topo-box') === null);
  check('no close button (no popup)', await page.$('#mg-topo-close') === null);
  const rootCnt = await page.$$eval('#models-topology-pane .mg-topo-node.mg-topo-root', els => els.length);
  check('topo root node rendered', rootCnt === 1);
  const modelCnt = await page.$$eval('#models-topology-pane .mg-topo-node.mg-topo-model', els => els.length);
  check('topo model nodes rendered', modelCnt >= 1);
  const instCnt = await page.$$eval('#models-topology-pane .mg-topo-node.mg-topo-inst', els => els.length);
  check('topo instance nodes rendered', instCnt >= modelCnt);
  const topoVendorImgs = await page.$$eval('#models-topology-pane .mg-topo-node.mg-topo-model .vendor-logo', els => els.length);
  check('topo model nodes have vendor icons', topoVendorImgs === modelCnt);
  const edgeCnt = await page.$$eval('#models-topology-pane path.mg-topo-e', els => els.length);
  check('deploy edges rendered', edgeCnt >= modelCnt + instCnt);
  // base_url line: every instance shows it, capped at 30 chars; truncated
  // ones carry the full URL in the hover title (and only those).
  const urlAudit = await page.$$eval('#models-topology-pane .mg-topo-iurl', els => els.map(el => ({
    text: el.textContent,
    title: el.getAttribute('title') || null,
  })));
  check('instance nodes show base_url', urlAudit.length === instCnt && urlAudit.every(u => u.text.length > 0));
  check('base_url capped at 30 chars', urlAudit.every(u => u.text.length <= 30));
  check('base_url title only when truncated', urlAudit.every(u =>
    u.text.endsWith('…') ? (u.title && u.title.startsWith(u.text.slice(0, -1))) : u.title === null));
  const truncCnt = urlAudit.filter(u => u.text.endsWith('…')).length;
  check('truncation exercised in test env', truncCnt >= 1);
  // wheel zoom around a point changes scale + pct readout
  const beforeT = await page.$eval('#mg-topo-inner', el => el.style.transform);
  await page.mouse.move(700, 500);
  await page.mouse.wheel(0, -400);
  await page.waitForTimeout(200);
  const afterT = await page.$eval('#mg-topo-inner', el => el.style.transform);
  const pctTxt = await page.$eval('#mg-topo-pct', el => el.textContent);
  check('wheel zoom changes transform', beforeT !== afterT && /\d+%/.test(pctTxt));
  await page.click('#mg-topo-fit');
  await page.waitForTimeout(200);
  const fitT = await page.$eval('#mg-topo-inner', el => el.style.transform);
  check('fit resets transform', fitT !== afterT);
  // pan: drag canvas
  const panBefore = await page.$eval('#mg-topo-inner', el => el.style.transform);
  await page.mouse.move(700, 500);
  await page.mouse.down();
  await page.mouse.move(850, 580, { steps: 5 });
  await page.mouse.up();
  await page.waitForTimeout(150);
  const panAfter = await page.$eval('#mg-topo-inner', el => el.style.transform);
  check('drag pan moves view', panBefore !== panAfter);
  await page.click('#models-subtabs button[data-mpage="manage"]');
  await page.waitForTimeout(600);
  check('topology pane hidden after switch back', await page.$eval('#models-topology-pane', el => el.hidden) === true);

  // 14) CSV export: header shape, row count, api_key column empty.
  const [download] = await Promise.all([
    page.waitForEvent('download', { timeout: 8000 }),
    page.click('#mg-export-csv'),
  ]);
  const csvPath = await download.path();
  const fs = require('fs');
  let csv = fs.readFileSync(csvPath, 'utf8');
  if (csv.charCodeAt(0) === 0xFEFF) csv = csv.slice(1);
  const csvLines = csv.split(/\r?\n/).filter(l => l.trim() !== '');
  check('csv header shape', csvLines[0].startsWith('model_name,deployment_id,deployment_model,api_base,api_key,enabled,'));
  function parseCsvLine(line) {
    const out = []; let f = '', q = false;
    for (let i = 0; i < line.length; i++) {
      const c = line[i];
      if (q) { if (c === '"') { if (line[i + 1] === '"') { f += '"'; i++; } else q = false; } else f += c; }
      else if (c === '"') q = true;
      else if (c === ',') { out.push(f); f = ''; }
      else f += c;
    }
    out.push(f);
    return out;
  }
  const headerCols = parseCsvLine(csvLines[0]);
  check('csv has 16 columns', headerCols.length === 16);
  check('csv drops model-level columns', !headerCols.includes('quota_count_ratio')
    && !headerCols.includes('visibility') && !headerCols.includes('allowed_teams'));
  const csvRows = csvLines.slice(1).map(parseCsvLine);
  const serverRows = await page.evaluate(async () =>
    (await (await fetch('/dashboard/api/admin/models')).json()).models || []);
  check('csv row count matches server', csvRows.length === serverRows.length);
  check('csv api_key column empty', csvRows.every(r => r[4] === ''));
  check('csv deployment_id non-empty', csvRows.every(r => r[1] !== ''));
  check('csv deployment_model filled', csvRows.every(r => r[2] !== ''));

  // 15) CSV import: delete-one + add-one → 防呆 dialog lists the deletion →
  // cancel keeps state → confirm applies → server verified.
  const dropIdx = csvRows.findIndex(r => r[1] === 'glm-5.3-flash');
  const useIdx = dropIdx >= 0 ? dropIdx : csvRows.length - 1;
  const droppedDep = csvRows[useIdx][1];
  const modified = csvLines[0] + '\r\n'
    + csvLines.slice(1).filter((_, i) => i !== useIdx).join('\r\n')
    + '\r\nverify-csv-model,verify-csv-dep-1,openai/verify-csv-m,http://127.0.0.1:9/v1,,true,50,100,0.5,64,4096,per_node,false,false,{},';
  fs.writeFileSync('/tmp/mg-import-mod.csv', '﻿' + modified + '\r\n', 'utf8');

  await page.setInputFiles('#mg-import-file', '/tmp/mg-import-mod.csv');
  await page.waitForSelector('#mg-import-go', { timeout: 5000 });
  const dlgTxt = await page.$eval('#mg-overlay', el => el.textContent);
  check('import dialog lists deleted deployment', dlgTxt.includes(droppedDep));
  check('import dialog warns deletion', /将被删除|will be DELETED/.test(dlgTxt));
  check('import dialog counts 1 new 1 del', /更新 0|0 updated/.test(dlgTxt));
  check('import dialog has no unknown-column note', !/Unknown columns ignored|忽略未知列/.test(dlgTxt));
  await page.click('#mg-import-cancel');
  await page.waitForTimeout(300);
  const afterCancel = await page.evaluate(async () =>
    (await (await fetch('/dashboard/api/admin/models')).json()).models || []);
  check('cancel keeps server state', afterCancel.length === serverRows.length
    && !afterCancel.some(m => m.deployment_id === 'verify-csv-dep-1'));

  await page.setInputFiles('#mg-import-file', '/tmp/mg-import-mod.csv');
  await page.waitForSelector('#mg-import-go', { timeout: 5000 });
  await page.click('#mg-import-go');
  await page.waitForFunction(() => !document.getElementById('mg-overlay'), { timeout: 10000 });
  await page.waitForTimeout(1000);
  const afterImport = await page.evaluate(async () =>
    (await (await fetch('/dashboard/api/admin/models')).json()).models || []);
  const created = afterImport.find(m => m.deployment_id === 'verify-csv-dep-1');
  check('import created csv row', !!created && created.model_name === 'verify-csv-model'
    && created.litellm_model === 'openai/verify-csv-m' && Number(created.rpm) === 50);
  check('import deleted absent deployment', !afterImport.some(m => m.deployment_id === droppedDep));
  check('import kept untouched deployments', afterImport.filter(m => m.deployment_id && m.deployment_id !== 'verify-csv-dep-1').length === serverRows.length - 1);

  // 15b) legacy CSV: litellm_model header + stray model-level column →
  // litellm_model recognized as deployment_model, visibility listed as
  // ignored, model-level value never reaches the model-config table.
  // Built on the post-15 set (dropped deployment still absent) so the
  // cleanup below can restore the original in one pass.
  const legacyHeader = headerCols.map(h => h === 'deployment_model' ? 'litellm_model' : h).join(',') + ',visibility';
  const legacyCsv = legacyHeader + '\r\n'
    + csvLines.slice(1).filter((_, i) => i !== useIdx).join('\r\n')
    + '\r\nverify-csv-legacy,verify-csv-dep-2,openai/verify-csv-m2,http://127.0.0.1:9/v1,,true,77,,,,,,,false,false,{},,private';
  fs.writeFileSync('/tmp/mg-import-legacy.csv', '﻿' + legacyCsv + '\r\n', 'utf8');
  await page.setInputFiles('#mg-import-file', '/tmp/mg-import-legacy.csv');
  await page.waitForSelector('#mg-import-go', { timeout: 5000 });
  const dlgTxt2 = await page.$eval('#mg-overlay', el => el.textContent);
  check('legacy import lists visibility as ignored', /Unknown columns ignored|忽略未知列/.test(dlgTxt2) && dlgTxt2.includes('visibility'));
  check('legacy litellm_model not treated as unknown', !dlgTxt2.includes('litellm_model'));
  check('legacy import warns deletion of dep-1', dlgTxt2.includes('verify-csv-dep-1'));
  await page.click('#mg-import-go');
  await page.waitForFunction(() => !document.getElementById('mg-overlay'), { timeout: 10000 });
  await page.waitForTimeout(1000);
  const afterLegacy = await page.evaluate(async () =>
    (await (await fetch('/dashboard/api/admin/models')).json()).models || []);
  const legacyRow = afterLegacy.find(m => m.deployment_id === 'verify-csv-dep-2');
  check('legacy import created row', !!legacyRow && legacyRow.litellm_model === 'openai/verify-csv-m2'
    && Number(legacyRow.rpm) === 77);
  check('legacy import deleted dep-1', !afterLegacy.some(m => m.deployment_id === 'verify-csv-dep-1'));
  const legacyCfg = await page.evaluate(async () => {
    const data = await (await fetch('/dashboard/api/admin/models')).json();
    return (data.model_configs || []).find(c => c.model_name === 'verify-csv-legacy') || null;
  });
  check('csv import leaves no model-config row', legacyCfg === null);

  // cleanup: CSV carries no secrets, so re-import cannot restore api_key —
  // rebuild the dropped deployment from its ORIGINAL server row via
  // batch-commit (model-level fields no longer part of the create body) and
  // delete the two verify rows the imports created.
  const origRow = serverRows.find(m => m.deployment_id === droppedDep);
  const delTargets = await page.evaluate(async () => {
    const rows = (await (await fetch('/dashboard/api/admin/models')).json()).models || [];
    return rows.filter(m => ['verify-csv-dep-1', 'verify-csv-dep-2'].includes(m.deployment_id))
      .map(m => ({ id: m.id, base_updated_at: m.updated_at }));
  });
  const cleanupStatus = await page.evaluate(async ({ orig, deletes }) => {
    const body = {
      updates: [],
      creates: [{
        model_name: orig.model_name, litellm_model: orig.litellm_model,
        api_key: orig.api_key, api_key_env: !!orig.api_key_env, api_base: orig.api_base,
        api_version: orig.api_version, aws_region_name: orig.aws_region_name,
        aws_access_key_id: orig.aws_access_key_id, aws_secret_access_key: orig.aws_secret_access_key,
        rpm: orig.rpm, tpm: orig.tpm, timeout: orig.timeout || 1200,
        headers: orig.headers || {}, request_defaults: orig.request_defaults || undefined,
        temperature: orig.temperature, max_tokens: orig.max_tokens,
        enabled: orig.enabled !== false, deployment_id: orig.deployment_id,
        max_inflight_queue_len: orig.max_inflight_queue_len, inflight_scope: orig.inflight_scope,
        max_context_len: orig.max_context_len, max_context_tokens: orig.max_context_tokens,
        client_type_header: !!orig.client_type_header, serve_not_match: !!orig.serve_not_match,
        model_info: orig.model_info,
      }],
      deletes,
    };
    const res = await fetch('/dashboard/api/admin/models/batch-commit', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    return res.status;
  }, { orig: origRow, deletes: delTargets });
  check('cleanup commit ok', cleanupStatus === 200);
  await page.waitForTimeout(800);
  const finalRows = await page.evaluate(async () =>
    (await (await fetch('/dashboard/api/admin/models')).json()).models || []);
  check('cleanup restores original set', finalRows.length === serverRows.length
    && finalRows.some(m => m.deployment_id === droppedDep)
    && !finalRows.some(m => m.deployment_id === 'verify-csv-dep-1')
    && !finalRows.some(m => m.deployment_id === 'verify-csv-dep-2'));

  console.log(results.join('\n'));
  if (errors.length) console.log('\nERRORS:\n' + errors.join('\n'));
  await browser.close();
})().catch(async (e) => {
  console.error('FATAL', e.message);
  console.log('results so far:\n' + results.join('\n'));
  try { await pageRef.screenshot({ path: 'docs/verify-mg-fail.png' }); } catch {}
  process.exit(1);
});
