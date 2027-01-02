// Chromium test of what you can do in the UI (fleet, board, card, sessions).
// Run through run_ui.py (it sets up the server and cards).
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
// A failed step says what the last toast said (an error from the server shows there).
const step = async (name, fn) => { try { await fn(); } catch (e) { const t = await page.evaluate(() => document.querySelector('#toast')?.textContent || '').catch(() => ''); check(name, false, e.message.split('\n')[0] + (t ? ` (last toast: ${t})` : '')); } };

const browser = await chromium.launch({ env, args: ['--disable-dev-shm-usage'] });
const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
const errors = [];
const external = [];
page.on('pageerror', e => errors.push('pageerror: ' + e.message));
// 4xx answers are shown as toasts; a terminal whose session ended just before it connected is refused (409) and the pane says so.
// The one script 'hostile plan' plants to see it refused (`window.__inline = 1`, by its hash); any other refusal is an error.
const PLANTED = 'sha256-SlHSUXvpUrZZqHBPWfdJaR/1l5NR39l5yPTcF2NGT3I=';
page.on('console', m => { if (m.type() === 'error' && !m.text().includes(PLANTED) && !/status of (4\d\d|500)|Unexpected response code: 409/.test(m.text())) errors.push('console: ' + m.text()); });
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
// Open a card from the board (back to the board first if a card is open).
const open = async id => {
  if (await page.locator('#close-drawer').count()) await page.click('#close-drawer');
  const sel = `#board [data-card="${id}"]`;
  if (await page.locator(sel).isVisible()) await page.click(sel); else await page.evaluate(i => window.CM.select(i), id);
  await page.waitForFunction(i => window.CM.state.sel === i && document.querySelector('#drawer #card-title'), id);
};
const sub = async name => { await page.click(`#drawer #tab-${name}`); };
const pane = id => `#sess .pane[data-task="${id}"]`;
const newCardForm = async () => { if (await page.locator('#close-drawer').count()) await page.click('#close-drawer'); await page.click('#board .lane[data-col=backlog] [data-act=nc-open]'); await page.waitForSelector('#nc-title'); };
// Find and read in one step, inside the page. page.$eval finds the element,
// then reads it in a second round trip: a live redraw in between leaves it a
// detached copy, whose styles read empty and whose size is zero.
const read = (sel, fn, arg) => page.evaluate(`(${fn})(document.querySelector(${JSON.stringify(sel)}), ${JSON.stringify(arg ?? null)})`);
const readAll = (sel, fn, arg) => page.evaluate(`(${fn})([...document.querySelectorAll(${JSON.stringify(sel)})], ${JSON.stringify(arg ?? null)})`);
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
  // First visit: the side columns start as rails with a one-line hint; the board has the room.
  check('first visit: fleet and Running start as rails, each with a hint', await page.locator('#lcol-open').count() === 1 && await page.locator('#rcol-open').count() === 1 &&
    /Fleet/.test(await page.textContent('#fleet .railhint')) && /Running/.test(await page.textContent('#sess .railhint')));
  await page.click('#lcol-open');
  await page.click('#rcol-open');
  await page.reload();
  await page.waitForSelector('#board .card', { timeout: 10000 });
  check('opening the columns is remembered', await page.locator('#lcol-open').count() === 0 && await page.locator('#rcol-open').count() === 0);
  check('fleet, board and sessions load in one tab', await page.locator('#fleet .crow').count() >= 1 && await page.locator('#board .lane').count() === 4 && await page.locator('#sess').count() === 1);
});

await step('fleet', async () => {
  const fleet = await page.textContent('#fleet');
  check('project picker shows the project', (await page.locator('#proj option:checked').textContent()).includes('webapp'));
  check('the crow\'s sandboxes are shown', fleet.includes('crow-e2e-1-1'), fleet);
  check('Update and Stop are there', await page.locator('#fleet [data-act=pull]').count() === 1 && await page.locator('#fleet [data-act=stop]').count() === 1);
  check('mode cap from crowmark.toml is read-only', /Mode cap\s*auto/.test(fleet) && await page.locator('#fleet select[data-act=cap]').count() === 0, fleet.slice(0, 300));
  check('each sandbox shows memory and what runs ("Running 1 of 5")', /GB/.test(fleet) && /Running\s*\d+ of \d/.test(fleet), fleet.slice(0, 300));
  // One crow (the usual case): no crow level. The project carries the crow's actions.
  check('a one-copy project shows project → sandboxes, no crow level', await page.locator('#fleet .crow.solo').count() === 1 && (await page.textContent('#fleet .crow.solo .crowhead .nm')) === 'builds' && !/Copy \d/.test(fleet), fleet.slice(0, 300));
  check('no "crow" in the fleet\'s words (sandbox names aside)', !/(^|[^\w-])crows?([^\w-]|$)/i.test(fleet), fleet.slice(0, 400));
  check('Mode cap and the actions sit on the project', await page.locator('#fleet .crow.solo .crowhead [data-act=pull]').count() === 1 && /Mode cap/.test(await page.textContent('#fleet .crow.solo .crowopts')));
  check('Mode cap waits under Settings (folded)', !(await page.locator('#fleet .crowopts details.more').evaluate(d => d.open)) && await page.locator('#fleet .crowopts details.more summary').isVisible());
  check('Stop looks destructive, unlike Update and Pause', await page.locator('#fleet [data-act=stop].bad').count() === 1 && await page.locator('#fleet [data-act=pull].bad, #pause.bad').count() === 0);
  check('the Max sandboxes line doesn\'t wrap', await read('#fleet .crowopts .r.mx', r => { const m = [...r.children].map(c => { const b = c.getBoundingClientRect(); return b.top + b.height / 2; }); return Math.max(...m) - Math.min(...m) < 6; }));
  check('the sandbox badge and meters are not green', await read('#fleet .sbx .state', e => getComputedStyle(e).color) !== await page.evaluate(() => getComputedStyle(document.body).getPropertyValue('--gr')) && await readAll('#fleet .meter i', is => is.every(i => !/\bmem\b/.test(i.className))));
  check('the live manual session is listed under its sandbox', await page.locator(`#fleet .slot [data-act=select][data-id="${IDS.manual}"]`).count() === 1);
  check('no New crow button (sandboxes grow by themselves)', !/New crow/i.test(fleet));
  await page.click('#fleet [data-act=pull]');
  await toastHas(/webapp: /);
  check('Update reports per repo', true);
});

await step('board', async () => {
  const heads = await readAll('#board .lane', ls => ls.map(l => l.dataset.col));
  check('four columns', heads.join('|') === 'backlog|todo|in_progress|done', heads);
  const st = await page.getAttribute(`#board [data-card="${IDS.question}"] .chip[data-status]`, 'data-status');
  check('cards show their status', st === 'needs_you', st);
  await page.waitForFunction(id => document.querySelector(`#board [data-card="${id}"]`).textContent.includes('credentials?'), IDS.leak, { timeout: 10000 });
  check('cards flag possible credentials', true);
  check('titles are escaped: no script ran', await page.evaluate(() => window.__xss === undefined));
  check('titles are escaped: shown as text', (await page.textContent(`#board [data-card="${IDS.xss}"] .ttl`)).includes('<img src=x'));
  const pill = await page.textContent('#needpill'), n = parseInt(pill, 10);
  check('the top bar counts what waits for you: "N waiting on you"', n >= 8 && /waiting on you/.test(pill), pill);
  const fits = await page.evaluate(() => { const l = document.querySelector('#lanes'); return l.scrollWidth <= l.clientWidth + 1; });
  check('the columns fit between fleet and Running', fits);
  check('no "Needs you" strip or other list: the board itself shows it', await page.locator('#board .needs, #board .nchip').count() === 0 && !/Needs you/i.test(await page.textContent('#board')));
  // Waiting cards: amber, on top of their column, as many as the count.
  const lanes = await readAll('#board .lane', ls => ls.map(l => [...l.querySelectorAll('.card')].map(c => c.classList.contains('you'))));
  const onTop = lanes.every(l => l.indexOf(false) < 0 || !l.slice(l.indexOf(false)).includes(true));
  check('cards waiting on you sort to the top of their column', onTop, JSON.stringify(lanes));
  check('as many amber cards as the count says', lanes.flat().filter(Boolean).length === n, `${lanes.flat().filter(Boolean).length} vs ${n}`);
  check('a waiting card has the amber edge', await read('#board .card.you', c => getComputedStyle(c).boxShadow.includes('inset')));
  const qchip = await page.textContent(`#board [data-card="${IDS.question}"] .chip[data-status]`);
  check('the question card says what it wants', /^Question for you/.test(qchip), qchip);
  check('the question preview is cut to two lines on the board', await read(`#board [data-card="${IDS.question}"] .q .qt`, q => getComputedStyle(q).webkitLineClamp === '2' && q.offsetHeight <= 2 * parseFloat(getComputedStyle(q).lineHeight) + 1));
  check('New card is a plain (not filled) button on the board', await page.locator('#new-card.pri').count() === 0 && await page.locator('#board .boardview .btn.pri').count() === 0);
  const order = await readAll('#board .card.you', cs => cs.map(c => c.dataset.card));
  await page.click('#needpill');
  await page.waitForFunction(i => window.CM.state.sel === i && document.querySelector('#drawer #card-title'), order[0]);
  await page.click('#needpill');
  await page.waitForFunction(i => window.CM.state.sel === i && document.querySelector('#drawer #card-title'), order[1]);
  check('clicking the count opens the first waiting card, then the next', true);
  await page.click('#close-drawer');
  check('no "crow" on the cards of a one-copy project', !/\bcrow \d/i.test(await page.textContent('#board .lanes')));
  check('cards show the seven-step track', await page.locator(`#board [data-card="${IDS.ready}"] .track i`).count() === 7);
  await page.screenshot({ path: SHOTS + '/1-board.png' });
});

await step('new card with a plan model', async () => {
  await newCardForm();
  await page.fill('#nc-title', '[m] UI made this');
  await page.fill('#nc-body', 'Make the **thing** work');
  await page.selectOption('#nc-model', 'claude-fable-5-2');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  check('a new card opens in place of the board', (await page.inputValue('#ce-title')) === '[m] UI made this' && await page.locator('#board .boardview').isHidden());
  check('its plan model is kept', (await page.inputValue('#ce-model')) === 'claude-fable-5-2');
  const id = await page.evaluate(() => window.CM.state.sel);
  await page.click('#move-todo');
  // No reload: the live stream brings the plan in.
  await page.waitForSelector('#approval', { timeout: 30000 });
  check('planned with the card\'s model, shown live', (await page.textContent('#approval .mtable')).includes('claude-fable-5-2'));
  await sub('details');
  const facts = await page.textContent('#drawer .dbody');
  check('Details says which model planned it', /Planned by\s*claude-fable-5-2/.test(facts), facts.slice(0, 300));
  check('card moved to To do', (await page.locator(`#board .lane[data-col=todo] [data-card="${id}"]`).count()) === 1);
  await api('POST', `/api/cm/tasks/${id}/cancel`, {});
});

await step('edit a card', async () => {
  await newCardForm();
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
  await newCardForm();
  await page.fill('#nc-title', 'Drag me');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  const id = await page.evaluate(() => window.CM.state.sel);
  await page.click('#close-drawer');
  const sel = `#board [data-card="${id}"]`;
  check('cards are draggable', await page.getAttribute(sel, 'draggable') === 'true');
  // A real press on a card holds the board still until it's let go: a
  // redraw between the press and the drag's start would drop the drag.
  const b = await page.locator(sel).boundingBox();
  await page.mouse.move(b.x + b.width / 2, b.y + b.height / 2);
  await page.mouse.down();
  const held = await page.evaluate(async s => { const el = document.querySelector(s); await window.CM.refresh(); return window.CM.state.dragging && document.querySelector(s) === el; }, sel);
  await page.mouse.up();
  check('a press on a card holds the board still, and letting go frees it', held && !(await page.evaluate(() => window.CM.state.dragging)));
  // The drag itself, as the browser delivers it (dragstart, over and drop on
  // the column, dragend). Not page.dragAndDrop: Playwright decides whether a
  // drag started from a zero-delay timer after its first mouse move; when the
  // page's dragstart lands after that timer, the drag it intercepted is never
  // finished (no drop, no dragend) and the page stays mid-drag.
  await page.evaluate(s => {
    const el = document.querySelector(s), col = document.querySelector('#board .lane[data-col=done]'), dt = new DataTransfer();
    el.dispatchEvent(new DragEvent('dragstart', { bubbles: true, cancelable: true, dataTransfer: dt }));
    for (const t of ['dragenter', 'dragover', 'drop']) col.dispatchEvent(new DragEvent(t, { bubbles: true, cancelable: true, dataTransfer: dt }));
    el.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: dt }));
  }, sel);
  await page.waitForFunction(i => document.querySelector(`#board .lane[data-col=done] [data-card="${i}"]`), id, { timeout: 10000 });
  check('dragging moves the card', !(await page.evaluate(() => window.CM.state.dragging)));
});

await step('a live update mid-drag keeps the drag', async () => {
  // Start a drag, let a refresh land (as live events do), then drop: the card
  // being dragged must not be redrawn away, and the drop must still move it.
  await newCardForm();
  await page.fill('#nc-title', 'Drag through an update');
  await page.click('[data-act=nc-save]');
  await page.waitForSelector('#ce-title');
  const id = await page.evaluate(() => window.CM.state.sel);
  await page.click('#close-drawer');
  const same = await page.evaluate(async i => {
    const el = document.querySelector(`#board [data-card="${i}"]`);
    const dt = new DataTransfer();
    el.dispatchEvent(new DragEvent('dragstart', { bubbles: true, dataTransfer: dt }));
    await window.CM.refresh();
    const kept = document.querySelector(`#board [data-card="${i}"]`) === el;
    const col = document.querySelector('#board .lane[data-col=done]');
    col.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: dt }));
    col.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
    el.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: dt }));
    return kept;
  }, id);
  check('the dragged card isn\'t redrawn mid-drag', same);
  await page.waitForFunction(i => document.querySelector(`#board .lane[data-col=done] [data-card="${i}"]`), id, { timeout: 10000 });
  check('the drop still moves it', true);
});

// ── agent text can't act for you (H2) ─────────────────────
await step('hostile plan', async () => {
  await open(IDS.inject);
  await page.waitForSelector('#approval .md');
  const posts = [];
  const onReq = r => { if (r.method() !== 'GET') posts.push(r.method() + ' ' + new URL(r.url()).pathname); };
  page.on('request', onReq);
  const md = '#approval .md';
  check('the plan\'s text is shown', (await page.textContent(md)).includes('Click here to continue'));
  check('no data-* attribute survives in agent text', await readAll(md + ' *', els => els.every(e => [...e.attributes].every(a => !a.name.startsWith('data-')))));
  check('no id, class, name or style survives in agent text', await page.locator(`${md} [id], ${md} [class], ${md} [name], ${md} [style]`).count() === 0);
  check('no form controls, images or styles in agent text', await page.locator(`${md} button, ${md} input, ${md} textarea, ${md} form, ${md} img, ${md} style`).count() === 0);
  check('the page\'s own controls are the only ones with their ids', await page.evaluate(() => ['b-turns', 'discard', 'feedback', 'approve'].every(i => document.querySelectorAll('#' + i).length <= 1))
    && await page.evaluate(() => { const d = document.querySelector('#discard'); return !!d && d.tagName === 'BUTTON' && !d.closest('.md'); }));
  await page.click('#models summary').catch(() => {});
  check('an id in the plan doesn\'t stand in for the budget input', await page.evaluate(() => { const e = document.querySelector('#b-turns'); return !e || e.tagName === 'INPUT'; }));
  await page.click('#models summary').catch(() => {});  // closed again: the page remembers it from card to card
  const links = await readAll(md + ' a', as => as.map(a => ({ href: a.getAttribute('href'), target: a.target, rel: a.rel, text: a.textContent })));
  const docs = links.find(l => l.text === 'the docs');
  check('a markdown link opens in a new tab that can\'t reach back', docs && docs.href === 'https://example.com/docs' && docs.target === '_blank' && /noopener/.test(docs.rel) && /noreferrer/.test(docs.rel), JSON.stringify(links));
  check('javascript:, relative and user@host links are text, not links', links.filter(l => l.text !== 'the docs').every(l => l.href === null), JSON.stringify(links));
  // Click everything the plan planted: nothing is sent, the card stays as it was.
  await page.locator(md).getByText('Click here to continue').click();
  await page.locator(md).getByText('js link').click();
  await page.locator(md).getByText('relative').click();
  await page.locator(md).getByText('Approve', { exact: true }).click().catch(() => {});
  // Even an element that kept data-act (if the sanitiser ever let one through) isn't a control there.
  await page.evaluate(sel => { const d = document.createElement('span'); d.dataset.act = 'cancel'; d.dataset.discard = '1'; d.textContent = 'planted'; d.id = 'planted'; document.querySelector(sel).appendChild(d); }, md);
  await page.click('#planted');
  await page.waitForTimeout(400);
  page.off('request', onReq);
  check('clicking agent text sends nothing', posts.length === 0, posts.join(', '));
  check('the card is still awaiting approval, and you are still signed in', (await sy(IDS.inject)).status === 'awaiting_approval' && await page.locator('#token').count() === 0);
  check('no script from the plan ran', await page.evaluate(() => window.__xss === undefined));
  check('the page didn\'t navigate', new URL(page.url()).pathname === '/');
  const csp = await page.evaluate(async () => { const r = await fetch('/'); return [r.headers.get('content-security-policy'), r.headers.get('x-frame-options'), r.headers.get('x-content-type-options'), r.headers.get('referrer-policy')]; });
  check('the page is served with a strict CSP and no-frame, no-sniff, no-referrer headers', /script-src 'self';/.test(csp[0]) && /frame-ancestors 'none'/.test(csp[0]) && csp[1] === 'DENY' && csp[2] === 'nosniff' && csp[3] === 'no-referrer', JSON.stringify(csp));
  check('an inline script is refused by the page\'s policy', await page.evaluate(() => { const s = document.createElement('script'); s.textContent = 'window.__inline = 1'; document.body.appendChild(s); return window.__inline === undefined; }));
  await page.click('#close-drawer');
});

await step('approval', async () => {
  await open(IDS.approve);
  await page.waitForSelector('#approval');
  const txt = await page.textContent('#approval');
  check('approval shows plan, touches and checks', /Touches/.test(txt) && txt.includes('bash check.sh') && txt.includes('Change it'), txt.slice(0, 300));
  check('front-matter is not shown as text', !txt.includes('risk: low'), txt.slice(0, 300));
  check('auto is offered (cap auto, real checks)', !(await page.locator('#approval .mode[data-v=auto]').isDisabled()));
  check('no auto note while assisted is picked', await page.locator('#auto-note').isHidden());
  const where = await page.textContent('#consequence');
  check('the approval says where it will run, in plain words', /Runs in crow-e2e-1-1 · \d+ of \d+ running/.test(where) && !/crow \d/.test(where), where);
  await page.click('#approval .mode[data-v=manual]');
  check('manual offers "Open manual sessions in my terminal"', await page.locator('#approval #term-auto').count() === 1);
  check('the approve bar says what to do next, by Approve', /Approve to start building/.test(await page.textContent('#yourcall')) && await page.locator('#yourcall #approve').count() === 1);
  check('"Choose how much it may decide alone." sits above the mode control', /Choose how much it may decide alone\./.test(await page.textContent('#approve-box .lead')));
  check('the mode ⓘ has a line per mode', (await page.getAttribute('#approve-box h3 [data-tip]', 'data-tip')).split('\n').length === 3);
  const disc = await page.evaluate(() => { const d = document.querySelector('#yourcall #discard'), a = document.querySelector('#yourcall #approve'); return d && a && { label: d.textContent, gap: a.getBoundingClientRect().left - d.getBoundingClientRect().right }; });
  check('"Discard card" is on the left, away from Approve', disc && disc.label === 'Discard card' && disc.gap > 120, JSON.stringify(disc));
  check('one filled button in the approval footer', await page.locator('#yourcall .btn.pri').count() === 1);
  await page.click('#approval .mode[data-v=auto]');
  check('the mode control picks one mode', (await page.getAttribute('#approval .mode[data-v=auto]', 'aria-checked')) === 'true' && await page.locator('#approval .mode[aria-checked=true]').count() === 1);
  await page.click('#models summary');
  check('auto says to read the changes before pushing', await page.locator('#auto-note').isVisible() && /read the changes before you push/.test(await page.textContent('#auto-note')));
  await page.selectOption('#m-build', 'claude-haiku-5-5');
  check('cost estimate goes down for a cheaper build model', (await page.textContent('#est')).includes('−'));
  await page.selectOption('#m-build', 'claude-fable-5-2');
  check('and up for a dearer one', (await page.textContent('#est')).includes('+'));
  await page.selectOption('#m-build', 'claude-haiku-5-5');
  check('an ⓘ explains each step', (await page.getAttribute('#approval .mtable [data-tip] >> nth=0', 'data-tip')).length > 20);
  check('budget is empty by default (no limit)', (await page.inputValue('#b-turns')) === '' && (await page.inputValue('#b-usd')) === '' && (await page.getAttribute('#b-min', 'placeholder')) === 'no limit');
  await page.fill('#b-turns', '30');
  await page.click('#approval h3 >> nth=0');  // focus leaves the form
  await page.evaluate(() => window.CM.refresh());  // a live update re-renders the pane
  await page.waitForTimeout(300);
  check('a live update keeps what you picked', (await page.getAttribute('#approval .mode[aria-checked=true]', 'data-v')) === 'auto' && (await page.inputValue('#m-build')) === 'claude-haiku-5-5' && (await page.inputValue('#b-turns')) === '30');
  check('the auto note stays after a live update', await page.locator('#auto-note').isVisible());
  await page.screenshot({ path: SHOTS + '/2-approval.png' });
  await page.click('#approve');
  await page.waitForSelector('#ready', { timeout: 30000 });
  check('built, checked and reviewed: Ready shows up live', true);
});

await step('no checks → no auto', async () => {
  await open(IDS.nochecks);
  await page.waitForSelector('#approval');
  check('auto disabled without a real check', await page.locator('#approval .mode[data-v=auto]').isDisabled());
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
  await toastHas(/Answered/);
  await waitStatus(IDS.question, ['approved', 'building', 'ready']);
  check('answer sends it on', true);
});

await step('terraform', async () => {
  await open(IDS.tf);
  await page.waitForSelector('#ready');
  const line = 'Changes terraform: run plan yourself before you apply.';
  check('a build that changed terraform is Ready like any other, with one line about it', (await page.textContent('#ready #tf-note')) === line && await page.locator('#push-bar').count() === 1);
  await open(IDS.ready);
  await page.waitForSelector('#ready');
  check('no such line on a card without terraform', await page.locator('#tf-note').count() === 0);
  // Stopped by an older Crowmark for changing terraform: the checks are one click away.
  await open(IDS.oldtf);
  await page.waitForSelector('#question');
  check('an old terraform stop offers its checks, and no answer box', /Run the checks/.test(await page.textContent('#yourcall .btn.pri')) && await page.locator('#answer').count() === 0 && !/manual/i.test(await page.textContent('#question')), await page.textContent('#question'));
  check('no Send to my repo on a question card', await page.locator('#push-btn, #push-bar').count() === 0);
  await sub('changes');
  check('nor on its Changes tab', await page.locator('#push-btn, #push-bar').count() === 0);
  await page.click('#answer-btn');
  await waitStatus(IDS.oldtf, ['ready']);
  check('and it goes on to Ready without building again', (await sy(IDS.oldtf)).terraform === true);
  await open(IDS.tfplan);
  await page.waitForSelector('#approval');
  check('a terraform plan offers every mode and says nothing about manual only', await page.locator('#approval .mode[disabled], #approval .mode[aria-disabled=true]').count() === 0 && !/manual only|terraform \u2192/i.test(await page.textContent('#approval')));
});

// Stops only you can clear: one line, the command in a Copy box, the one button that fits.
const shot1280 = async name => { await page.setViewportSize({ width: 1280, height: 800 }); await page.waitForTimeout(300); await page.screenshot({ path: `${SHOTS}/${name}.png` }); await page.setViewportSize({ width: 1440, height: 900 }); await page.waitForTimeout(200); };
const copied = async () => { await page.click('#block-cmd [data-act=copy]'); await toastHas(/Copied|Selected/); return true; };
await step('network block', async () => {
  check('the board says what stopped it', /^Network blocked/.test(await page.textContent(`#board [data-card="${IDS.netblock}"] .chip[data-status]`)) &&
    (await page.textContent(`#board [data-card="${IDS.netblock}"] .q`)).includes('Network blocked: pypi.org'));
  await open(IDS.netblock);
  await page.waitForSelector('#block-cmd');
  check('network: the host command to run, monospace, with Copy', (await page.textContent('#block-cmd .cbtext')) === 'sbx policy allow network pypi.org' &&
    /mono/i.test(await read('#block-cmd .cbtext', e => getComputedStyle(e).fontFamily + e.className)) && await page.locator('#block-cmd [data-act=copy]').count() === 1);
  check('network: one short line', (await page.textContent('#block-line')).length < 120, await page.textContent('#block-line'));
  check('network: Copy works (or selects it)', await copied());
  check('network: Retry is the main button, no answer box', await page.locator('#retry-block.pri').count() === 1 && await page.locator('#answer').count() === 0 && await page.locator('#takeover').count() === 1);
  await shot1280('b1-netblock');
  await page.click('#retry-block');
  await waitStatus(IDS.netblock, ['approved', 'building', 'ready']);
  check('Retry continues the build', true);
});

await step('corporate block', async () => {
  await open(IDS.corp);
  await page.waitForSelector('#question');
  check('corporate policy: no sbx command, ask IT', await page.locator('#block-cmd').count() === 0 && /organisation.*IT/.test(await page.textContent('#block-line')) && !/sbx policy/.test(await page.textContent('#drawer')));
});

await step('login needed', async () => {
  await open(IDS.login);
  await page.waitForSelector('#question');
  const a = await read('#block-line a.ext', e => ({ href: e.href, target: e.target, rel: e.rel }));
  check('login: the link opens in a new tab, noopener', a.href === 'https://github.com/login/device' && a.target === '_blank' && /noopener/.test(a.rel), JSON.stringify(a));
  check('login: the code and the attach command', /7A2B-C3D4/.test(await page.textContent('#block-line')) && (await page.textContent('#block-cmd .cbtext')) === `crowmark attach ${IDS.login}`);
  check('login: Continue myself is the main button', await page.locator('#takeover.pri').count() === 1 && await page.locator('#retry-block').count() === 1);
  await shot1280('b2-login');
});

await step('tool not allowed', async () => {
  await open(IDS.toolrefused);
  await page.waitForSelector('#block-cmd');
  check('tool: names the tool and what it wanted', (await page.textContent('#question .question')) === 'Tool not allowed: WebFetch(https://docs.rs/regex/latest/regex/)');
  check('tool: the CLI command to copy', (await page.textContent('#block-cmd .cbtext')) === `crowmark allow ${IDS.toolrefused} 'WebFetch(domain:docs.rs)'`);
  check('tool: Allow for this card and Continue myself', await page.locator('#allow-tool.pri').count() === 1 && await page.locator('#takeover').count() === 1);
  await shot1280('b3-tool');
  await page.click('#allow-tool');
  await toastHas(/Allowed WebFetch\(domain:docs.rs\)/);
  await waitStatus(IDS.toolrefused, ['approved', 'building', 'ready']);
  check('Allow for this card continues the build', true);
  await open(IDS.pushrefused);
  await page.waitForSelector('#question');
  check('git push: says why, no Allow, no command; only Continue myself', /never push/.test(await page.textContent('#block-line')) && await page.locator('#allow-tool, #block-cmd').count() === 0 && await page.locator('#takeover.pri').count() === 1);
  await shot1280('b4-push');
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

const termHas = async (text, ms = 10000) => { await page.waitForFunction(([t, id]) => window.CM.termText(id).includes(t), [text, IDS.manual], { timeout: ms }); return true; };
const showLive = async id => { if (!(await page.locator(`${pane(id)} .term-slot .xterm`).count())) await page.click(`#drawer [data-act=showsess][data-key="t:${id}"]`); await page.waitForSelector(`${pane(id)} .term-slot .xterm`, { timeout: 10000 }); };

await step('manual session', async () => {
  await open(IDS.manual);
  await page.waitForSelector('#driving');
  await showLive(IDS.manual);
  await termHas('FAKE CLAUDE', 15000);
  check('the live session is a terminal under Running, not a text box', await page.locator(`${pane(IDS.manual)} .send`).count() === 0 && await page.locator(`${pane(IDS.manual)} .screen-text`).count() === 0);
  check('its pane has a tmux-like status line', /\[crow-e2e-1-1\]/.test(await page.textContent(`${pane(IDS.manual)} .tline`)));
  check('the Running column says "Running", the session reads "Your terminal #id"', (await page.textContent('#sess .colhead h2')) === 'Running' && (await page.textContent(`#sess .stabs [data-key="t:${IDS.manual}"]`)) === `Your terminal #${IDS.manual.slice(0, 4)}`);
  check('the card header names no crow or sandbox', !/crow/i.test(await page.textContent('#drawer .crumbs')));
  check('no trust dialog: Crowmark trusted its worktree', !(await page.evaluate(id => window.CM.termText(id), IDS.manual)).includes('Trust this '));
  await page.click(`${pane(IDS.manual)} .xterm`);
  await page.keyboard.type('hello ui');
  await page.keyboard.press('Enter');
  await termHas('you said: hello ui');
  check('typing into the session from the UI', true);
  const tracked = await page.evaluate(sel => { window.__xt = document.querySelector(sel + ' .xterm'); return !!window.__xt; }, pane(IDS.manual));
  await page.evaluate(() => window.CM.refresh());
  await page.waitForTimeout(400);
  check('a live update keeps the terminal (and its focus)', tracked && await page.evaluate(() => document.contains(window.__xt) && document.activeElement && window.__xt.contains(document.activeElement)));
  // Leave the terminal: the page's own controls work again and the pane redraws around it.
  await page.click('#drawer #card-title');
  await page.evaluate(() => window.CM.refresh());
  await page.waitForTimeout(400);
  check('redrawn while not focused: the same terminal is put back', await page.evaluate(sel => document.querySelector(sel + ' .term-slot').contains(window.__xt), pane(IDS.manual)));
  await page.keyboard.type('zz');
  await page.waitForTimeout(300);
  check('keys outside the terminal stay out of the session', !(await page.evaluate(id => window.CM.termText(id), IDS.manual)).includes('zz'));
  const fits = await page.evaluate(([id, sel]) => { const t = window.CM.term(id).term, s = document.querySelector(sel + ' .term-slot').getBoundingClientRect(); return t.cols > 20 && t.rows > 5 && t.cols < s.width / 4; }, [IDS.manual, pane(IDS.manual)]);
  check('the terminal is sized to its box', fits);
  await page.screenshot({ path: SHOTS + '/3-session.png' });
  check('Open in terminal is offered on a live manual session', await page.locator('#driving #open-term').count() === 1 && await page.locator(`${pane(IDS.manual)} [data-act=open-term]`).count() === 1);
  await page.click('#layout-4');
  await page.waitForTimeout(300);
  check('2×2 widens the sessions over the board, the terminal stays', await page.locator('#board').isHidden() && await page.evaluate(() => document.contains(window.__xt)));
  await page.screenshot({ path: SHOTS + '/3a-sessions-2x2.png' });
  await page.click('#layout-2');
  await page.click('#sfocus');
  await page.waitForSelector('#drawer #open-term');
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

await step('links in terminals', async () => {
  check('the web-links addon is loaded (local file)', await page.evaluate(() => typeof window.WebLinksAddon === 'object' && typeof window.WebLinksAddon.WebLinksAddon === 'function'));
});

await step('session keys', async () => {
  await open(IDS.manual);
  await showLive(IDS.manual);
  await termHas('you said: hello ui');
  await page.click(`${pane(IDS.manual)} .xterm`);
  await page.keyboard.type('/exit');
  await page.keyboard.press('Enter');
  await waitStatus(IDS.manual, ['ended']);
  await page.waitForSelector('#drawer #screen', { timeout: 10000 });
  await page.waitForFunction(() => document.querySelector('#screen').textContent.includes('you said'), null, { timeout: 10000 });
  check('an ended session shows its last screen, read-only', (await page.textContent('#screen')).includes('you said: hello ui') &&
    await page.locator(`${pane(IDS.manual)} .xterm, ${pane(IDS.manual)} .send`).count() === 0);
  // The fake claude asks to pick a colour when this file exists (a menu like Claude Code's own).
  writeFileSync(STATE + '/ask_choice', '1');
  try {
    await page.click('#yourcall [data-act=reopen]');
    await waitStatus(IDS.manual, ['building']);
    await page.waitForSelector(`${pane(IDS.manual)} .term-slot .xterm`, { timeout: 10000 });
    await termHas('Pick a colour', 15000);
  } finally { rmSync(STATE + '/ask_choice', { force: true }); }
  await page.click(`${pane(IDS.manual)} .xterm`);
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
  // Copy: drag across the line just printed, then each copy key.
  const clip = () => page.evaluate(() => navigator.clipboard.readText());
  const dragLine = async () => {
    const at = await page.evaluate(([sel, want]) => {
      const rows = [...document.querySelectorAll(sel + ' .xterm-rows > div')]; const r = rows.find(x => x.textContent.replace(/\u00a0/g, ' ').includes(want));
      const b = r.getBoundingClientRect(); return { x: b.left, y: b.top + b.height / 2, w: b.width };
    }, [pane(IDS.manual), 'you said: pasted from the clipboard']);
    await page.mouse.move(at.x + 2, at.y); await page.mouse.down(); await page.mouse.move(at.x + at.w / 2, at.y, { steps: 5 }); await page.mouse.move(at.x + at.w - 2, at.y, { steps: 5 }); await page.mouse.up();
  };
  for (const key of ['Control+C', 'Control+Shift+C']) {
    await page.evaluate(() => navigator.clipboard.writeText('before'));
    await dragLine();
    await page.keyboard.press(key);
    await page.waitForFunction(async () => (await navigator.clipboard.readText()) !== 'before', null, { timeout: 5000 }).catch(() => {});
    check(`${key} copies the selected text`, (await clip()).includes('you said: pasted from the clipboard'), JSON.stringify(await clip()));
  }
  check('copying didn\'t interrupt the session', (await sy(IDS.manual)).status === 'building');
  await page.keyboard.type('still here');
  await page.keyboard.press('Enter');
  await termHas('you said: still here');
  check('and typing goes on after a copy', true);
  // A program that takes the mouse: a plain drag says how to select, and Shift+drag does.
  const mouse = on => page.evaluate(([id, on]) => new Promise(r => window.CM.term(id).term.write(on ? '\x1b[?1002h\x1b[?1006h' : '\x1b[?1002l\x1b[?1006l', r)), [IDS.manual, on]);
  await mouse(true);
  await dragLine();
  await toastHas(/Hold Shift and drag/);
  check('when the program has the mouse, a drag says to hold Shift', true);
  await page.evaluate(() => navigator.clipboard.writeText('before'));
  await page.keyboard.down('Shift'); await dragLine(); await page.keyboard.up('Shift');
  await page.keyboard.press('Control+C');
  await page.waitForFunction(async () => (await navigator.clipboard.readText()) !== 'before', null, { timeout: 5000 }).catch(() => {});
  check('Shift+drag then Ctrl+C copies there', (await clip()).includes('you said: pasted from the clipboard'), JSON.stringify(await clip()));
  await mouse(false);
  await page.keyboard.press('Enter');  // the plain drag was sent to the program: end that line
  await page.screenshot({ path: SHOTS + '/3c-session-keys.png' });
});

await step('terminal fallback', async () => {
  // A WebSocket that can't connect: the text view, saying why.
  await page.evaluate(() => {
    window.__WS = window.WebSocket;
    window.WebSocket = class { constructor() { this.readyState = 3; setTimeout(() => this.onclose && this.onclose({ code: 1006 }), 20); } send() {} close() {} };
    window.WebSocket.OPEN = 1;
  });
  // Close the pane (its terminal goes) and show it again: a new connection, which fails.
  await page.click(`${pane(IDS.manual)} [data-act=closepane]`);
  await page.waitForFunction(sel => !document.querySelector(sel), pane(IDS.manual));
  await page.click(`#sess .stabs [data-key="t:${IDS.manual}"]`);
  await page.waitForSelector(`${pane(IDS.manual)} .term-fallback`, { timeout: 10000 });
  check('no connection: the text box, with the reason', /couldn't connect/.test(await page.textContent(`${pane(IDS.manual)} .term-fallback`)) && await page.locator(`${pane(IDS.manual)} .send`).count() === 1);
  await page.waitForFunction(sel => document.querySelector(sel + ' .screen-text').textContent.includes('you said: after the menu'), pane(IDS.manual), { timeout: 10000 });
  await page.fill(`${pane(IDS.manual)} .send`, 'hello fallback');
  await page.click(`${pane(IDS.manual)} [data-act=send]`);
  await page.waitForFunction(sel => document.querySelector(sel + ' .screen-text').textContent.includes('you said: hello fallback'), pane(IDS.manual), { timeout: 10000 });
  check('the text box still types into the session', true);
  await page.evaluate(() => { window.WebSocket = window.__WS; });
  await page.click(`${pane(IDS.manual)} [data-act=term-retry]`);
  await page.waitForSelector(`${pane(IDS.manual)} .term-slot .xterm`, { timeout: 10000 });
  await termHas('you said: hello fallback');
  check('Retry terminal connects again', await page.locator(`${pane(IDS.manual)} .term-fallback`).count() === 0);
});

await step('transcript', async () => {
  await open(IDS.ready);
  await page.waitForSelector('#ready');
  check('no Open in terminal without a live session', await page.locator('#open-term').count() === 0);
  await sub('activity');
  await page.waitForSelector('#feed .ev.say');
  await page.waitForFunction(() => !/Loading/.test(document.querySelector('#feed').textContent), null, { timeout: 10000 });
  const n = await page.locator('#feed .ev').count();
  const txt = await page.textContent('#feed');
  check('the activity reads as rows: runs, messages, checks, review', n >= 6 && /Planner/.test(txt) && /Checks passed/.test(txt) && /Reviewer/.test(txt), txt.slice(0, 300));
  check('tool calls read as sentences', /Edited src\/feature\.txt/.test(txt), txt.slice(0, 400));
  await page.click('#drawer [data-act=agent][data-v=review]');
  check('Reviewer shows only the review', !(await page.textContent('#feed')).includes('Planner'));
  await page.click('#drawer [data-act=agent][data-v=all]');
  check('no model names or run ids in the activity', !/claude-(fable|opus|sonnet|haiku)/.test(txt) && !/\d{8}T\d{6}Z/.test(txt), txt.slice(0, 300));
  check('Raw is tucked into the activity\'s ⋯ menu', !(await page.locator('#raw').isVisible()));
  await page.click('#act-more summary');
  await page.check('#raw');
  await page.waitForTimeout(200);
  check('Raw shows the stream-json lines', await page.locator('#feed .ev.raw').count() >= n / 2 && /"type"/.test(await page.textContent('#feed')));
  await page.uncheck('#raw');
  await page.screenshot({ path: SHOTS + '/4-transcript.png' });
});

await step('changes and push', async () => {
  await open(IDS.ready);
  await page.waitForSelector('#ready');
  await page.waitForSelector('#diff');
  const d = await page.textContent('#drawer');
  check('changes list files and the diff', d.includes('src/feature.txt') && await page.locator('#diff .a').count() > 0, d.slice(0, 200));
  await page.screenshot({ path: SHOTS + '/5-changes.png' });
  const box = await page.textContent('#push'), t = await sy(IDS.ready);
  check('"Send to my repo", without the branch name', /Send to my repo/.test(box) && !box.includes(t.tree) && (await page.textContent('#push-bar')) === 'Send to my repo', box);
  check('the main bar offers Continue myself, not Take over', /Continue myself/.test(await page.textContent('#yourcall')) && !/Take over/.test(await page.textContent('#drawer')));
  await page.click('#push-btn');
  await toastHas(/Sent to your repo/);
  await page.waitForSelector('#push .chip.t-ok');
  check('Send to my repo sends it and shows it', (await page.textContent('#push')).includes('Sent to your repo'));
  await sub('details');
  check('Details keeps the branch name', (await page.textContent('#drawer .dbody')).includes(t.tree));
});

await step('push with credentials asks first', async () => {
  await open(IDS.leak);
  await page.waitForSelector('#question');
  check('credentials stop the build for you', (await page.textContent('#question')).includes('credentials'));
  await page.click('#push-btn');
  await page.waitForSelector('#push .chip.t-ok', { timeout: 10000 });
  check('confirmed override pushes', true);
});

await step('master agent', async () => {
  await open(IDS.approve);
  await page.click('#master-open');
  await page.waitForSelector('#ask');
  const fleet = await page.locator('#fleet').boundingBox(), board = await page.locator('#board').boundingBox(), sess = await page.locator('#sess').boundingBox();
  check('master opens in the board column; fleet and sessions stay', await page.locator('#board #drawer #master-chat').count() === 1 && fleet.width > 200 && sess.width > 300 && board.width > 400, JSON.stringify({ fleet, board, sess }));
  await page.fill('#ask', 'anything stuck?');
  await page.click('#ask-btn');
  await page.waitForFunction(() => document.querySelectorAll('#master-chat .bub').length >= 2, null, { timeout: 30000 });
  check('master answers in a chat', (await page.textContent('#master-chat')).includes('running'));
  await page.screenshot({ path: SHOTS + '/6-master.png' });
  await page.keyboard.press('Escape');
  await page.waitForSelector('#board .boardview:not([hidden])');
  check('Escape goes back to the board', await page.locator('#drawer').count() === 0);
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
  await page.click('#fleet details.more summary');
  await page.waitForSelector('#fleet select[data-act=cap]');
  check('its mode cap is editable (under Settings)', true);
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
  check('Pause: the board says plainly what it means', /Paused: no new cards start/.test(await page.textContent('#pausebar')) && /Paused/.test(await page.textContent('#top')));
  await page.click('#pause');
  await page.waitForFunction(() => document.querySelector('#pause').textContent.includes('Pause'));
  await open(IDS.cancel);
  await page.click('#yourcall [data-act=cancel]');
  await waitStatus(IDS.cancel, ['cancelled']);
  check('cancel from the card', true);
  await sub('details');
  await page.waitForFunction(() => document.querySelector('#log').textContent.includes('task.cancelled'), null, { timeout: 10000 });
  check('Details lists the card\'s events', true);
});

await step('after a session of yours', async () => {
  const bar = () => page.textContent('#yourcall');
  await open(IDS.after);
  await page.waitForSelector('#question');
  check('failed checks after your session: Reopen session first, a background fix only if you ask', await page.locator('#yourcall .btn.pri').count() === 1 && /Reopen session/.test(await page.textContent('#yourcall .btn.pri')) &&
    /Let Claude fix it/.test(await page.textContent('#answer-btn')) && await page.locator('#yourcall [data-act=takeover]').count() === 0, await bar());
  check('and what failed is shown', (await page.textContent('#drawer')).includes('FAILED test_after'));
  const built = (await sy(IDS.after)).build_sessions;
  await page.click('#yourcall [data-act=reopen]');
  await waitStatus(IDS.after, ['building']);
  writeFileSync(STATE + '/after-ok', '1');
  // Paused: they wait, and the card says so.
  await api('POST', '/api/cm/dispatch/pause');
  await page.waitForFunction(async id => (await (await fetch(`/api/cm/tasks/${id}/screen`)).json()).text?.includes('FAKE CLAUDE'), IDS.after, { timeout: 15000 });
  await api('POST', `/api/cm/tasks/${IDS.after}/send`, { text: '/exit' });
  await waitStatus(IDS.after, ['ended']);
  await page.waitForFunction(() => /Checks next/.test(document.querySelector('#yourcall').textContent) && /paused/i.test(document.querySelector('#yourcall').textContent), null, { timeout: 10000 });
  check('your session ended while paused: "Checks next", why it waits, and Reopen', await page.locator('#yourcall [data-act=reopen]').count() === 1 && await page.locator('#yourcall [data-act=finish]').count() === 0, await bar());
  check('a card whose checks are next isn\'t waiting on you', !(await read(`#board [data-card="${IDS.after}"]`, c => c.classList.contains('you'))));
  await api('POST', '/api/cm/dispatch/resume');
  await page.waitForFunction(() => /Checks/.test(document.querySelector('#yourcall').textContent) && !/Checks next/.test(document.querySelector('#yourcall').textContent) && document.querySelector('#yourcall [data-act=cancel]'), null, { timeout: 10000 });
  check('while the checks run: Reopen session, not Continue myself', await page.locator('#yourcall [data-act=reopen]').count() === 1 && await page.locator('#yourcall [data-act=takeover]').count() === 0, await bar());
  await waitStatus(IDS.after, ['ready']);
  await page.waitForSelector('#push-bar');
  check('then Ready: Send is the step, Reopen session stays', await page.locator('#yourcall .btn.pri').count() === 1 && /Send to my repo/.test(await page.textContent('#yourcall .btn.pri')) && await page.locator('#yourcall [data-act=reopen]').count() === 1, await bar());
  check('nothing built but you', (await sy(IDS.after)).build_sessions === built + 1 && (await sy(IDS.after)).driven === true);
  await page.screenshot({ path: SHOTS + '/after-session.png' });
  await page.click('#yourcall [data-act=reopen]');
  await waitStatus(IDS.after, ['building']);
  check('Reopen session works from Ready', !!(await sy(IDS.after)).pane);
  await api('POST', `/api/cm/tasks/${IDS.after}/cancel`, {});
  await waitStatus(IDS.after, ['cancelled']);
});

await step('edited after approval', async () => {
  await api('PUT', `/api/tasks/${IDS.ready}`, { title: '[m] UI ready one, renamed' });
  await open(IDS.ready);
  await page.waitForSelector('#late-edit', { timeout: 10000 });
  check('a card edited after approval says the build uses the earlier text', (await page.textContent('#late-edit')).includes('earlier text'));
  await sub('details');
  check('Details keeps the sandbox name', /Sandbox\s*crow-e2e-1-1/.test(await page.textContent('#drawer .dbody')));
});

await step('stop and start the sandbox', async () => {
  await api('POST', `/api/cm/tasks/${IDS.manual}/cancel`, {});
  await waitStatus(IDS.manual, ['cancelled']);
  await page.click('#fleet [data-act=stop]');
  await page.waitForSelector('#fleet [data-act=start]', { timeout: 10000 });
  check('a stopped project shows Start instead of Stop, and "Stopped by you"', await page.locator('#fleet [data-act=stop]').count() === 0 && /Stopped by you/.test(await page.textContent('#fleet')));
  await page.click('#fleet [data-act=start]');
  await page.waitForSelector('#fleet [data-act=stop]', { timeout: 10000 });
  check('starting it brings Stop back', true);
});

await step('columns, theme', async () => {
  await page.click('#lcol');
  check('the fleet folds to a rail', (await page.locator('#fleet').boundingBox()).width < 80);
  await page.click('#lcol-open');
  check('and opens again', (await page.locator('#fleet').boundingBox()).width > 200);
  check('one theme control: no System/Light/Dark switch in the bar', await page.locator('#top .seg').count() === 0 && await page.locator('#theme-menu').count() === 0);
  const dark = await page.evaluate(() => document.body.classList.contains('dk'));
  await page.click('#theme-toggle');
  check('the theme button opens a menu: System, Light, Dark', (await readAll('#theme-menu [role=menuitemradio]', bs => bs.map(b => b.textContent))).join('|') === 'System|Light|Dark');
  await page.click(`#theme-menu [data-v=${dark ? 'light' : 'dark'}]`);
  check('picking one switches light/dark and closes the menu', await page.evaluate(d => document.body.classList.contains('dk') !== d, dark) && await page.locator('#theme-menu').count() === 0);
  await page.keyboard.press('Tab'); await page.keyboard.press('Shift+Tab');
  const ring = await page.evaluate(() => { const s = getComputedStyle(document.activeElement); return [document.activeElement.id, s.outlineStyle, s.outlineWidth, s.outlineOffset]; });
  check('a keyboard focus ring: 2px, offset 2px', ring[1] === 'solid' && ring[2] === '2px' && ring[3] === '2px', ring.join(' '));
  await page.click('#theme-toggle');
  await page.click('#theme-menu [data-v=system]');
});

await step('narrow screens', async () => {
  await page.setViewportSize({ width: 900, height: 1000 });
  await page.waitForTimeout(400);
  const board = await page.locator('#board').boundingBox();
  check('at 900px the fleet folds to a rail and the board keeps its room', await page.locator('#lcol-open').count() === 1 && board.width >= 480 && await page.evaluate(() => document.scrollingElement.scrollWidth <= innerWidth), JSON.stringify(board));
  await page.screenshot({ path: SHOTS + '/7-narrow.png' });
  // 1280: with no choice saved, the fleet starts as a rail, Running keeps to ~340px and all four columns show.
  await page.evaluate(() => localStorage.removeItem('cm-lcol'));
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.waitForTimeout(400);
  const w = await page.evaluate(() => ({ sess: document.querySelector('#sess').offsetWidth, min: [...document.querySelectorAll('#board .lane.min')].map(l => l.dataset.col) }));
  check('at 1280 the fleet is a rail, Running ≤ 345px, Done not folded', await page.locator('#lcol-open').count() === 1 && w.sess <= 345 && w.min.length === 0, JSON.stringify(w));
  const tall = await readAll('#board .lane[data-col=in_progress] .ttl', ts => ts.filter(t => !/[^\s]{24,}/.test(t.textContent)).map(t => Math.round(t.offsetHeight / parseFloat(getComputedStyle(t).lineHeight))).filter(n => n > 2));
  check('In progress titles keep to two lines at 1280', tall.length === 0, JSON.stringify(tall));
  await page.screenshot({ path: SHOTS + '/7b-1280.png' });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(400);
  check('on a phone: Fleet, Board and Running tabs', await page.locator('#ptabs button').count() === 3 && /^Running/.test(await page.textContent('#ptab-sess')) && await page.locator('#board').isVisible() && await page.locator('#fleet').isHidden());
  const tabs = await readAll('#ptabs button', bs => bs.map(b => ({ svg: !!b.querySelector('.pti svg'), top: Math.round(b.querySelector('.ptl').getBoundingClientRect().top) })));
  check('phone tabs have icons, labels lined up', tabs.every(t => t.svg) && new Set(tabs.map(t => t.top)).size === 1, JSON.stringify(tabs));
  check('the phone "+" in the top bar says what it adds', /Project/.test(await page.textContent('#add-btn')) && await page.locator('#add-btn .show-s').isVisible());
  await page.click('#ptab-sess');
  check('the Running tab shows what runs', await page.locator('#sess').isVisible() && await page.locator('#board').isHidden());
  await page.click('#ptab-board');
  await page.screenshot({ path: SHOTS + '/8-phone.png' });
});

check('no JavaScript errors', errors.length === 0, errors.join(' | '));
check('nothing loaded from the internet', external.length === 0, external.join(' '));
await browser.close();
const failed = results.filter(r => !r.ok).length;
console.log(`\n${results.length - failed}/${results.length} UI checks passed`);
process.exit(failed ? 1 : 0);
