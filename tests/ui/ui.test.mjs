// Chromium test of the one-tab UI. Run through run_ui.py (it sets up the server and cards).
import { createRequire } from 'node:module';
import { existsSync, writeFileSync, rmSync } from 'node:fs';

const PW = process.env.PW_DIR || process.cwd();
const { chromium } = createRequire(PW + '/package.json')('playwright');
const LIBS = PW + '/.browser-libs/root/';
const env = { ...process.env };
if (existsSync(LIBS)) env.LD_LIBRARY_PATH = [LIBS + 'usr/lib/x86_64-linux-gnu', LIBS + 'lib/x86_64-linux-gnu', env.LD_LIBRARY_PATH].filter(Boolean).join(':');
if (existsSync(PW + '/.browser-libs/fonts.conf')) env.FONTCONFIG_FILE = PW + '/.browser-libs/fonts.conf';

const BASE = process.env.SY_URL, TOKEN = process.env.SY_TOKEN, IDS = JSON.parse(process.env.SY_IDS), SHOTS = process.env.SY_SHOTS, STATE = process.env.SY_STATE;
const results = [];
const check = (name, ok, detail = '') => { results.push({ name, ok: !!ok }); console.log(`  ${ok ? 'PASS' : 'FAIL'}  ${name}${ok ? '' : ' — ' + String(detail).slice(0, 400)}`); };
const step = async (name, fn) => { try { await fn(); } catch (e) { check(name, false, e.message.split('\n')[0]); } };

const browser = await chromium.launch({ env, args: ['--disable-dev-shm-usage'] });
const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
const errors = [];
const external = [];
page.on('pageerror', e => errors.push('pageerror: ' + e.message));
page.on('console', m => { if (m.type() === 'error' && !/status of (4\d\d|500)/.test(m.text())) errors.push('console: ' + m.text()); });
page.on('request', r => { const u = new URL(r.url()); if (!['127.0.0.1', 'localhost'].includes(u.hostname) && u.protocol.startsWith('http')) external.push(r.url()); });
page.on('dialog', d => d.accept());

const api = async (method, path, body) => page.evaluate(async ([m, p, b]) => {
  const r = await fetch(p, { method: m, headers: b ? { 'Content-Type': 'application/json' } : {}, body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => null) };
}, [method, path, body]);
const sy = async id => (await api('GET', `/api/cm/tasks/${id}`)).body;
const waitStatus = async (id, want, ms = 30000) => {
  const end = Date.now() + ms; let t;
  while (Date.now() < end) { t = await sy(id); if (t && want.includes(t.status)) return t; await page.waitForTimeout(250); }
  throw new Error(`${id} stayed ${t && t.status}, wanted ${want}`);
};
const open = async id => { await page.click(`#board [data-card="${id}"]`); await page.waitForFunction(i => window.CM.state.sel === i && document.querySelector('#pane h2'), id); };
const sub = async name => { await page.click(`#pane .sub button:has-text("${name}")`); };
const toastHas = async re => { await page.waitForFunction(r => new RegExp(r).test(document.querySelector('#toast').textContent), re.source, { timeout: 10000 }); return true; };

// ── sign in ───────────────────────────────────────────────
await step('login', async () => {
  await page.goto(BASE + '/');
  await page.fill('#token', 'not-the-token');
  await page.keyboard.press('Enter');
  await page.waitForTimeout(500);
  check('wrong token stays on the sign-in page', await page.locator('#token').count() === 1);
  await page.fill('#token', TOKEN);
  await page.keyboard.press('Enter');
  await page.waitForSelector('#shell', { timeout: 10000 });
  await page.evaluate(id => localStorage.setItem('cm-project', id), IDS.project);
  await page.reload();
  await page.waitForSelector('#board .card', { timeout: 10000 });
  check('board and the right pane load in one tab', await page.locator('#left #board').count() === 1 && await page.locator('#right .tabs').count() === 1);
});

await step('top bar', async () => {
  const top = await page.textContent('#top');
  check('project picker shows the project', (await page.locator('#proj option:checked').textContent()).includes('webapp'));
  check('the crow\'s sandboxes are shown', top.includes('crow-e2e-1-1'), top);
  check('Update and Stop sandbox are there', await page.locator('#top [data-act=pull]').count() === 1 && await page.locator('#top [data-act=stop]').count() === 1);
  check('mode cap from crowmark.toml is read-only', top.includes('cap auto') && await page.locator('#top select[data-act=cap]').count() === 0, top);
  await page.click('#top [data-act=pull]');
  await toastHas(/webapp: /);
  check('Update reports per repo', true);
});

await step('board', async () => {
  const heads = await page.locator('#board .col h3').allTextContents();
  check('four columns', heads.map(h => h.replace(/\d+/g, '').trim()).join('|') === 'Backlog|To do|In progress|Done', heads);
  const st = await page.getAttribute(`#board [data-card="${IDS.question}"] .chip[data-status]`, 'data-status');
  check('cards show their status', st === 'needs_you', st);
  await page.waitForFunction(id => document.querySelector(`#board [data-card="${id}"]`).textContent.includes('credentials?'), IDS.leak, { timeout: 10000 });
  check('cards flag possible credentials', true);
  check('titles are escaped: no script ran', await page.evaluate(() => window.__xss === undefined));
  check('titles are escaped: shown as text', (await page.textContent(`#board [data-card="${IDS.xss}"] .ttl`)).includes('<img src=x'));
  const n = +(await page.textContent('.tab .n'));
  check('the Card tab counts what waits for you', n >= 8, n);
  const fits = await page.evaluate(() => { const l = document.querySelector('#left'); return l.scrollWidth <= l.clientWidth + 1; });
  check('all four columns fit next to the card pane', fits);
  const list = await page.textContent('#pane');
  check('waiting list shown when no card is selected', list.includes('Waiting for you'), list.slice(0, 200));
  await page.screenshot({ path: SHOTS + '/1-board.png' });
});

await step('new card with a plan model', async () => {
  await page.click('#board .col[data-col=backlog] [data-act=nc-open]');
  await page.fill('#nc-title', '[m] UI made this');
  await page.fill('#nc-body', 'Make the **thing** work');
  await page.selectOption('#nc-model', 'claude-fable-5-2');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  check('new card opens in the right pane', (await page.inputValue('#ce-title')) === '[m] UI made this');
  check('its plan model is kept', (await page.inputValue('#ce-model')) === 'claude-fable-5-2');
  const id = await page.evaluate(() => window.CM.state.sel);
  await page.click('[data-act=move][data-col=todo]');
  // No reload: the live stream brings the plan in.
  await page.waitForSelector('#approval', { timeout: 30000 });
  const head = await page.textContent('#pane');
  check('planned with the card\'s model, shown live', head.includes('planned by claude-fable-5-2'), head.slice(0, 300));
  check('card moved to To do', (await page.locator(`#board .col[data-col=todo] [data-card="${id}"]`).count()) === 1);
  await api('POST', `/api/cm/tasks/${id}/cancel`, {});
});

await step('edit a card', async () => {
  await page.click('#board .col[data-col=backlog] [data-act=nc-open]');
  await page.fill('#nc-title', 'Edit me');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  await page.fill('#ce-title', '');
  await page.click('[data-act=ce-save]');
  await toastHas(/title/);
  check('empty title refused', true);
  await page.fill('#ce-title', 'Edited title');
  await page.click('[data-act=ce-save]');
  await toastHas(/Saved/);
  await page.waitForFunction(() => document.querySelector('#board').textContent.includes('Edited title'));
  check('card saved', true);
  await page.click('[data-act=ce-delete]');
  await toastHas(/Deleted/);
  await page.waitForFunction(() => !document.querySelector('#board').textContent.includes('Edited title'));
  check('card deleted', true);
});

await step('drag a card', async () => {
  await page.click('#board .col[data-col=backlog] [data-act=nc-open]');
  await page.fill('#nc-title', 'Drag me');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  const id = await page.evaluate(() => window.CM.state.sel);
  await page.dragAndDrop(`#board [data-card="${id}"]`, '#board .col[data-col=done]');
  await page.waitForFunction(i => document.querySelector(`#board .col[data-col=done] [data-card="${i}"]`), id, { timeout: 10000 });
  check('dragging moves the card', true);
});

await step('a live update mid-drag keeps the drag', async () => {
  // Start a drag, let a refresh land (as live events do), then drop: the card
  // being dragged must not be redrawn away, and the drop must still move it.
  await page.click('#board .col[data-col=backlog] [data-act=nc-open]');
  await page.fill('#nc-title', 'Drag through an update');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  const id = await page.evaluate(() => window.CM.state.sel);
  const same = await page.evaluate(async i => {
    const el = document.querySelector(`#board [data-card="${i}"]`);
    const dt = new DataTransfer();
    el.dispatchEvent(new DragEvent('dragstart', { bubbles: true, dataTransfer: dt }));
    await window.CM.refresh();
    const kept = document.querySelector(`#board [data-card="${i}"]`) === el;
    const col = document.querySelector('#board .col[data-col=done]');
    col.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: dt }));
    col.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
    el.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: dt }));
    return kept;
  }, id);
  check('the dragged card isn\'t redrawn mid-drag', same);
  await page.waitForFunction(i => document.querySelector(`#board .col[data-col=done] [data-card="${i}"]`), id, { timeout: 10000 });
  check('the drop still moves it', true);
});

await step('approval', async () => {
  await open(IDS.approve);
  await page.waitForSelector('#approval');
  const txt = await page.textContent('#approval');
  check('approval shows plan, touches and checks', /Touches/.test(txt) && txt.includes('bash check.sh') && txt.includes('Change it'), txt.slice(0, 300));
  check('front-matter is not shown as text', !txt.includes('risk: low'), txt.slice(0, 300));
  check('auto is offered (cap auto, real checks)', !(await page.locator('#mode option[value=auto]').isDisabled()));
  check('no auto note while assisted is picked', await page.locator('#auto-note').isHidden());
  await page.selectOption('#mode', 'auto');
  check('auto says to read the changes before pushing', await page.locator('#auto-note').isVisible() && /read the changes before you push/.test(await page.textContent('#auto-note')));
  await page.selectOption('#m-build', 'claude-haiku-5-5');
  check('cost estimate goes down for a cheaper build model', (await page.textContent('#est')).includes('−'));
  await page.selectOption('#m-build', 'claude-fable-5-2');
  check('and up for a dearer one', (await page.textContent('#est')).includes('+'));
  await page.selectOption('#m-build', 'claude-haiku-5-5');
  check('help balloons explain each step', (await page.getAttribute('#approval .help >> nth=0', 'data-tip')).length > 20);
  check('budget is empty by default (no limit)', (await page.inputValue('#b-turns')) === '' && (await page.inputValue('#b-usd')) === '' && (await page.getAttribute('#b-min', 'placeholder')) === 'no limit');
  await page.fill('#b-turns', '30');
  await page.click('#approval .h >> nth=0');  // focus leaves the form
  await page.evaluate(() => window.CM.refresh());  // a live update re-renders the pane
  await page.waitForTimeout(300);
  check('a live update keeps what you picked', (await page.inputValue('#mode')) === 'auto' && (await page.inputValue('#m-build')) === 'claude-haiku-5-5' && (await page.inputValue('#b-turns')) === '30');
  check('the auto note stays after a live update', await page.locator('#auto-note').isVisible());
  await page.screenshot({ path: SHOTS + '/2-approval.png' });
  await page.click('#approve');
  await page.waitForSelector('#ready', { timeout: 30000 });
  check('built, checked and reviewed: Ready shows up live', true);
});

await step('no checks → no auto', async () => {
  await open(IDS.nochecks);
  await page.waitForSelector('#approval');
  check('auto disabled without a real check', await page.locator('#mode option[value=auto]').isDisabled());
});

await step('replan', async () => {
  await open(IDS.reject);
  await page.waitForSelector('#feedback');
  await page.fill('#feedback', 'only the settings page');
  await page.click('#reject');
  await toastHas(/planner/);
  const t = await waitStatus(IDS.reject, ['awaiting_approval'], 30000);
  check('replanned with the feedback', t.feedback.includes('only the settings page'), t.feedback);
});

await step('question, drafts per card', async () => {
  await open(IDS.question);
  await page.waitForSelector('#question');
  check('product question shown', (await page.textContent('#question')).includes('blue or green'));
  check('no budget: no "Add budget" fields', await page.locator('#add-turns').count() === 0);
  await page.fill('#answer', 'Green please');
  await open(IDS.xss);
  await page.waitForSelector('#answer');
  check('a draft never leaks into another card', (await page.inputValue('#answer')) === '');
  await open(IDS.question);
  await page.waitForSelector('#answer');
  check('the draft is kept on its own card', (await page.inputValue('#answer')) === 'Green please');
  await page.click('#answer-btn');
  await toastHas(/carries on/);
  await waitStatus(IDS.question, ['approved', 'building', 'ready']);
  check('answer sends it on', true);
});

await step('terraform', async () => {
  await open(IDS.tf);
  await page.waitForSelector('#question');
  check('terraform: no answer box, only take over or fail', await page.locator('#answer').count() === 0 && await page.locator('#takeover').count() === 1);
});

await step('budget', async () => {
  await open(IDS.budget);
  await page.waitForSelector('#question');
  await page.fill('#answer', 'carry on');
  await page.click('#answer-btn');
  await toastHas(/add budget/);
  check('answer without budget is refused with the reason', true);
  await page.fill('#add-turns', '20');
  await page.click('#answer-btn');
  await waitStatus(IDS.budget, ['approved', 'building', 'ready']);
  check('adding budget continues', true);
});

const termHas = async (text, ms = 10000) => { await page.waitForFunction(t => window.CM.termText().includes(t), text, { timeout: ms }); return true; };

await step('manual session', async () => {
  await open(IDS.manual);
  await page.waitForSelector('#session #term-slot .xterm', { timeout: 10000 });
  await termHas('FAKE CLAUDE', 15000);
  check('the live session is a terminal, not a text box', await page.locator('#session #send').count() === 0 && await page.locator('#session #screen').count() === 0);
  check('no trust dialog: Crowmark trusted its worktree', !(await page.evaluate(() => window.CM.termText())).includes('Trust this repository'));
  await page.click('#session .xterm');
  await page.keyboard.type('hello ui');
  await page.keyboard.press('Enter');
  await termHas('you said: hello ui');
  check('typing into the session from the UI', true);
  const tracked = await page.evaluate(() => { window.__xt = document.querySelector('#session .xterm'); return !!window.__xt; });
  await page.evaluate(() => window.CM.refresh());
  await page.waitForTimeout(400);
  check('a live update keeps the terminal (and its focus)', tracked && await page.evaluate(() => document.contains(window.__xt) && document.activeElement && window.__xt.contains(document.activeElement)));
  // Leave the terminal: the page's own controls work again and the pane redraws around it.
  await page.click('#pane h2');
  await page.evaluate(() => window.CM.refresh());
  await page.waitForTimeout(400);
  check('redrawn while not focused: the same terminal is put back', await page.evaluate(() => document.querySelector('#term-slot').contains(window.__xt)));
  await page.keyboard.type('zz');
  await page.waitForTimeout(300);
  check('keys outside the terminal stay out of the session', !(await page.evaluate(() => window.CM.termText())).includes('zz'));
  const fits = await page.evaluate(() => { const t = window.CM.term().term, s = document.querySelector('#term-slot').getBoundingClientRect(); return t.cols > 20 && t.rows > 5 && t.cols < s.width / 4; });
  check('the terminal is sized to its box', fits);
  await page.screenshot({ path: SHOTS + '/3-session.png' });
  check('Open in terminal is offered on a live manual session', await page.locator('#session #open-term').count() === 1);
  await page.click('#open-term');
  await page.waitForSelector('#term-cmd', { timeout: 10000 });
  const cmd = await page.textContent('#term-cmd-text');
  check('no desktop here: it shows the command to paste instead', cmd.includes(`attach ${IDS.manual} --url ${BASE}`) && cmd.includes('--token-file'), cmd);
  check('the command never holds the token', !cmd.includes(TOKEN), cmd);
  check('and says why', /no desktop/.test(await page.textContent('#term-cmd')));
  await page.screenshot({ path: SHOTS + '/3b-terminal.png' });
  await page.click('#copy-cmd');
  await toastHas(/Copied|copy it/);
  check('the command can be copied', true);
  await page.evaluate(() => window.CM.refresh());
  await page.waitForTimeout(300);
  check('the command stays shown through a live update', await page.locator('#term-cmd').count() === 1);
  check('"Open manual sessions in my terminal" is off by default', !(await page.isChecked('#term-auto')));
  await page.check('#term-auto');
  await toastHas(/open in your terminal/);
  check('turning it on is saved', (await api('GET', '/api/cm/settings')).body.open_sessions_in_terminal === true);
  await page.waitForSelector('#term-auto:checked');
  await page.uncheck('#term-auto');
  await toastHas(/stay in the browser/);
  check('and off again', (await api('GET', '/api/cm/settings')).body.open_sessions_in_terminal === false);
});

await step('session keys', async () => {
  await open(IDS.manual);
  await page.waitForSelector('#session #term-slot .xterm', { timeout: 10000 });
  await termHas('you said: hello ui');
  await page.click('#session .xterm');
  await page.keyboard.type('/exit');
  await page.keyboard.press('Enter');
  await waitStatus(IDS.manual, ['ended']);
  await page.waitForSelector('#session #screen', { timeout: 10000 });
  check('an ended session shows its last screen, read-only', (await page.textContent('#screen')).includes('you said: hello ui') &&
    await page.locator('#session .xterm, #session #send').count() === 0);
  // The fake claude asks to pick a colour when this file exists (a menu like Claude Code's own).
  writeFileSync(STATE + '/ask_choice', '1');
  try {
    await page.click('#pane [data-act=reopen]');
    await waitStatus(IDS.manual, ['building']);
    await page.waitForSelector('#session #term-slot .xterm', { timeout: 10000 });
    await termHas('Pick a colour', 15000);
  } finally { rmSync(STATE + '/ask_choice', { force: true }); }
  await page.click('#session .xterm');
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('Enter');
  await termHas('you picked: blue');
  check('arrow keys and Enter reach the session (a menu answered)', true);
  await page.keyboard.type('after the menu');
  await page.keyboard.press('Enter');
  await termHas('you said: after the menu');
  check('and typing carries on after it', true);
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write'], { origin: BASE });
  await page.evaluate(() => navigator.clipboard.writeText('pasted from the clipboard'));
  await page.keyboard.press('Control+V');
  await page.keyboard.press('Enter');
  await termHas('you said: pasted from the clipboard');
  check('Ctrl+V pastes into the session', true);
  await page.screenshot({ path: SHOTS + '/3c-session-keys.png' });
});

await step('terminal fallback', async () => {
  // A WebSocket that can't connect: the text view, saying why.
  await page.evaluate(() => {
    window.__WS = window.WebSocket;
    window.WebSocket = class { constructor() { this.readyState = 3; setTimeout(() => this.onclose && this.onclose({ code: 1006 }), 20); } send() {} close() {} };
    window.WebSocket.OPEN = 1;
  });
  await page.click(`#board [data-card="${IDS.ready}"]`);
  await page.waitForSelector('#ready');
  await open(IDS.manual);
  await page.waitForSelector('#term-fallback', { timeout: 10000 });
  check('no connection: the text box, with the reason', /couldn't connect/.test(await page.textContent('#term-fallback')) && await page.locator('#session #send').count() === 1);
  await page.waitForFunction(() => document.querySelector('#screen').textContent.includes('you said: after the menu'), null, { timeout: 10000 });
  await page.fill('#send', 'hello fallback');
  await page.click('#send-btn');
  await page.waitForFunction(() => document.querySelector('#screen').textContent.includes('you said: hello fallback'), null, { timeout: 10000 });
  check('the text box still types into the session', true);
  await page.evaluate(() => { window.WebSocket = window.__WS; });
  await page.click('#term-retry');
  await page.waitForSelector('#session #term-slot .xterm', { timeout: 10000 });
  await termHas('you said: hello fallback');
  check('Retry terminal connects again', await page.locator('#term-fallback').count() === 0);
});

await step('transcript', async () => {
  await open(IDS.ready);
  await page.waitForSelector('#ready');
  check('no Open in terminal without a live session', await page.locator('#open-term').count() === 0);
  await sub('Transcript');
  await page.waitForSelector('#chat .bub');
  const n = await page.locator('#chat .bub').count();
  check('runs read as a chat', n >= 2, n);
  await page.check('#full');
  await page.waitForTimeout(200);
  check('full view shows more', await page.locator('#chat .pre, #chat .bub').count() >= n);
  await page.screenshot({ path: SHOTS + '/4-transcript.png' });
});

await step('changes and push', async () => {
  await open(IDS.ready);
  await sub('Overview');
  await page.waitForSelector('#ready');
  await page.click('#ready [data-act=sub][data-sub=changes]');
  await page.waitForSelector('#diff');
  const d = await page.textContent('#pane');
  check('changes list files and the diff', d.includes('src/feature.txt') && await page.locator('#diff .a').count() > 0, d.slice(0, 200));
  await page.screenshot({ path: SHOTS + '/5-changes.png' });
  await sub('Overview');
  await page.click('#push-btn');
  await toastHas(/Pushed/);
  await page.waitForSelector('#push .chip.t-ok');
  check('Push branch pushes and shows it', (await page.textContent('#push')).includes('pushed'));
});

await step('push with credentials asks first', async () => {
  await open(IDS.leak);
  await page.waitForSelector('#question');
  check('credentials stop the build for you', (await page.textContent('#question')).includes('credentials'));
  await page.click('#push-btn');
  await page.waitForSelector('#push .chip.t-ok', { timeout: 10000 });
  check('confirmed override pushes', true);
});

await step('master agent does not cover the card', async () => {
  await open(IDS.approve);
  await page.click('#master-tab');
  await page.waitForSelector('#ask');
  const left = await page.locator('#left').boundingBox(), right = await page.locator('#right').boundingBox();
  check('master lives in the right pane, board stays visible', right.x >= left.x + left.width - 2 && left.width > 400, JSON.stringify({ left, right }));
  await page.fill('#ask', 'anything stuck?');
  await page.click('#ask-btn');
  await page.waitForFunction(() => document.querySelectorAll('#master-chat .bub').length >= 2, null, { timeout: 30000 });
  check('master answers in a chat', (await page.textContent('#master-chat')).includes('running'));
  await page.screenshot({ path: SHOTS + '/6-master.png' });
  await page.click('[data-act=tab][data-tab=card]');
  await page.waitForSelector('#ready');
  check('the card is right where it was', true);
});

await step('add project', async () => {
  await page.click('#add-btn');
  await page.waitForSelector('dialog#add[open]');
  await page.click('[data-act=add-kind][data-kind=import]');
  check('Import from slot says the slot folder is only read', (await page.textContent('dialog#add')).includes('Crowmark only reads it'));
  await page.click('#add-go');
  await page.waitForSelector('dialog#add .warn');
  check('empty path refused in the dialog', (await page.textContent('dialog#add .warn')).length > 3);
  await page.click('[data-act=add-kind][data-kind=new]');
  await page.fill('#ap-repo', IDS.newrepo);
  await page.click('#add-go');
  await page.waitForSelector('dialog#add .pre', { timeout: 30000 });
  check('sandbox created, log shown', (await page.textContent('dialog#add .pre')).includes('creating sandbox crow-uishop-1-1'));
  await page.click('[data-act=add-close]');
  await page.waitForFunction(() => [...document.querySelectorAll('#proj option')].some(o => o.textContent.startsWith('uishop')), null, { timeout: 10000 });
  check('new project in the picker', true);
  await page.selectOption('#proj', { label: 'uishop' });
  await page.waitForSelector('#top select[data-act=cap]');
  check('its mode cap is editable', true);
  // Import from slot with a project that can't be cloned: imported without it, and said.
  await page.click('#add-btn');
  await page.waitForSelector('dialog#add[open]');
  await page.click('[data-act=add-kind][data-kind=import]');
  await page.fill('#ap-import', IDS.slot);
  await page.click('#add-go');
  await page.waitForSelector('dialog#add #add-skipped', { timeout: 30000 });
  const skipped = await page.textContent('dialog#add #add-skipped');
  check('import lists the skipped project, why, and how to add it', skipped.includes('gone') && skipped.includes("doesn't exist") && skipped.includes('--to uislot') && !skipped.includes('kept'), skipped);
  check('the rest is imported', (await page.textContent('dialog#add .pre')).includes('creating sandbox crow-uislot-1-1'));
  await page.click('[data-act=add-close]');
  await page.selectOption('#proj', IDS.project);
  await page.waitForSelector(`#board [data-card="${IDS.approve}"]`);
});

await step('pause, cancel, log', async () => {
  await page.click('#pause');
  await page.waitForFunction(() => document.querySelector('#pause').textContent.includes('Resume'));
  check('pause dispatch', true);
  await page.click('#pause');
  await page.waitForFunction(() => document.querySelector('#pause').textContent.includes('Pause'));
  await open(IDS.cancel);
  await page.click('#pane [data-act=cancel]');
  await waitStatus(IDS.cancel, ['cancelled']);
  check('cancel from the card', true);
  await sub('Log');
  await page.waitForFunction(() => document.querySelector('#pane').textContent.includes('task.cancelled'), null, { timeout: 10000 });
  check('log tab lists the card\'s events', true);
});

await step('edited after approval', async () => {
  await api('PUT', `/api/tasks/${IDS.ready}`, { title: '[m] UI ready one, renamed' });
  await open(IDS.ready);
  await page.waitForSelector('#late-edit', { timeout: 10000 });
  check('a card edited after approval says the build uses the earlier text', (await page.textContent('#late-edit')).includes('earlier text'));
});

await step('stop and start the sandbox', async () => {
  await api('POST', `/api/cm/tasks/${IDS.manual}/cancel`, {});
  await waitStatus(IDS.manual, ['cancelled']);
  await page.click('#top [data-act=stop]');
  await page.waitForSelector('#top [data-act=start]', { timeout: 10000 });
  check('a stopped sandbox shows Start sandbox instead of Stop', await page.locator('#top [data-act=stop]').count() === 0);
  await page.click('#top [data-act=start]');
  await page.waitForSelector('#top [data-act=stop]', { timeout: 10000 });
  check('starting it brings Stop sandbox back', true);
});

await step('narrow screen', async () => {
  await page.setViewportSize({ width: 900, height: 1000 });
  await page.waitForTimeout(300);
  const left = await page.locator('#left').boundingBox(), right = await page.locator('#right').boundingBox();
  check('panes stack on narrow screens', right.y >= left.y + left.height - 2, JSON.stringify({ left, right }));
  await page.screenshot({ path: SHOTS + '/7-narrow.png' });
});

check('no JavaScript errors', errors.length === 0, errors.join(' | '));
check('nothing loaded from the internet', external.length === 0, external.join(' '));
await browser.close();
const failed = results.filter(r => !r.ok).length;
console.log(`\n${results.length - failed}/${results.length} UI checks passed`);
process.exit(failed ? 1 : 0);
