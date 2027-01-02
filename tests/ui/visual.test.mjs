// Visual and layout checks of the real UI in Chromium. Run through run_ui.py
// (it sets up the server and the 'shop' project's cards). Changes nothing on
// the server: states that need data the server doesn't have (paused, a held
// crow, CPU and memory samples, per-sandbox session lists) are made by
// editing /api/cm/state on its way to the page; the one-copy states (the
// usual project, one crow) hide shop's second crow from /api/cm/projects.
//
// Every state is shot at 1440×900, 1280×800 (desktop states) and 390×844
// (phone states), with the system in light and in dark. Checked in each:
// no text overflows or is clipped (scrollers excepted), no sideways page
// scroll, text contrast ≥ 4.5:1 (3:1 for large text), all three columns
// shown at 1280 and up, no page errors, nothing fetched from the internet;
// and in some states every ⓘ is hovered and focused, its tooltip fully on
// screen and unclipped.
import { createRequire } from 'node:module';
import { existsSync, mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const PW = process.env.PW_DIR || process.cwd();
const { chromium } = createRequire(PW + '/package.json')('playwright');
const LIBS = PW + '/.browser-libs/root/';
const env = { ...process.env };
if (existsSync(LIBS)) env.LD_LIBRARY_PATH = [LIBS + 'usr/lib/x86_64-linux-gnu', LIBS + 'lib/x86_64-linux-gnu', env.LD_LIBRARY_PATH].filter(Boolean).join(':');
if (existsSync(PW + '/.browser-libs/fonts.conf')) env.FONTCONFIG_FILE = PW + '/.browser-libs/fonts.conf';

const BASE = process.env.SY_URL, TOKEN = process.env.SY_TOKEN, IDS = JSON.parse(process.env.SY_IDS), SHOTS = process.env.SY_SHOTS;
const ONLY = process.env.ONLY ? new RegExp(process.env.ONLY) : null;
mkdirSync(join(SHOTS, 'tips'), { recursive: true });

const results = [], fails = [];
const check = (name, ok, detail = '') => { results.push(!!ok); if (!ok) { fails.push(`${name} — ${detail}`); console.log(`  FAIL  ${name} — ${String(detail).slice(0, 700)}`); } };

// ── what the server doesn't send yet, added to /api/cm/state ─────────────
const AUG = {
  // CPU and memory samples, per-sandbox session lists (one opened by hand), a sandbox cap per crow.
  metrics: s => {
    s.workspaces.forEach((w, wi) => {
      w.max_sandboxes = wi === 0 ? 3 : 2; w.growing = false;
      w.agents.forEach((a, ai) => {
        const mine = s.tasks.filter(t => t.sandbox === a.sandbox && ['planning', 'building'].includes(t.status));
        a.cpu_pct = [64, 21, 8][(wi + ai) % 3]; a.mem_used_gb = 1.4 + mine.length * 0.6; a.mem_total_gb = 4; a.sampled_at = new Date().toISOString();
        a.max_sessions = w.max_sessions; a.auto = ai > 0; a.idle_since = null;
        a.sessions = mine.map(t => ({ kind: t.status === 'planning' ? 'plan' : !t.phase ? 'manual' : t.phase, task: t.id, title: t.title, stage: null, mode: t.mode, since: t.updated_at, folder: null }));
        if (wi === 0 && ai === 0) a.sessions.push({ kind: 'external', task: null, title: null, stage: null, mode: null, since: new Date(Date.now() - 9 * 60000).toISOString(), folder: '~/crow-1/docs' });
      });
    });
    const first = s.workspaces.find(w => w.id === 'shop');
    if (first) first.growing = true;
  },
  paused: s => { s.paused = true; },
  held: s => { const w = s.workspaces.find(x => x.id === 'shop-c2'); if (w) w.held = true; },
  sbx: s => { s.sbx_error = 'sbx stopped answering (the daemon was upgraded): run `sbx daemon restart`, then reload.'; },
};
// Edits to /api/cm/projects.
const PAUG = {
  onecopy: p => { p.workspaces = p.workspaces.filter(w => w.id !== 'shop-c2'); },
};
// What the fleet must say: one crow → no crow level; two → "Copy N · separate clones".
const fleetText = p => p.evaluate(() => (document.querySelector('#fleet') || {}).textContent || '');
const ONE_COPY = async p => { const f = await fleetText(p); return [['one copy: project → sandboxes, no crow level', await p.locator('#fleet .crow.solo').count() === 1 && !/Copy \d|(^|[^\w-])crows?([^\w-]|$)/i.test(f), f.slice(0, 300)]]; };
const TWO_COPIES = async p => { const f = await fleetText(p); return [['two copies: "Copy 1/2 · separate clones"', /Copy 1\s*· separate clones/.test(f) && /Copy 2\s*· separate clones/.test(f) && await p.locator('#fleet .crow.solo').count() === 0, f.slice(0, 300)]]; };
const RUNNING = async p => { const h = await p.evaluate(() => [...document.querySelectorAll('#sess .colhead h2, #sess .stab')].map(e => e.textContent)); return [['the Running column reads in plain words', h[0] === 'Running' && h.slice(1).every(x => /^(Planning|Building|Checks|Reviewing|Answering|Your terminal) #\w{4}$|^Your session( \(.+\))?$/.test(x)), h.join(' | ')]]; };

const card = id => async p => {
  const sel = `#board [data-card="${id}"]`;
  if (await p.locator(sel).isVisible()) await p.click(sel); else await p.evaluate(i => window.CM.select(i), id);
  await p.waitForSelector('#drawer #card-title');
};
const click = sel => async p => { await p.click(sel); };
const wait = sel => async p => { await p.waitForSelector(sel, { timeout: 15000 }); };
const DESKTOP = {
  'board': { steps: [], expect: [TWO_COPIES, RUNNING] },
  'board-one-copy': { paug: ['onecopy'], aug: ['metrics'], steps: [], expect: [ONE_COPY, RUNNING] },
  'board-metrics': { aug: ['metrics'], steps: [], expect: [TWO_COPIES, RUNNING] },
  'held': { aug: ['metrics', 'held'], steps: [] },
  'paused': { aug: ['paused', 'sbx'], steps: [] },
  'card-approve': { steps: [card(IDS.v_approve), wait('#approval')] },
  'card-approve-manual': { steps: [card(IDS.v_approve), wait('#approval'), click('#approval .mode[data-v=manual]'), click('#models summary')] },
  'card-question': { steps: [card(IDS.v_question), wait('#question')] },
  'card-secrets': { steps: [card(IDS.v_leak), wait('#question')] },
  'card-ready': { steps: [card(IDS.v_ready), wait('#ready'), wait('#diff')] },
  'card-ready-terraform': { steps: [card(IDS.v_tf), wait('#ready #tf-note'), wait('#diff')] },
  'card-pushed': { steps: [card(IDS.v_pushed), wait('#ready')] },
  'card-done': { steps: [card(IDS.v_done), wait('#feed .ev')] },
  'card-manual': { steps: [card(IDS.v_manual), wait('#driving')] },
  'card-after-session': { steps: [card(IDS.v_after), wait('#question')] },
  'card-after-session-ready': { steps: [card(IDS.v_after_ready), wait('#ready')] },
  'card-building': { steps: [card(IDS.v_build), wait('#feed .ev')] },
  'card-building-raw': { steps: [card(IDS.v_build), wait('#feed .ev'), click('#act-more summary'), click('#raw')] },
  'card-planning': { steps: [card(IDS.v_plan), wait('#feed .ev')] },
  'card-failed': { steps: [card(IDS.v_failed)] },
  'card-details': { steps: [card(IDS.v_backlog), wait('#card-edit')] },
  'card-plan-tab': { steps: [card(IDS.v_ready), click('#tab-plan')] },
  'master': { steps: [click('#master-open'), wait('#master-chat')] },
  'sessions-1': { steps: [click('#layout-1')] },
  'sessions-2x2': { steps: [click('#layout-4')] },
  'sessions-wide': { steps: [click('#sfocus')] },
  'collapsed': { aug: ['metrics'], steps: [click('#lcol'), click('#rcol')] },
  'done-open': { steps: [click('#lane-open-done')] },
  'add-project': { steps: [click('#add-btn'), wait('dialog#add[open]'), click('[data-act=add-kind][data-kind=import]')] },
};
const PHONE = {
  'p-board': { steps: [] },
  'p-fleet': { steps: [click('#ptab-fleet')] },
  'p-fleet-metrics': { aug: ['metrics', 'held'], steps: [click('#ptab-fleet')] },
  'p-fleet-one-copy': { paug: ['onecopy'], aug: ['metrics'], steps: [click('#ptab-fleet')], expect: [ONE_COPY] },
  'p-sessions': { steps: [click('#ptab-sess')] },
  'p-card-question': { steps: [card(IDS.v_question), wait('#question')] },
  'p-card-after-session': { steps: [card(IDS.v_after), wait('#question')] },
  'p-card-approve': { steps: [click('.phonecols [data-v=todo]'), card(IDS.v_approve), wait('#approval')] },
  'p-done': { steps: [click('.phonecols [data-v=done]')] },
  'p-paused': { aug: ['paused'], steps: [] },
  'p-master': { steps: [click('#ptab-fleet'), click('#master-open'), wait('#master-chat')] },
};
const TIP_STATES = new Set(['board', 'board-one-copy', 'board-metrics', 'held', 'card-approve-manual', 'card-manual', 'sessions-1', 'p-board', 'p-fleet-metrics', 'p-sessions', 'p-fleet-one-copy', 'p-card-approve', 'collapsed']);
const NO_THREE = new Set(['collapsed', 'sessions-2x2', 'sessions-wide', 'sessions-1']);
const VIEWPORTS = [{ name: '1440', width: 1440, height: 900, states: DESKTOP }, { name: '1280', width: 1280, height: 800, states: DESKTOP }, { name: '390', width: 390, height: 844, states: PHONE }];

// ── in-page checks ───────────────────────────────────────────────────────
function pageChecks() {
  const out = { overflow: [], contrast: [], hscroll: false, cols: null };
  const parse = s => { const m = s.match(/rgba?\(([^)]+)\)/); if (!m) return null; const p = m[1].split(/[ ,/]+/).filter(Boolean).map(Number); return { r: p[0], g: p[1], b: p[2], a: p.length > 3 ? p[3] : 1 }; };
  const lum = c => { const f = v => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }; return 0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b); };
  const over = (top, bot) => ({ r: top.r * top.a + bot.r * (1 - top.a), g: top.g * top.a + bot.g * (1 - top.a), b: top.b * top.a + bot.b * (1 - top.a), a: 1 });
  const bgOf = el => { const stack = []; for (let a = el; a; a = a.parentElement) { const c = parse(getComputedStyle(a).backgroundColor); if (c && c.a > 0) { stack.push(c); if (c.a >= 1) break; } } let base = { r: 255, g: 255, b: 255, a: 1 }; for (let i = stack.length - 1; i >= 0; i--) base = over(stack[i], base); return base; };
  const desc = el => { const t = (el.textContent || el.value || '').trim().replace(/\s+/g, ' ').slice(0, 50); return `<${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''}${el.className && typeof el.className === 'string' ? '.' + el.className.trim().split(/\s+/).join('.') : ''}> "${t}"`; };
  const tipEl = document.getElementById('tip');
  const dlg = document.querySelector('dialog[open]');
  for (const el of document.querySelectorAll('body *')) {
    if (el === tipEl && !tipEl.classList.contains('on')) continue;
    if (el.closest('svg') || el.closest('.xterm') || (el.closest('details:not([open])') && !el.closest('summary')) || ['SCRIPT', 'STYLE', 'OPTION'].includes(el.tagName)) continue;
    if (dlg && !dlg.contains(el) && el !== tipEl && !tipEl.contains(el)) continue; // behind a modal dialog
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden') continue;
    const hasText = [...el.childNodes].some(n => n.nodeType === 3 && n.textContent.trim()) || (el.tagName === 'TEXTAREA' && el.value) || (el.tagName === 'INPUT' && el.value) || el.tagName === 'SELECT';
    if (!hasText) continue;
    const r = el.getBoundingClientRect(); if (r.width === 0 && r.height === 0) continue;
    const scroller = /(auto|scroll)/.test(cs.overflowX + cs.overflowY);
    if (!scroller && !['TEXTAREA', 'INPUT', 'SELECT'].includes(el.tagName) && cs.display !== 'inline') {
      if (el.scrollWidth > el.clientWidth + 1) out.overflow.push('text wider than its box (' + el.scrollWidth + '>' + el.clientWidth + '): ' + desc(el));
      // A line-clamped preview (e.g. a card's question) is cut on purpose when its full text is in a title.
      const clampOk = cs.webkitLineClamp !== 'none' && (el.closest('[title]')?.title || '').length >= (el.textContent || '').replace(/[\u201c\u201d\u2026]/g, '').trim().length - 1;
      if (cs.overflowY !== 'visible' && el.scrollHeight > el.clientHeight + 1 && !clampOk) out.overflow.push('text taller than its clipped box: ' + desc(el));
    }
    if (el.tagName === 'SELECT' && el.scrollWidth > el.clientWidth + 1) out.overflow.push('select text cut: ' + desc(el));
    if (cs.textOverflow === 'ellipsis' && el.scrollWidth > el.clientWidth + 1) out.overflow.push('ellipsis cuts text: ' + desc(el));
    // Clipped by an ancestor?
    const vis = { l: r.left, t: r.top, r: r.right, b: r.bottom }; let gone = false, clipped = false;
    for (let a = el.parentElement; a && a !== document.documentElement; a = a.parentElement) {
      const acs = getComputedStyle(a); const ar = a.getBoundingClientRect();
      const cx = /(hidden|clip)/.test(acs.overflowX), cy = /(hidden|clip)/.test(acs.overflowY);
      const sx = /(auto|scroll)/.test(acs.overflowX), sy = /(auto|scroll)/.test(acs.overflowY);
      if (cx && (vis.l < ar.left - 1 || vis.r > ar.right + 1)) { out.overflow.push('clipped horizontally by ' + desc(a).slice(0, 60) + ': ' + desc(el)); clipped = true; break; }
      if (cy && (vis.t < ar.top - 1 || vis.b > ar.bottom + 1)) { out.overflow.push('clipped vertically by ' + desc(a).slice(0, 60) + ': ' + desc(el)); clipped = true; break; }
      if (sx) { vis.l = Math.max(vis.l, ar.left); vis.r = Math.min(vis.r, ar.right); }
      if (sy) { vis.t = Math.max(vis.t, ar.top); vis.b = Math.min(vis.b, ar.bottom); }
      if (vis.l >= vis.r || vis.t >= vis.b) { gone = true; break; }
    }
    if (gone || clipped) continue;
    // Not spilling out of the nearest boxes drawn around it (background or border).
    { let boxes = 0;
      for (let a = el.parentElement; a && a !== document.body && boxes < 3; a = a.parentElement) {
        const acs = getComputedStyle(a);
        if (/(auto|scroll)/.test(acs.overflowX + acs.overflowY)) break;
        const drawn = (parse(acs.backgroundColor) || { a: 0 }).a > 0 || parseFloat(acs.borderTopWidth) > 0 || parseFloat(acs.borderLeftWidth) > 0;
        if (!drawn) continue; boxes++;
        const ar = a.getBoundingClientRect();
        if (r.left < ar.left - 1 || r.right > ar.right + 1 || r.top < ar.top - 1 || r.bottom > ar.bottom + 1) { out.overflow.push('spills out of ' + desc(a).slice(0, 50) + ': ' + desc(el)); break; }
      } }
    if (r.right > innerWidth + 1 || r.left < -1) out.overflow.push('outside the viewport: ' + desc(el));
    // Contrast.
    if (el.disabled || el.closest('[disabled]') || el.closest('[aria-disabled=true]')) continue;
    const fg = parse(cs.color); if (!fg) continue;
    let op = 1; for (let a = el; a; a = a.parentElement) op *= +getComputedStyle(a).opacity;
    const bg = bgOf(el); const f = over({ ...fg, a: fg.a * op }, bg);
    const L1 = lum(f), L2 = lum(bg); const ratio = (Math.max(L1, L2) + 0.05) / (Math.min(L1, L2) + 0.05);
    const size = parseFloat(cs.fontSize), bold = +cs.fontWeight >= 700;
    const need = size >= 24 || (bold && size >= 18.66) ? 3 : 4.5;
    if (ratio < need) out.contrast.push(`${ratio.toFixed(2)}:1 < ${need} ${cs.color} on rgb(${bg.r | 0},${bg.g | 0},${bg.b | 0}): ${desc(el)}`);
  }
  out.hscroll = document.scrollingElement.scrollWidth > innerWidth + 1 || document.body.scrollWidth > innerWidth + 1;
  const w = id => { const e = document.getElementById(id); const r = e.getBoundingClientRect(); return { w: Math.round(r.width), l: Math.round(r.left), r: Math.round(r.right), shown: getComputedStyle(e).display !== 'none' }; };
  out.cols = { fleet: w('fleet'), board: w('board'), sess: w('sess') };
  return out;
}
function tipCheck() {
  const t = document.getElementById('tip');
  if (!t.classList.contains('on')) return { ok: false, why: 'tooltip not shown' };
  const r = t.getBoundingClientRect(); const bad = [];
  if (r.left < 0 || r.top < 0 || r.right > innerWidth || r.bottom > innerHeight) bad.push(`outside the viewport ${JSON.stringify({ l: r.left, t: r.top, r: r.right, b: r.bottom })}`);
  if (t.scrollWidth > t.clientWidth + 1 || t.scrollHeight > t.clientHeight + 1) bad.push('text overflows the tooltip');
  for (const el of [t, ...t.querySelectorAll('*')]) { const cs = getComputedStyle(el); if (cs.textOverflow === 'ellipsis' || (el.scrollWidth > el.clientWidth + 1 && cs.display !== 'inline')) bad.push('truncated inner text'); }
  for (let a = t.parentElement; a && a !== document.documentElement; a = a.parentElement) {
    const cs = getComputedStyle(a); if (/(hidden|clip|auto|scroll)/.test(cs.overflowX + cs.overflowY)) { const ar = a.getBoundingClientRect(); if (r.left < ar.left || r.right > ar.right || r.top < ar.top || r.bottom > ar.bottom) bad.push('clipped by ' + a.tagName + '.' + a.className); }
  }
  if ((t.textContent || '').trim().length < 30) bad.push('text too short: ' + t.textContent);
  return { ok: bad.length === 0, why: bad.join('; '), rect: { x: r.left, y: r.top, w: r.width, h: r.height } };
}

// SY_WEB_DIR: serve web/ from that folder instead of the server's built-in copy (no rebuild while working on the UI).
const WEB = process.env.SY_WEB_DIR;
async function webFromDisk(ctx) {
  const { readFileSync } = await import('node:fs');
  const mime = f => f.endsWith('.js') ? 'text/javascript' : f.endsWith('.css') ? 'text/css' : 'text/html';
  await ctx.route(/\/static\/[a-z.-]+\.(js|css)$/, r => { const f = new URL(r.request().url()).pathname.replace('/static/', ''); r.fulfill({ body: readFileSync(join(WEB, f)), contentType: mime(f) }); });
  await ctx.route(u => u.pathname === '/' && !u.search, async r => { const res = await r.fetch(); const html = await res.text(); r.fulfill({ response: res, body: /id="app"/.test(html) ? readFileSync(join(WEB, 'index.html'), 'utf8') : html }); });
}

const browser = await chromium.launch({ env, args: ['--disable-dev-shm-usage'] });
let shots = 0, tipsChecked = 0;
for (const vp of VIEWPORTS) {
  for (const theme of ['dark', 'light']) {
    const ctx = await browser.newContext({ viewport: { width: vp.width, height: vp.height }, colorScheme: theme });
    { const p = await ctx.newPage(); await p.goto(BASE + '/?token=' + encodeURIComponent(TOKEN)); await p.close(); }
    // Each state starts from the same place: the shop project, default layout and widths, and
    // the fleet and Running opened (a first visit folds them to rails; ui.test.mjs checks that).
    await ctx.addInitScript(pid => { for (const k of ['cm-layout', 'cm-theme', 'cm-wl', 'cm-wr']) localStorage.removeItem(k); localStorage.setItem('cm-project', pid); localStorage.setItem('cm-seen', '1'); localStorage.setItem('cm-lcol', 'open'); localStorage.setItem('cm-rcol', 'open'); }, IDS.v_project);
    if (WEB) await webFromDisk(ctx);
    for (const [state, spec] of Object.entries(vp.states)) {
      const tag = `${vp.name}-${theme}-${state}`;
      if (ONLY && !ONLY.test(tag)) continue;
      const page = await ctx.newPage();
      const errors = [], external = [];
      page.on('pageerror', e => errors.push(e.message));
      page.on('console', m => { if (m.type() === 'error' && !/status of (4\d\d|500)|Unexpected response code: 409/.test(m.text())) errors.push(m.text()); });
      page.on('request', r => { const u = new URL(r.url()); if (!['127.0.0.1', 'localhost'].includes(u.hostname) && /^(https?|wss?):$/.test(u.protocol)) external.push(r.url()); });
      if (spec.aug) await page.route('**/api/cm/state', async route => { const res = await route.fetch(); const j = await res.json(); for (const a of spec.aug) AUG[a](j); await route.fulfill({ response: res, json: j }); });
      if (spec.paug) await page.route('**/api/cm/projects', async route => { if (route.request().method() !== 'GET') return route.continue(); const res = await route.fetch(); const j = await res.json(); for (const a of spec.paug) PAUG[a](j); await route.fulfill({ response: res, json: j }); });
      try {
        await page.goto(BASE + '/');
        await page.waitForSelector('#board .card', { state: 'attached', timeout: 15000 });
        await page.waitForTimeout(700);
        for (const s of spec.steps) { await s(page); await page.waitForTimeout(120); }
        await page.waitForTimeout(500);
      } catch (e) { check(`${tag}: steps`, false, e.message.split('\n')[0]); await page.close(); continue; }
      await page.mouse.move(vp.width - 2, vp.height / 2);
      await page.evaluate(() => { const a = document.activeElement; if (a && !a.closest('dialog')) a.blur(); document.querySelector('#toast')?.classList.remove('show'); });
      await page.waitForTimeout(250);
      await page.screenshot({ path: join(SHOTS, tag + '.png') }); shots++;
      const res = await page.evaluate(pageChecks);
      check(`${tag}: no text overflow or clipping`, res.overflow.length === 0, res.overflow.slice(0, 6).join(' | '));
      check(`${tag}: contrast ≥ 4.5:1`, res.contrast.length === 0, res.contrast.slice(0, 6).join(' | '));
      check(`${tag}: no sideways page scroll`, !res.hscroll, 'the page scrolls sideways');
      if (vp.width >= 1280 && !NO_THREE.has(state)) {
        const c = res.cols;
        check(`${tag}: three columns shown`, c.fleet.w >= 248 && c.board.w >= 480 && c.sess.w >= 320 && c.sess.r <= vp.width && c.fleet.l >= 0, JSON.stringify(c));
      }
      check(`${tag}: no page errors`, errors.length === 0, errors.join(' | '));
      check(`${tag}: nothing fetched from the internet`, external.length === 0, external.join(' | '));
      for (const e of spec.expect || []) for (const [name, ok, detail] of await e(page)) check(`${tag}: ${name}`, ok, detail);
      if (TIP_STATES.has(state) && !process.env.NO_TIPS) {
        const n = await page.locator('[data-tip]').count();
        for (let i = 0; i < n; i++) {
          const h = page.locator('[data-tip]').nth(i);
          if (!(await h.isVisible())) continue;
          const key = ((await h.getAttribute('data-tip-title')) || 'tip').replace(/[^a-z0-9]+/gi, '-').toLowerCase();
          try { await h.scrollIntoViewIfNeeded({ timeout: 2000 }); await h.hover({ timeout: 3000 }); } catch (e) { check(`${tag}: tooltip "${key}" #${i} can be hovered`, false, e.message.split('\n')[0]); continue; }
          await page.waitForTimeout(40);
          let t = await page.evaluate(tipCheck); tipsChecked++;
          check(`${tag}: tooltip "${key}" #${i} on hover`, t.ok, t.why);
          if (t.ok) {
            const tb = await h.boundingBox();
            const x0 = Math.max(0, Math.min(t.rect.x, tb.x) - 16), y0 = Math.max(0, Math.min(t.rect.y, tb.y) - 16);
            const x1 = Math.min(vp.width, Math.max(t.rect.x + t.rect.w, tb.x + tb.width) + 16), y1 = Math.min(vp.height, Math.max(t.rect.y + t.rect.h, tb.y + tb.height) + 16);
            if (i < 40) { await page.screenshot({ path: join(SHOTS, 'tips', `${tag}-${String(i).padStart(2, '0')}-${key}.png`), clip: { x: x0, y: y0, width: x1 - x0, height: y1 - y0 } }); shots++; }
          }
          await page.mouse.move(vp.width - 2, vp.height - 2);
          await h.focus(); await page.waitForTimeout(30);
          t = await page.evaluate(tipCheck); tipsChecked++;
          check(`${tag}: tooltip "${key}" #${i} on focus`, t.ok, t.why);
          if (t.ok) { const c2 = (await page.evaluate(pageChecks)).contrast.filter(s => s.includes('tip')); check(`${tag}: tooltip "${key}" contrast`, c2.length === 0, c2.join(' | ')); }
          await page.keyboard.press('Escape');
        }
      }
      await page.close();
    }
    await ctx.close();
  }
}

// Resizing and folding the columns (1280).
if (!ONLY || ONLY.test('resize')) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 }, colorScheme: 'dark' });
  if (WEB) await webFromDisk(ctx);
  const page = await ctx.newPage();
  await page.goto(BASE + '/?token=' + encodeURIComponent(TOKEN));
  // The fleet and Running opened, as in the states above.
  await page.evaluate(pid => { for (const k of ['cm-layout', 'cm-theme', 'cm-wl', 'cm-wr']) localStorage.removeItem(k); localStorage.setItem('cm-project', pid); localStorage.setItem('cm-seen', '1'); localStorage.setItem('cm-lcol', 'open'); localStorage.setItem('cm-rcol', 'open'); }, IDS.v_project);
  await page.goto(BASE + '/');
  await page.waitForSelector('#board .card');
  const h = await page.locator('#h1').boundingBox();
  await page.mouse.move(h.x + 3, h.y + 300); await page.mouse.down(); await page.mouse.move(h.x + 103, h.y + 300, { steps: 5 }); await page.mouse.up();
  let c = await page.evaluate(pageChecks);
  check('resize: dragging widens the fleet', c.cols.fleet.w > 300, JSON.stringify(c.cols));
  check('resize: the board keeps its minimum', c.cols.board.w >= 480, JSON.stringify(c.cols));
  await page.mouse.move(h.x + 103, h.y + 300); await page.mouse.down(); await page.mouse.move(1200, h.y + 300, { steps: 5 }); await page.mouse.up();
  c = await page.evaluate(pageChecks);
  check('resize: the fleet stops where the board would go under 480', c.cols.board.w >= 480 && c.cols.fleet.w <= 440, JSON.stringify(c.cols));
  check('resize: no overflow after dragging', c.overflow.length === 0, c.overflow.slice(0, 4).join(' | '));
  await page.screenshot({ path: join(SHOTS, '1280-dark-resized.png') }); shots++;
  await page.dblclick('#h1');
  c = await page.evaluate(pageChecks);
  check('resize: double-click puts the width back', c.cols.fleet.w < 300, JSON.stringify(c.cols));
  const before = c.cols.sess.w;
  await page.focus('#h2'); await page.keyboard.press('ArrowLeft'); await page.keyboard.press('ArrowLeft');
  check('resize: arrow keys widen the sessions', (await page.evaluate(pageChecks)).cols.sess.w >= before + 30, before);
  await page.reload(); await page.waitForSelector('#board .card');
  check('resize: widths are kept across a reload', (await page.evaluate(pageChecks)).cols.sess.w >= before + 30);
  await ctx.close();
}
await browser.close();
const pass = results.filter(Boolean).length;
writeFileSync(join(SHOTS, 'RESULT.txt'), `${pass}/${results.length} checks passed, ${tipsChecked} tooltip checks, ${shots} screenshots\n${fails.join('\n')}\n`);
console.log(`\n${pass}/${results.length} visual checks passed · ${tipsChecked} tooltip checks · ${shots} screenshots`);
process.exit(fails.length ? 1 : 0);
