// Takes the quickstart screenshots. Run through docs_shots.py.
import { createRequire } from 'node:module';
import { existsSync } from 'node:fs';

const PW = process.env.PW_DIR || process.cwd();
const { chromium } = createRequire(PW + '/package.json')('playwright');
const LIBS = PW + '/.browser-libs/root/';
const env = { ...process.env };
if (existsSync(LIBS)) env.LD_LIBRARY_PATH = [LIBS + 'usr/lib/x86_64-linux-gnu', LIBS + 'lib/x86_64-linux-gnu', env.LD_LIBRARY_PATH].filter(Boolean).join(':');
if (existsSync(PW + '/.browser-libs/fonts.conf')) env.FONTCONFIG_FILE = PW + '/.browser-libs/fonts.conf';
const BASE = process.env.SY_URL, TOKEN = process.env.SY_TOKEN, IDS = JSON.parse(process.env.SY_IDS), OUT = process.env.OUT;

const browser = await chromium.launch({ env, args: ['--disable-dev-shm-usage'] });
const page = await browser.newPage({ viewport: { width: 1440, height: 860 } });
const open = async id => { await page.click(`#board [data-card="${id}"]`); await page.waitForFunction(i => window.CM.state.sel === i && document.querySelector('#pane h2'), id); };
const sub = async name => { await page.click(`#pane .sub button:has-text("${name}")`); };
// Toasts ("Sent") would cover the board in the shots.
const shot = async name => { await page.evaluate(() => document.querySelector('#toast')?.classList.remove('show')); await page.waitForTimeout(300); await page.screenshot({ path: OUT + '/' + name }); };

await page.goto(BASE + '/');
await page.screenshot({ path: OUT + '/0-sign-in.png' });
await page.fill('#token', TOKEN);
await page.keyboard.press('Enter');
await page.waitForSelector('#shell');
await page.evaluate(id => localStorage.setItem('cm-project', id), IDS.project);
await page.reload();
await page.waitForSelector('#board .card');
await page.waitForTimeout(500);
await shot('1-board.png');

await open(IDS.approve);
await page.waitForSelector('#pane [data-act=approve]');
await shot('2-approve.png');

await open(IDS.manual);
await page.waitForSelector('#pane #term-slot .xterm', { timeout: 15000 });
await page.click('#pane .xterm');
await page.keyboard.type('Use the native date input on Safari, and keep the polyfill for the rest.');
await page.keyboard.press('Enter');
await page.waitForFunction(() => /Safari has/.test(window.CM.termText()), null, { timeout: 15000 });
await page.click('#pane h2');
await page.waitForSelector('#pane #open-term');
await shot('3-session.png');

await open(IDS.ready);
await sub('Changes');
await page.waitForTimeout(800);
await page.waitForSelector('#pane .sub button.on:has-text("Changes")');
await shot('4-changes.png');

await browser.close();
console.log('shots in', OUT);
