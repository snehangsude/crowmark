// Crowmark UI: three columns. Fleet on the left (a project's crows, their
// sandboxes and what runs in each), the board in the middle (opening a card
// swaps the board for the card), live sessions on the right (real terminals
// for manual sessions, the activity stream for headless runs).
// Live updates come over /api/cm/stream (server-sent events).
// Everything from the server is escaped (E/A) or sanitised markdown (MD).
'use strict';
(() => {
  const $ = (s, el = document) => el.querySelector(s);
  const $$ = (s, el = document) => [...el.querySelectorAll(s)];
  const E = s => String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  const A = s => E(s).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  // Agent-written markdown: no forms, inputs, images (tracking) or styles.
  const PURIFY = { FORBID_TAGS: ['form', 'input', 'button', 'textarea', 'select', 'img', 'picture', 'video', 'audio', 'iframe', 'style', 'svg', 'math'], FORBID_ATTR: ['style'] };
  const MD = t => window.marked && window.DOMPurify ? DOMPurify.sanitize(marked.parse(String(t ?? '')), PURIFY) : `<pre>${E(t)}</pre>`;
  const COLS = [['backlog', 'Backlog'], ['todo', 'To do'], ['in_progress', 'In progress'], ['done', 'Done']];
  const MODELS = ['claude-fable-5-2', 'claude-opus-5-5', 'claude-sonnet-5-5', 'claude-haiku-5-5'];
  // Rough list prices (USD per M tokens, in/out), only for the +/- estimate.
  const PRICE = { 'claude-fable-5-2': [8, 40], 'claude-opus-5-5': [4, 20], 'claude-sonnet-5-5': [2, 10], 'claude-haiku-5-5': [0.1, 0.5] };
  const STEPS = [
    { k: 'plan', name: 'Plan', share: 0.15, help: 'Reads the code and writes the plan (read-only). Picked on the card; already ran.' },
    { k: 'build', name: 'Build', share: 0.55, help: 'The main agent that edits code in the card\'s worktree. Most of the spend.' },
    { k: 'sub', name: 'Sub-agents', share: 0.15, help: 'Helpers the build agent starts for searches and side tasks. If you take over, they finish and report back.' },
    { k: 'auto', name: 'Auto-answer', share: 0.05, help: 'Auto mode only: answers bounded technical questions from the plan and code. Product calls always come to you.' },
    { k: 'review', name: 'Review', share: 0.10, help: 'Reads the final diff in its own read-only worktree; approves or asks for changes.' },
  ];
  const STATUS = {
    queued: ['Queued', 'idle'], blocked: ['Blocked', 'bad'], planning: ['Planning', 'run'], awaiting_approval: ['Approve plan', 'you'],
    approved: ['Approved', 'idle'], building: ['Building', 'run'], ended: ['Session ended', 'you'], needs_you: ['Needs you', 'you'],
    ready: ['Ready', 'you'], done: ['Done', 'ok'], failed: ['Failed', 'bad'], cancelled: ['Cancelled', 'idle'],
  };
  const STAGES = ['Plan', 'Approve', 'Build', 'Checks', 'Review', 'Ready', 'Push'];
  const KIND = { plan: 'Plan', build: 'Build', review: 'Review', auto_answer: 'Auto-answer', checks: 'Checks', manual: 'Manual', external: 'Your session' };
  const svg = (w, body, fill) => `<svg width="${w}" height="${w}" viewBox="0 0 24 24" fill="${fill ? 'currentColor' : 'none'}" stroke="${fill ? 'none' : 'currentColor'}" stroke-width="2" aria-hidden="true">${body}</svg>`;
  const ICON = {
    info: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><circle cx="12" cy="12" r="9"></circle><path d="M12 11 L12 16.5"></path><circle cx="12" cy="7.8" r="0.6" fill="currentColor"></circle></svg>',
    term: svg(14, '<path d="M4 17 L10 11 L4 5"></path><path d="M12 19 L20 19"></path>'),
    expand: svg(14, '<path d="M14 4 L20 4 L20 10"></path><path d="M10 20 L4 20 L4 14"></path><path d="M20 4 L13 11"></path><path d="M4 20 L11 13"></path>'),
    shrink: svg(14, '<path d="M20 10 L14 10 L14 4"></path><path d="M4 14 L10 14 L10 20"></path><path d="M14 10 L21 3"></path><path d="M10 14 L3 21"></path>'),
    close: svg(14, '<path d="M6 6 L18 18"></path><path d="M18 6 L6 18"></path>'),
    back: svg(14, '<path d="M15 6 L9 12 L15 18"></path>'),
    left: svg(16, '<path d="M11 6 L5 12 L11 18"></path><path d="M19 6 L13 12 L19 18"></path>'),
    right: svg(16, '<path d="M13 6 L19 12 L13 18"></path><path d="M5 6 L11 12 L5 18"></path>'),
    sun: svg(16, '<circle cx="12" cy="12" r="4"></circle><path d="M12 2 L12 4 M12 20 L12 22 M2 12 L4 12 M20 12 L22 12 M4.9 4.9 L6.3 6.3 M17.7 17.7 L19.1 19.1 M4.9 19.1 L6.3 17.7 M17.7 6.3 L19.1 4.9"></path>'),
    moon: svg(16, '<path d="M20 14.5 A8 8 0 1 1 9.5 4 A6.5 6.5 0 0 0 20 14.5 Z"></path>'),
    pause: svg(13, '<rect x="6" y="5" width="4" height="14" rx="1"></rect><rect x="14" y="5" width="4" height="14" rx="1"></rect>', true),
    play: svg(13, '<path d="M7 5 L19 12 L7 19 Z"></path>', true),
    plus: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" aria-hidden="true"><path d="M12 5 L12 19 M5 12 L19 12"></path></svg>',
    minus: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" aria-hidden="true"><path d="M5 12 L19 12"></path></svg>',
    sync: svg(13, '<path d="M20 11 A8 8 0 0 0 5.5 6.5 L4 8"></path><path d="M4 4 L4 8 L8 8"></path><path d="M4 13 A8 8 0 0 0 18.5 17.5 L20 16"></path><path d="M20 20 L20 16 L16 16"></path>'),
    stop: svg(12, '<rect x="6" y="6" width="12" height="12" rx="2"></rect>', true),
    out: svg(16, '<path d="M15 4 L19 4 L19 20 L15 20"></path><path d="M10 8 L6 12 L10 16"></path><path d="M6 12 L15 12"></path>'),
    search: '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" aria-hidden="true"><circle cx="10.5" cy="10.5" r="6"></circle><path d="M15 15 L20 20"></path></svg>',
  };
  const TIPS = {
    fleet: ['Fleet', 'The sandboxes of this project, what each one is running now, and how much room is left. Click a session to open its card; the terminal icon shows it live under Sessions.'],
    crow: ['Crow', 'One sandbox\u2019s worth of working copies: a clone of each of the project\u2019s repos, the cards\u2019 worktrees, and the agent sandboxes that work in them.'],
    sandbox: ['Agent sandbox', 'A Docker sbx micro\u2011VM named crow-<prefix>-<crow>-<n>. Claude Code runs inside it with the crow\u2019s clones mounted. A card goes to the agent with room and stays there.'],
    cpu: ['CPU', 'How busy this sandbox\u2019s processors are, from Crowmark\u2019s last sample. 100% means all of its vCPUs are in use. High CPU with no new output for a long time can mean a stuck run.'],
    cpuna: ['CPU', 'Not measured: this Crowmark doesn\u2019t sample CPU yet, or the sandbox has no sample yet.'],
    memlive: ['Memory', 'Memory in use inside the sandbox, from the last sample, out of what it was given.'],
    sessions: ['Sessions', 'Claude Code sessions open in this sandbox: plans, builds and reviews, plus terminals you opened by hand. When every sandbox is full, new cards wait in To do until a slot frees up.'],
    held: ['Held', 'You stopped this crow\u2019s sandboxes. Its cards wait in their columns and nothing new starts here until you press Start. Other crows keep running.'],
    pause: ['Pause dispatch', 'Stops Crowmark from starting anything new (plans, builds, checks, reviews) in every crow. Sessions already running carry on.'],
    master: ['Master agent', 'Looks at running cards every few minutes, or when you ask. It can pause dispatch or stop a stuck headless run. It can\u2019t approve, answer questions, type into sessions or push.'],
    livesessions: ['Sessions', 'The live sessions in this project\u2019s sandboxes. A manual session is a real terminal: click it to type, click outside to leave. Headless runs show their activity as it happens. Show one, two or four at a time.'],
    takeover: ['Take over', 'Turns this headless build into a manual session you drive: the same Claude, now with you typing. If a run is going, you take over when it and its helpers finish.'],
    openterm: ['Open in terminal', 'Opens your terminal app attached to this same session (crowmark attach). Typing in either goes to the same Claude. Ctrl+] detaches and leaves it running.'],
    stages: ['Stages', 'Plan \u2192 Approve \u2192 Build \u2192 Checks \u2192 Review \u2192 Ready \u2192 Push. Violet: an agent is working. Amber: it\u2019s your move. Green: finished. Red: failed or blocked.'],
    modes: ['Modes', 'Manual: you drive an interactive session. Assisted: it builds alone and stops for every question. Auto: it also answers bounded technical questions (logged); it needs at least one real check, and product calls still come to you.'],
    ball: ['Who has the ball', 'The right\u2011hand label on each card says who acts next: Agent (violet) is working, You (amber) need to approve, answer or push, Done (green) needs nothing.'],
    needs: ['Needs you', 'Everything waiting on you, oldest first, with how long it has waited. Nothing on this list moves until you act.'],
    update: ['Update', 'Fast\u2011forwards this crow\u2019s clones from your repos (git pull). It also runs by itself before each plan. Your own repos are never changed here.'],
    modecap: ['Mode cap', 'The most automatic build mode this crow allows. Terraform always runs manual. Workspaces set in crowmark.toml keep the cap written there.'],
    maxsbx: ['Max sandboxes', 'Crowmark adds agent sandboxes to this crow by itself when every one is full and cards are waiting, up to this many, and removes the extra ones once they sit idle.'],
    autosbx: ['Added for room', 'Crowmark created this sandbox because the others were full. It removes it again once it has sat idle for a while.'],
    budget: ['Budget', 'Optional limits for the whole build (all runs, answers and the review). Leave a field empty for no limit. When a limit runs out it stops and asks you. With no time limit one run still stops after 12 hours.'],
    termauto: ['Open manual sessions in my terminal', 'When a manual session starts (a manual build, Take over, Reopen), Crowmark opens your terminal app attached to it, as Open in terminal does. Off: the session stays in this page until you open it.'],
    models: ['Models per step', 'Pick a model for each step. The \u00b1 figure is a rough estimate against the defaults: list prices \u00d7 the typical share of each step.'],
    ext: ['Your session', 'A terminal you opened in this sandbox yourself (crowmark start). It counts toward the sandbox\u2019s sessions; Crowmark can\u2019t show it here.'],
  };
  const tipT = (title, text) => `<button class="info" type="button" data-tip="${A(text)}" data-tip-title="${A(title)}" aria-label="About: ${A(title)}">${ICON.info}</button>`;
  const tip = k => tipT(TIPS[k][0], TIPS[k][1]);
  const short = (s, n) => String(s || '').slice(0, n);
  const sid = id => '#' + short(id, 4);
  const cap1 = s => s ? s[0].toUpperCase() + s.slice(1) : '';
  const ago = iso => { const t = Date.parse(iso || ''); return isNaN(t) ? null : Math.max(0, (Date.now() - t) / 1000); };
  const rel = iso => { const s = ago(iso); if (s == null) return ''; if (s < 45) return 'just now'; if (s < 3600) return `${Math.max(1, Math.round(s / 60))} min`; if (s < 86400) return `${Math.round(s / 3600)} h`; return `${Math.round(s / 86400)} d`; };
  const relS = iso => { const s = ago(iso); if (s == null) return ''; if (s < 60) return 'now'; if (s < 3600) return `${Math.round(s / 60)}m`; if (s < 86400) return `${Math.round(s / 3600)}h`; return `${Math.round(s / 86400)}d`; };
  const hhmm = iso => { const d = new Date(iso || ''); return isNaN(d) ? '' : d.toTimeString().slice(0, 5); };
  const lsGet = (k, d) => { try { const v = localStorage.getItem(k); return v == null ? d : v; } catch { return d; } };
  const lsSet = (k, v) => { try { if (v == null) localStorage.removeItem(k); else localStorage.setItem(k, v); } catch { /* private mode */ } };

  const S = {
    projects: [], cmws: [], projectsDir: '', sy: { tasks: [], paused: false, workspaces: [] }, cards: [], pid: lsGet('cm-project', ''),
    sel: null, task: null, drawer: null, sub: 'activity', agent: 'all', raw: false, runs: {}, diff: null, screen: {}, detail: {},
    master: { history: [], model: '', watch_minutes: 0 }, models: null, draft: {}, busy: '', adding: null, newcard: null,
    feed: [], feedCursor: 0, settings: { open_sessions_in_terminal: false }, termCmd: {}, modelsOpen: false,
    theme: lsGet('cm-theme', 'system'), lcol: null, rcol: null, sfocus: false, layout: +lsGet('cm-layout', '2') || 2, panes: [], closed: new Set(), focusPane: null,
    minLanes: ['done'], ptab: 'board', pcol: 'in_progress', dragging: false,
  };

  async function call(method, path, body) {
    const r = await fetch(path, { method, headers: body ? { 'Content-Type': 'application/json' } : {}, body: body ? JSON.stringify(body) : undefined });
    if (r.status === 401) { location.reload(); throw new Error('signed out'); }
    let data = null; try { data = await r.json(); } catch { /* empty */ }
    if (!r.ok) { const e = new Error((data && data.detail) || `HTTP ${r.status}`); e.status = r.status; e.info = data && data.info; throw e; }
    return data;
  }
  let toastT;
  function toast(m) { const t = $('#toast'); t.textContent = m; t.classList.add('show'); clearTimeout(toastT); toastT = setTimeout(() => t.classList.remove('show'), 4200); }
  const draft = k => S.draft[(S.sel || '') + '|' + k] ?? '';
  const setDraft = (k, v) => { S.draft[(S.sel || '') + '|' + k] = v; };
  const clearDraft = k => { delete S.draft[(S.sel || '') + '|' + k]; };
  // A field's value: what you typed on this card, else the server's value.
  const dv = (k, server) => { const v = S.draft[(S.sel || '') + '|' + k]; return v === undefined ? String(server ?? '') : v; };
  const clearDrafts = (...ks) => () => { ks.forEach(clearDraft); renderBoard(); };
  const APPROVAL = ['mode', 'm-build', 'm-sub', 'm-auto', 'm-review', 'b-turns', 'b-min', 'b-usd'];

  // ── data ──────────────────────────────────────────────────────────────
  const syTask = id => S.sy.tasks.find(t => t.id === id);
  const syWs = id => (S.sy.workspaces || []).find(w => w.id === id) || {};
  // A project: the crows (workspaces) that share a project folder, and the
  // board projects (repos) in them. Its key is its first repo's board id.
  function groups() {
    const byRoot = new Map();
    for (const w of S.cmws) { if (!byRoot.has(w.root)) byRoot.set(w.root, []); byRoot.get(w.root).push(w); }
    const out = [];
    for (const ws of byRoot.values()) {
      ws.sort((a, b) => a.crow - b.crow);
      const repos = [];
      for (const w of ws) for (const p of w.projects || []) if (p.board_project && !repos.some(r => r.id === p.board_project)) repos.push({ id: p.board_project, name: p.name, crow: w.crow });
      if (!repos.length) continue;
      out.push({ key: repos[0].id, name: ws[0].id, ws, repos });
    }
    for (const p of S.projects) if (!out.some(g => g.repos.some(r => r.id === p.id))) out.push({ key: p.id, name: p.name, ws: [], repos: [{ id: p.id, name: p.name, crow: null }] });
    return out;
  }
  // The repos of a project by name (each crow has its own board project per repo).
  const repoNames = g => [...new Set(g.repos.map(r => r.name))];
  const groupLabel = g => { const n = repoNames(g); return (n.length === 1 ? (n[0] === g.name ? g.name : `${g.name} \u00b7 ${n[0]}`) : `${g.name} \u00b7 ${n.length} repos`) + (g.ws.length ? '' : ' (no sandbox)'); };
  function group() { const gs = groups(); return gs.find(g => g.key === S.pid || g.repos.some(r => r.id === S.pid)) || gs[0] || null; }
  const repoName = pid => { for (const g of groups()) { const r = g.repos.find(x => x.id === pid); if (r) return r.name; } return ''; };
  const groupTasks = () => { const g = group(); if (!g) return []; const ids = new Set(g.repos.map(r => r.id)); return S.sy.tasks.filter(t => ids.has(t.project_id)); };

  async function loadAll() {
    const [projects, ws, sy, settings, master] = await Promise.all([call('GET', '/api/projects'), call('GET', '/api/cm/projects'), call('GET', '/api/cm/state'), call('GET', '/api/cm/settings'), call('GET', '/api/cm/master').catch(() => S.master)]);
    S.projects = projects; S.cmws = ws.workspaces; S.projectsDir = ws.projects_dir; S.sy = sy; S.settings = settings; S.master = master;
    const g = group(); if (g && g.key !== S.pid) S.pid = g.key;
    if (!g) S.pid = '';
    if (!S.models) S.models = await call('GET', '/api/cm/models');
    await loadCards();
  }
  async function loadCards() {
    const g = group(); if (!g) { S.cards = []; return; }
    const lists = await Promise.all(g.repos.map(r => call('GET', '/api/tasks?project_id=' + encodeURIComponent(r.id)).catch(() => [])));
    S.cards = lists.flat();
  }
  async function loadTask() {
    if (!S.sel) { S.task = null; return; }
    try { S.task = await call('GET', '/api/cm/tasks/' + encodeURIComponent(S.sel)); }
    catch (e) { if (e.status === 404) S.task = null; else throw e; }
  }
  async function loadRun(id) {
    if (!id) return;
    const r = S.runs[id] || (S.runs[id] = { lines: [], next: 0, prompt: null });
    try {
      for (let i = 0; i < 20; i++) {
        const d = await call('GET', `/api/cm/runs/${encodeURIComponent(id)}/transcript?from=${r.next}&limit=500`);
        if (d.prompt != null) r.prompt = d.prompt;
        r.lines.push(...d.lines); if (!d.lines.length || d.next === r.next) break; r.next = d.next;
      }
    } catch (e) { if (e.status !== 404) throw e; }
  }
  async function loadMaster() { S.master = await call('GET', '/api/cm/master'); }
  // The journal, all of it, fetched in pages and then only what's new.
  async function loadFeed() {
    for (let i = 0; i < 50; i++) {
      const d = await call('GET', `/api/cm/feed?since=${S.feedCursor}&limit=1000`);
      for (const e of d.entries) if (e.seq > S.feedCursor) S.feed.push(e);
      if (!d.entries.length || d.cursor === S.feedCursor) break;
      S.feedCursor = d.cursor;
      if (d.entries.length < 1000) break;
    }
  }

  // Sessions: one per Claude Code session in a sandbox. From the backend's
  // per-sandbox list when it sends one, else worked out from the cards.
  function agentSessions(a) {
    if (Array.isArray(a.sessions)) return a.sessions.map((s, i) => ({ ...s, kind: s.stage === 'checks' ? 'checks' : s.kind === 'auto_answer' || s.stage === 'auto_answer' ? 'auto_answer' : s.stage === 'review' && s.kind === 'build' ? 'review' : s.kind || 'build', task: s.task || null, key: s.task && s.kind !== 'external' ? 't:' + s.task : `x:${a.sandbox}:${i}`, sandbox: a.sandbox }));
    const out = S.sy.tasks.filter(t => t.sandbox === a.sandbox && (t.status === 'planning' || t.status === 'building')).map(t => ({
      task: t.id, key: 't:' + t.id, sandbox: a.sandbox, title: t.title, mode: t.mode, since: t.updated_at, folder: null,
      kind: t.status === 'planning' ? 'plan' : !t.phase ? 'manual' : t.phase,
    }));
    for (let i = 0; i < (a.external || 0); i++) out.push({ task: null, key: `x:${a.sandbox}:${i}`, sandbox: a.sandbox, kind: 'external', title: null, mode: null, since: null, folder: null });
    return out;
  }
  const isYou = s => s.kind === 'manual' || s.kind === 'external';
  function crowOf(wsId) { const w = S.cmws.find(x => x.id === wsId); return w ? w.crow : null; }
  function allSessions() {
    const g = group(); if (!g) return [];
    return g.ws.flatMap(w => (syWs(w.id).agents || []).flatMap(a => agentSessions(a).map(s => ({ ...s, ws: w.id, crow: w.crow }))));
  }
  const sessOfTask = id => allSessions().find(s => s.task === id && s.kind !== 'external');
  const liveTerm = t => t && t.status === 'building' && !t.phase;

  // Where a card is on the seven-step track, and whose move it is.
  function stage(t, c) {
    if (!t) return c && c.column === 'done' ? { i: 7, tone: 'ok', label: 'Done', ball: ['done', 'Done'] } : { i: -1, tone: 'idle', label: c && c.column === 'todo' ? 'Starting' : 'Backlog', ball: ['idle', 'Not started'] };
    const st = t.status, q = t.question || {};
    switch (st) {
      case 'queued': return { i: 0, tone: 'idle', label: 'Queued', ball: ['idle', 'Waiting'] };
      case 'blocked': return { i: 0, tone: 'bad', label: 'Blocked', ball: ['bad', 'Blocked'] };
      case 'planning': return { i: 0, tone: 'run', label: 'Planning', ball: ['agent', 'Agent'] };
      case 'awaiting_approval': return { i: 1, tone: 'you', label: 'Approve plan', ball: ['you', 'You'] };
      case 'approved': return { i: 2, tone: 'idle', label: 'Approved', ball: ['idle', 'Waiting'] };
      case 'building':
        if (!t.phase) return { i: 2, tone: 'you', label: 'You\u2019re driving', ball: ['you', 'You'] };
        if (t.phase === 'checks') return { i: 3, tone: 'run', label: 'Checks', ball: ['agent', 'Agent'] };
        if (t.phase === 'review') return { i: 4, tone: 'run', label: 'Reviewing', ball: ['agent', 'Agent'] };
        return { i: 2, tone: 'run', label: t.phase === 'auto_answer' ? 'Auto-answering' : 'Building', ball: ['agent', 'Agent'] };
      case 'ended': return { i: 2, tone: 'you', label: 'Session ended', ball: ['you', 'You'] };
      case 'needs_you': return { i: q.source === 'checks' ? 3 : q.source === 'review' ? 4 : 2, tone: 'you', label: 'Needs you', ball: ['you', 'You'] };
      case 'ready': return t.pushed ? { i: 6, tone: 'ok', label: 'Pushed', ball: ['you', 'You'] } : { i: 5, tone: 'you', label: 'Ready to push', ball: ['you', 'You'] };
      case 'done': return { i: 7, tone: 'ok', label: 'Done', ball: ['done', 'Done'] };
      case 'failed': return { i: 2, tone: 'bad', label: 'Failed', ball: ['bad', 'Failed'] };
      default: return { i: -1, tone: 'idle', label: (STATUS[st] || [st])[0], ball: ['idle', (STATUS[st] || [st])[0]] };
    }
  }
  const TONE = { run: 'c', you: 'cy', bad: 'cb', ok: 'd', idle: '' };
  const trackHTML = s => `<div class="track" aria-label="Stage: ${s.i >= 0 && s.i < 7 ? STAGES[s.i] : s.i >= 7 ? 'done' : 'not started'}">${STAGES.map((_, i) => `<i class="${i < s.i ? 'd' : i === s.i ? TONE[s.tone] : ''}"></i>`).join('')}</div>`;
  const NEED = { awaiting_approval: 'Approve plan', needs_you: 'Answer', ready: 'Push branch', ended: 'Finish session', blocked: 'Unblock' };
  function needList() {
    return groupTasks().filter(t => NEED[t.status] && !(t.status === 'ready' && t.pushed)).sort((a, b) => (ago(b.updated_at) || 0) - (ago(a.updated_at) || 0))
      .map(t => ({ t, a: t.status === 'needs_you' && t.question && t.question.source === 'checks' ? 'Checks failed' : t.status === 'needs_you' && t.question && t.question.source === 'secrets' ? 'Credentials?' : NEED[t.status] }));
  }

  // ── render ────────────────────────────────────────────────────────────
  // Typing in a field (or a terminal) holds off redrawing its column; a ticked box doesn't.
  function editing(root) { const a = document.activeElement; return !!(a && root && root.contains(a) && /^(INPUT|TEXTAREA|SELECT)$/.test(a.tagName) && !/^(checkbox|radio|button)$/.test(a.type)); }
  const dirty = { fleet: false, board: false, sess: false };
  // Scrolled boxes keep their place through a redraw; data-stick ones follow the end.
  function keepScroll(root, fn) {
    const m = {};
    $$('[data-keep]', root).forEach(x => { m[x.dataset.keep] = [x.scrollTop, x.scrollHeight - x.scrollTop - x.clientHeight < 6]; });
    fn();
    $$('[data-keep]', root).forEach(x => { const v = m[x.dataset.keep]; if (x.dataset.stick && (!v || v[1])) x.scrollTop = x.scrollHeight; else if (v) x.scrollTop = v[0]; });
  }
  const mq = q => window.matchMedia(q).matches;
  const phone = () => mq('(max-width: 700px)');
  const lcol = () => S.lcol ?? (innerWidth < 1180 && !phone());
  const rcol = () => S.rcol ?? (innerWidth < 960 && !phone());

  function applyTheme() {
    const dark = S.theme === 'dark' || (S.theme === 'system' && mq('(prefers-color-scheme: dark)'));
    document.body.classList.toggle('dk', dark); document.body.classList.toggle('lt', !dark);
  }
  function render() { renderShell(); renderTop(); renderFleet(); renderBoard(); renderSess(); renderPtabs(); }
  function renderShell() {
    applyTheme();
    if (!$('#shell')) {
      $('#app').innerHTML = `<header class="top" id="top"></header>
        <div class="shell" id="shell" data-ptab="board">
          <aside class="col fleet-col" id="fleet" aria-label="Fleet"></aside>
          <div class="handle" id="h1" role="separator" aria-orientation="vertical" aria-label="Resize the fleet column" tabindex="0"></div>
          <main class="col board-col" id="board" aria-label="Board"></main>
          <div class="handle" id="h2" role="separator" aria-orientation="vertical" aria-label="Resize the sessions column" tabindex="0"></div>
          <aside class="col sess-col" id="sess" aria-label="Sessions"></aside>
        </div>
        <nav class="ptabs" id="ptabs" role="tablist" aria-label="Sections"></nav>
        <div id="tip" role="tooltip"></div><dialog id="add" aria-label="Add project"></dialog>`;
      dragHandle('h1', 'l'); dragHandle('h2', 'r');
      const wl = lsGet('cm-wl', null), wr = lsGet('cm-wr', null);
      if (wl) document.documentElement.style.setProperty('--wl', wl + 'px');
      if (wr) document.documentElement.style.setProperty('--wr', wr + 'px');
    }
    const sh = $('#shell');
    sh.className = 'shell' + (lcol() ? ' lcol' : '') + (rcol() ? ' rcol' : '') + (S.sfocus && !rcol() ? ' sfocus' : '');
    sh.dataset.ptab = S.ptab;
  }

  function renderTop() {
    const gs = groups(), g = group(), n = needList().length;
    const opts = gs.map(x => `<option value="${A(x.key)}" ${g && x.key === g.key ? 'selected' : ''}>${E(groupLabel(x))}</option>`).join('');
    const eff = document.body.classList.contains('dk') ? 'dark' : 'light';
    $('#top').innerHTML = `<div class="logo"><img src="/static/favicon-32x32.png" alt=""><span class="word">Crowmark</span></div>
      ${gs.length ? `<select class="proj" id="proj" data-act="project" aria-label="Project">${opts}</select>` : ''}
      ${n ? `<button class="needpill" type="button" data-act="jump" id="needpill"><span class="d" aria-hidden="true"></span><span>${n}<span class="hide-s"> need${n === 1 ? 's' : ''} you</span></span></button>` : ''}
      ${S.sy.paused ? `<span class="pausedpill hide-s">${ICON.pause} Dispatch paused</span>` : ''}
      ${S.sy.dispatch_error ? `<span class="errpill hide-s" title="${A(S.sy.dispatch_error)}">dispatcher error</span>` : ''}
      ${S.sy.sbx_error ? `<span class="errpill" id="sbx-error" title="${A(S.sy.sbx_error)}">sbx needs a restart</span>` : ''}
      <span class="sp"></span>
      <div class="seg hide-s" role="group" aria-label="Theme">${[['system', 'System'], ['light', 'Light'], ['dark', 'Dark']].map(([k, l]) => `<button type="button" data-act="theme" data-v="${k}" aria-pressed="${S.theme === k}">${l}</button>`).join('')}</div>
      <button class="ib" type="button" data-act="theme" data-v="${eff === 'dark' ? 'light' : 'dark'}" aria-label="Switch to ${eff === 'dark' ? 'light' : 'dark'} theme" id="theme-toggle">${eff === 'dark' ? ICON.sun : ICON.moon}</button>
      <button class="btn sm" type="button" data-act="add-open" id="add-btn" aria-label="Add project">${ICON.plus}<span class="hide-s">Add project</span></button>
      <button class="ib" type="button" data-act="signout" aria-label="Sign out" title="Sign out">${ICON.out}</button>`;
  }

  // ── fleet ─────────────────────────────────────────────────────────────
  function memTip(w) {
    const m = w.memory || {};
    return tipT('Memory (estimated)', `Crowmark counts ${m.base_gb ?? 0.8} GB for the sandbox plus ${m.per_session_gb ?? 0.6} GB per session, and starts a new session only while that stays under ${m.limit_gb ?? '?'} GB and under ${m.max_sessions ?? '?'} sessions. An estimate for admission, not a live reading.`);
  }
  function slotRow(s) {
    const t = s.task ? syTask(s.task) : null, you = isYou(s);
    const title = s.kind === 'external' ? `Your session${s.task ? ` in ${sid(s.task)} ${(t && t.title) || s.title || ''}` : ' (opened by hand)'}` : `${sid(s.task)} ${(t && t.title) || s.title || ''}`;
    const mode = s.mode || (t && t.mode);
    const bits = s.kind === 'external' ? [s.task ? 'opened by hand' : 'Not a card', s.folder, rel(s.since)] : [KIND[s.kind] || cap1(s.kind), (s.kind === 'build' || s.kind === 'auto_answer') && mode ? mode : '', s.kind === 'plan' ? 'read\u2011only' : '', s.stage === 'taken over' ? 'taken over' : '', rel(s.since || (t && t.updated_at))];
    const sub = bits.filter(Boolean).join(' \u00b7 ');
    return `<div class="slot ${you ? 'you' : ''}"><span class="g" aria-hidden="true"></span>
      ${s.task ? `<button class="open" type="button" data-act="select" data-id="${A(s.task)}"><span class="stt">${E(title)}</span><span class="sub">${E(sub)}</span></button>`
        : `<span class="open"><span class="stt">${E(title)}</span><span class="sub">${E(sub)}</span></span>`}
      <button class="ib" type="button" data-act="showsess" data-key="${A(s.key)}" aria-label="Show ${A(title)} live">${ICON.term}</button></div>`;
  }
  function sbxBlock(a, w, sw) {
    const held = !!sw.held, ss = agentSessions(a), n = ss.length, max = a.max_sessions ?? sw.max_sessions ?? n;
    const up = /run|up/i.test(a.status || '');
    const st = held ? `<span class="state held"><i></i>Held</span>${tip('held')}` : `<span class="state ${up ? 'run' : 'stop'}"><i></i>${E(up ? 'Running' : cap1(a.status || 'unknown'))}</span>`;
    const cpu = typeof a.cpu_pct === 'number' && !held ? Math.max(0, Math.min(100, Math.round(a.cpu_pct))) : null;
    const live = typeof a.mem_used_gb === 'number' && typeof a.mem_total_gb === 'number' && a.mem_total_gb > 0;
    const used = live ? a.mem_used_gb : held ? 0 : (a.est_gb ?? 0), total = live ? a.mem_total_gb : (sw.limit_gb ?? (w.memory || {}).limit_gb ?? 0);
    const pct = total ? Math.min(100, Math.round(used / total * 100)) : 0;
    const pips = Array.from({ length: Math.max(max, n) }, (_, i) => `<i class="${i < n ? (isYou(ss[i]) ? 'you' : 'on') : ''}"></i>`).join('');
    const free = typeof a.free === 'number' ? a.free : Math.max(0, max - n);
    const waiting = S.sy.tasks.filter(t => t.workspace === w.id && ['queued', 'approved'].includes(t.status));
    return `<div class="sbx" data-sandbox="${A(a.sandbox)}">
      <div class="sbxhead"><span class="sbxname">${E(a.sandbox)}</span>${tip('sandbox')}${a.auto ? `<span class="chip idle">added for room</span>${tip('autosbx')}` : ''}<span class="sp"></span>${st}</div>
      <div class="metric"><span class="k">CPU</span>${cpu == null ? '<span class="meter none" aria-hidden="true"></span>' : `<span class="meter" aria-hidden="true"><i class="${cpu > 80 ? 'hot' : ''}" style="width:${cpu}%"></i></span>`}<span class="v">${cpu == null ? '\u2014' : cpu + '%'}</span>${tip(cpu == null ? 'cpuna' : 'cpu')}</div>
      <div class="metric"><span class="k">Memory</span><span class="meter" aria-hidden="true"><i class="${pct > 90 ? 'full' : 'mem'}" style="width:${pct}%"></i></span><span class="v">${(+used).toFixed(1)} / ${(+total).toFixed(1)} GB</span>${live ? tip('memlive') : memTip(w)}</div>
      <div class="metric"><span class="k">Sessions</span><span class="pips" aria-hidden="true">${pips}</span><span class="v">${n} of ${max}</span>${tip('sessions')}</div>
      ${a.idle_since && !n ? `<div class="mu" style="font-size:12px">Idle for ${E(rel(a.idle_since))}${a.auto ? '; removed if it stays idle' : ''}.</div>` : ''}
      ${held ? `<div class="heldnote">Stopped by you. Nothing new starts here.${waiting.length ? ` Waiting: ${waiting.map(t => `<button type="button" class="mono" style="color:var(--vi);text-decoration:underline" data-act="select" data-id="${A(t.id)}">${E(sid(t.id))}</button>`).join(' ')}` : ''}</div>`
        : `<div class="slots">${ss.map(slotRow).join('')}${free > 0 ? `<div class="slot free"><span class="g" aria-hidden="true"></span><span class="sub" style="padding:2px 0">${free} free ${free === 1 ? 'slot' : 'slots'}</span></div>` : ''}${!ss.length && !free ? '<div class="slot free"><span class="sub">No slots</span></div>' : ''}</div>`}
    </div>`;
  }
  function crowBlock(w, first) {
    const sw = syWs(w.id), held = !!sw.held, agents = sw.agents || [];
    const capCtl = w.from_config ? `<span class="mono">${E(w.mode_cap)}</span>` : `<select class="sel sm" data-act="cap" data-ws="${A(w.id)}" aria-label="Mode cap of ${A(w.id)}">${['manual', 'assisted', 'auto'].map(m => `<option ${m === w.mode_cap ? 'selected' : ''}>${m}</option>`).join('')}</select>`;
    const mx = typeof sw.max_sandboxes === 'number' ? sw.max_sandboxes : null;
    const cfg = w.from_config || sw.from_config;
    const maxCtl = mx == null ? '' : cfg ? `<div class="r"><span class="k">Max sandboxes</span><span class="mono">${mx}</span>${tip('maxsbx')}<span class="mu">set in crowmark.toml</span></div>` : `<div class="r"><span class="k">Max sandboxes</span><span class="stepper"><button type="button" data-act="maxsbx" data-ws="${A(w.id)}" data-v="${mx - 1}" aria-label="Fewer sandboxes" ${mx <= 1 ? 'disabled' : ''}>${ICON.minus}</button><span id="maxsbx-${A(w.id)}">${mx}</span><button type="button" data-act="maxsbx" data-ws="${A(w.id)}" data-v="${mx + 1}" aria-label="More sandboxes" ${mx >= 8 ? 'disabled' : ''}>${ICON.plus}</button></span>${tip('maxsbx')}<span class="mu">(${agents.length} now)</span></div>`;
    return `<section class="crow" aria-label="Crow ${A(w.crow)}" data-ws="${A(w.id)}">
      <div class="crowhead"><span class="nm">Crow ${E(w.crow)}</span>${first ? tip('crow') : ''}<span class="sp"></span>
        <button class="btn sm" type="button" data-act="pull" data-ws="${A(w.id)}" aria-label="Update the repos in crow ${A(w.crow)}">${ICON.sync} Update</button>${first ? tip('update') : ''}
        ${held ? `<button class="btn sm pri" type="button" data-act="start" data-ws="${A(w.id)}" aria-label="Start crow ${A(w.crow)}\u2019s sandboxes">${ICON.play} Start</button>`
          : `<button class="btn sm" type="button" data-act="stop" data-ws="${A(w.id)}" aria-label="Stop crow ${A(w.crow)}\u2019s sandboxes">${ICON.stop} Stop</button>`}
      </div>
      <div class="crowopts"><div class="r"><span class="k">Workspace</span><span class="ws">${E(w.id)}</span></div><div class="r"><span class="k">Mode cap</span>${capCtl}${first ? tip('modecap') : ''}</div>${maxCtl}
        ${sw.growing ? '<div class="r grow"><span class="live" aria-hidden="true"></span><span class="t2">Adding a sandbox for waiting cards\u2026</span></div>' : ''}</div>
      ${agents.map(a => sbxBlock(a, w, sw)).join('') || '<div class="sbx"><span class="mu">No sandboxes yet.</span></div>'}
    </section>`;
  }
  function masterNote() {
    const h = (S.master.history || []).filter(x => x.kind !== 'master.asked');
    const last = h[h.length - 1];
    if (!last) return '';
    const d = last.data || {};
    const txt = d.error ? d.error : String(d.summary || '').replace(/[#*_`>]/g, '').replace(/\s+/g, ' ').trim();
    return txt ? `<div class="note2"><b style="color:var(--tx)">Last look ${E(rel(last.at))} ago:</b> ${E(txt.length > 170 ? txt.slice(0, 170) + '\u2026' : txt)}</div>` : '';
  }
  function renderFleet() {
    const el = $('#fleet'); if (!el) return;
    if (editing(el)) { dirty.fleet = true; return; }
    dirty.fleet = false;
    const g = group();
    if (lcol()) {
      const ags = g ? g.ws.flatMap(w => (syWs(w.id).agents || []).map(a => ({ a, held: syWs(w.id).held, sw: syWs(w.id) }))) : [];
      el.innerHTML = `<div class="rail"><button class="ib" type="button" data-act="lcol" aria-label="Show the fleet" id="lcol-open">${ICON.right}</button>
        ${ags.map(({ a, held, sw }) => { const n = agentSessions(a).length, max = a.max_sessions ?? sw.max_sessions ?? n, cpu = typeof a.cpu_pct === 'number' ? Math.round(a.cpu_pct) : null; const short2 = String(a.sandbox).split('-').slice(-2).join('-');
          return `<button class="railsbx" type="button" data-act="lcol" aria-label="${A(a.sandbox)}: ${held ? 'held' : (cpu == null ? '' : `CPU ${cpu}%, `) + `${n} of ${max} sessions`}"><span class="vbar"><i style="height:${held ? 0 : cpu == null ? Math.round(n / Math.max(1, max) * 100) : cpu}%"></i></span><span>${E(short2)}</span><span>${held ? 'held' : `${n}/${max}`}</span></button>`; }).join('')}</div>`;
      return;
    }
    const nsb = g ? g.ws.reduce((k, w) => k + (syWs(w.id).agents || []).length, 0) : 0;
    keepScroll(el, () => {
      el.innerHTML = `<div class="colhead"><h2>Fleet</h2>${tip('fleet')}<span class="sp"></span>
        <button class="btn sm ${S.sy.paused ? 'amb' : ''}" type="button" data-act="${S.sy.paused ? 'resume' : 'pause'}" id="pause" aria-pressed="${!!S.sy.paused}">${S.sy.paused ? ICON.play + ' Resume' : ICON.pause + ' Pause'}</button>${tip('pause')}
        <button class="ib colapse" type="button" data-act="lcol" aria-label="Collapse the fleet" id="lcol">${ICON.left}</button></div>
      <div class="scroll" data-keep="fleet"><div class="fleet-body">
        ${!g ? '<div class="empty">No project yet. Add one with Add project.</div>' : `
        <div class="projrow"><span class="nm">${E(g.name)}</span><span class="mu">\u00b7 ${g.ws.length} crow${g.ws.length === 1 ? '' : 's'} \u00b7 ${nsb} sandbox${nsb === 1 ? '' : 'es'}</span></div>
        <div class="repos">${repoNames(g).map(r => `<span class="repo">${E(r)}</span>`).join('')}</div>
        ${g.ws.length ? g.ws.map((w, i) => crowBlock(w, i === 0)).join('') : '<div class="note">This project has no sandbox: add its repo under Add project.</div>'}`}
        <section class="master" aria-label="Master agent">
          <div class="h"><span class="live" aria-hidden="true"></span><b>Master agent</b>${tip('master')}<span class="sp"></span><button class="btn sm" type="button" data-act="master" id="master-open">Open</button></div>
          <div class="note2">${S.master.watch_minutes ? `Watching every ${E(S.master.watch_minutes)} min` : 'Looks when you ask'}${S.master.model ? ` \u00b7 <span class="mono">${E(S.master.model)}</span>` : ''}</div>
          ${masterNote()}
        </section>
      </div></div>`;
    });
  }

  // ── board ─────────────────────────────────────────────────────────────
  function cardHTML(c) {
    const t = syTask(c.id), s = stage(t, c), sess = t ? sessOfTask(t.id) : null;
    const waitingYou = t && NEED[t.status] && !(t.status === 'ready' && t.pushed);
    const ball = waitingYou ? `You \u00b7 ${relS(t.updated_at)}` : s.ball[1];
    const showMode = t && t.mode && ((t.status === 'building' && t.phase && t.phase !== 'checks') || ['needs_you', 'approved'].includes(t.status));
    const mode = showMode ? ` \u00b7 ${t.mode}` : '';
    const where = [sess ? `crow ${sess.crow ?? '?'} \u00b7 ${String(sess.sandbox).split('-').slice(-2).join('-')}` : '', sess ? rel(sess.since || t.updated_at) : '', t && t.waiting ? t.waiting : ''].filter(Boolean).join(' \u00b7 ');
    const q = t && t.status === 'needs_you' && t.question && t.question.text ? t.question.text : '';
    const g = group(), repo = g && repoNames(g).length > 1 ? repoName(c.project_id) : '';
    return `<article class="card ${c.id === S.sel ? 'sel' : ''} ${s.tone === 'you' ? 'you' : ''}" draggable="true" tabindex="0" role="button" data-card="${A(c.id)}" data-task-id="${A(c.id)}" aria-label="${A(sid(c.id) + ' ' + c.title)}">
      <span class="row1"><span class="cid">${E(sid(c.id))}</span>${repo ? `<span class="repo">${E(repo)}</span>` : ''}${t || c.column === 'done' ? `<span class="ball ${s.ball[0]}"><i aria-hidden="true"></i>${E(ball)}</span>` : ''}</span>
      <span class="ttl">${E(c.title)}</span>
      ${t && s.i >= 0 && s.i < 7 ? trackHTML(s) : ''}
      ${t ? `<span class="row3">${s.i < 7 ? `<span class="chip ${s.tone}" data-status="${A(t.status)}">${E(s.label + mode)}</span>` : `<span class="chip ok" data-status="${A(t.status)}">Done</span>`}${where ? `<span class="mu">${E(where)}</span>` : ''}${t.pushed ? `<span class="mu mono">pushed ${E(short(t.pushed.sha, 7))}</span>` : ''}${t.secrets ? '<span class="chip bad">credentials?</span>' : ''}${c.plan_model ? `<span class="mu mono">${E(c.plan_model.replace('claude-', ''))}</span>` : ''}</span>` : c.plan_model ? `<span class="row3"><span class="mu mono">plan: ${E(c.plan_model.replace('claude-', ''))}</span></span>` : ''}
      ${q ? `<span class="q">\u201c${E(q.length > 160 ? q.slice(0, 160) + '\u2026' : q)}\u201d</span>` : ''}
    </article>`;
  }
  function newCardForm(k) {
    const g = group(); const repos = g ? g.repos : [];
    return `<div class="newcard"><input class="in full" id="nc-title" placeholder="Title" maxlength="300" aria-label="Title" value="${A(S.draft['new|title'] || '')}">
      <textarea class="ta" id="nc-body" placeholder="What should change? (markdown)" aria-label="Description">${E(S.draft['new|body'] || '')}</textarea>
      ${repos.length > 1 ? `<select class="sel" id="nc-repo" aria-label="Repo">${repos.map(r => `<option value="${A(r.id)}">${E(r.name)}${r.crow > 1 ? ` (crow ${E(r.crow)})` : ''}</option>`).join('')}</select>` : ''}
      <div class="row"><select class="sel" id="nc-model" aria-label="Plan model"><option value="">plan: default</option>${MODELS.map(m => `<option>${m}</option>`).join('')}</select>
      <span class="sp"></span><button class="btn sm quiet" type="button" data-act="nc-cancel">Cancel</button><button class="btn sm pri" type="button" data-act="nc-save" data-col="${k}">Add</button></div></div>`;
  }
  function renderBoard() {
    const el = $('#board'); if (!el) return;
    // Not while you type in it, or drag a card: redrawing would drop the drag.
    if (editing(el) || S.dragging) { dirty.board = true; return; }
    dirty.board = false;
    if (!S.projects.length) {
      el.innerHTML = `<div class="first"><h2>Add your first project</h2><p>Point Crowmark at a git repo (it creates a sandbox), or import a folder you use with the slot tool.</p>
        <button class="btn pri" type="button" data-act="add-open">Add project</button></div>`;
      return;
    }
    const nl = needList(), sessions = allSessions();
    const open = S.drawer === 'master' || !!S.sel;
    const minL = phone() ? [] : S.minLanes;
    const lanes = COLS.map(([k, name]) => {
      const cs = S.cards.filter(c => c.column === k);
      const body = `<div class="lanebody" data-keep="lane-${k}">${S.newcard === k ? newCardForm(k) : ''}${cs.map(cardHTML).join('') || (S.newcard === k ? '' : '<div class="empty">Nothing here</div>')}</div>`;
      if (minL.includes(k)) return `<section class="lane min ${S.pcol === k ? '' : 'hidep'}" data-col="${k}" aria-label="${A(name)}, collapsed"><div class="lanehead"><button class="ib" type="button" data-act="lane" data-v="${k}" aria-label="Show the ${A(name)} column" id="lane-open-${k}">${k === 'backlog' ? ICON.right : ICON.left}</button><span class="vlabel">${E(name)} \u00b7 ${cs.length}</span></div>${body}</section>`;
      return `<section class="lane ${S.pcol === k ? '' : 'hidep'}" data-col="${k}" aria-label="${A(name)}"><div class="lanehead"><b>${E(name)}</b><span class="ct">${cs.length}</span>${k === 'todo' ? tip('stages') : k === 'in_progress' ? tip('ball') : ''}<span class="sp"></span>
        ${k === 'backlog' || k === 'todo' ? `<button class="ib" type="button" data-act="nc-open" data-col="${k}" aria-label="New card in ${A(name)}">${ICON.plus}</button>` : ''}
        ${k === 'backlog' || k === 'done' ? `<button class="ib" type="button" data-act="lane" data-v="${k}" aria-label="Collapse the ${A(name)} column">${k === 'backlog' ? ICON.left : ICON.right}</button>` : ''}</div>${body}</section>`;
    }).join('');
    const openCards = S.cards.filter(c => c.column !== 'done').length;
    keepScroll(el, () => {
      el.innerHTML = `<div class="boardview" ${open ? 'hidden' : ''}>
        <div class="boardbar"><h1>Board</h1><span class="mu">${openCards} open card${openCards === 1 ? '' : 's'} \u00b7 ${sessions.length} session${sessions.length === 1 ? '' : 's'} running</span><span class="sp"></span>
          <button class="btn sm pri" type="button" data-act="nc-open" data-col="backlog" id="new-card">${ICON.plus} New card</button></div>
        ${S.sy.sbx_error ? `<div class="errbar" id="sbx-notice"><b>sbx needs a restart.</b><span>${E(S.sy.sbx_error)}</span></div>` : ''}
        ${S.sy.dispatch_error ? `<div class="errbar"><b>Dispatcher error.</b><span>${E(S.sy.dispatch_error)}</span></div>` : ''}
        ${S.sy.paused ? `<div class="pausebar" id="pausebar">${ICON.pause}<span>Dispatch paused. Nothing new starts; the sessions already running carry on.</span><span class="sp"></span><button class="btn sm amb" type="button" data-act="resume">Resume dispatch</button></div>` : ''}
        ${nl.length ? `<div class="needs" aria-label="Needs you"><span class="lb">Needs you</span>${tip('needs')}${(S.needsAll ? nl : nl.slice(0, 6)).map(({ t, a }) => `<button class="nchip" type="button" data-act="select" data-id="${A(t.id)}"><span class="a">${E(a)}</span><span>${E(sid(t.id))} ${E(t.title)}</span><span class="w">${E(relS(t.updated_at))}</span></button>`).join('')}${nl.length > 6 ? `<button class="btn sm quiet" type="button" data-act="needs-all" id="needs-more">${S.needsAll ? 'Fewer' : `+${nl.length - 6} more`}</button>` : ''}</div>` : ''}
        <div class="phonecols" role="tablist" aria-label="Columns">${COLS.map(([k, n]) => `<button class="tab" role="tab" type="button" data-act="pcol" data-v="${k}" aria-selected="${S.pcol === k}">${E(n)} <span class="ct">${S.cards.filter(c => c.column === k).length}</span></button>`).join('')}</div>
        <div class="lanes" id="lanes" style="grid-template-columns:${COLS.map(([k]) => minL.includes(k) ? '44px' : 'minmax(176px,1fr)').join(' ')}">${lanes}</div></div>
        ${open ? (S.drawer === 'master' ? masterHTML() : cardDrawer()) : ''}`;
    });
    $$('#board .yourcall').forEach(groupActs);
    if ($('#est')) estimate();
  }

  // ── the open card ─────────────────────────────────────────────────────
  const planBody = text => String(text || '').replace(/^---\n[\s\S]*?\n---\n?/, '');
  const planFacts = plan => {
    const li = xs => (xs || []).map(x => `<span class="tool">${E(x)}</span>`).join('') || '<span class="mu">none</span>';
    return `<div class="krow"><span class="k">Touches</span><span class="grow">${li(plan.touches)}</span></div><div class="krow"><span class="k">Checks</span><span class="grow">${li(plan.checks)}</span></div>`;
  };
  const secretsWarn = list => list && list.length ? `<div class="warn" id="secrets-warn"><b>Possible credentials</b> (masked): ${list.map(f => `${E(f.kind)}${f.file ? ` in ${E(f.file)}:${E(f.line)}` : f.line ? ` (line ${E(f.line)})` : ''} <span class="mono">${E(f.preview)}</span>`).join('; ')}</div>` : '';
  function budgetLeft(t) {
    const l = t.budget_left; if (!l) return '';
    const parts = [l.turns != null && `${E(l.turns)} turns`, l.minutes != null && `${E(l.minutes)} min`, l.dollars != null && `$${E(l.dollars)}`].filter(Boolean);
    return parts.length ? `<div class="mu">Budget left: ${parts.join(' \u00b7 ')}</div>` : '';
  }
  const hasBudget = t => { const b = t.approval && t.approval.budget; return !!(b && (b.turns != null || b.minutes != null || b.dollars != null)); };
  const PHASE = { build: 'Building on its own', checks: 'Running the plan\u2019s checks', review: 'The reviewer is reading the diff', auto_answer: 'Answering a technical question itself' };
  const SRC = { agent: 'The builder asks', checks: 'Checks failed', review: 'The reviewer asked for changes', terraform: 'Terraform', budget: 'Budget used up', secrets: 'Possible credentials in the changes', error: 'Something went wrong' };
  function sentence(t, c) {
    if (!t) return c && c.column === 'done' ? 'Done.' : c && c.column === 'todo' ? 'Getting a worktree and a planner\u2026' : 'Not started. Move it to To do and the planner writes a plan; nothing changes until you approve.';
    const sess = sessOfTask(t.id), where = t.sandbox ? ` \u00b7 ${t.sandbox}` : '';
    switch (t.status) {
      case 'queued': return `Waiting to plan${t.waiting ? `: ${t.waiting}` : ''}.`;
      case 'blocked': return `Blocked: ${t.note || 'see the log'}`;
      case 'planning': return `The planner is reading the repo, read\u2011only${where}${sess ? ` \u00b7 started ${rel(sess.since || t.updated_at)} ago` : ''}.`;
      case 'awaiting_approval': return 'The plan is ready. Pick a mode and approve, or send it back with a note.';
      case 'approved': return `Approved \u00b7 ${t.approval ? t.approval.mode : t.mode || ''}. ${t.waiting ? `Waiting: ${t.waiting}.` : 'Starting\u2026'}`;
      case 'building': return t.phase ? `${PHASE[t.phase] || 'Working'} \u00b7 ${t.mode || (t.approval && t.approval.mode) || ''}${where}.` : `You\u2019re driving a manual session${where}. The terminal is under Sessions.`;
      case 'ended': return 'The session ended. Mark it done, reopen it, or mark it failed.';
      case 'needs_you': { const q = t.question || {}; return q.source === 'terraform' ? 'It changed terraform: that only goes out after a session you drive.' : q.source === 'budget' ? 'The budget ran out. Add some and answer to carry on.' : q.source === 'secrets' ? 'Possible credentials in the changes. Nothing moves until you decide.' : q.source === 'checks' ? 'Checks failed. Tell it what to do, take over, or mark it failed.' : 'It stopped with a question. Nothing moves until you answer.'; }
      case 'ready': return t.pushed ? `Pushed ${short(t.pushed.sha, 7)}${t.pushed.to ? ` to ${t.pushed.to}` : ''}. Mark it done to remove the worktree.` : 'Built, checked and reviewed. Push branch sends it to your repo.';
      case 'done': return `Done${t.pushed ? ` \u00b7 pushed ${short(t.pushed.sha, 7)}` : ''}. Worktree removed.`;
      case 'failed': return `Failed${t.note ? `: ${t.note}` : '.'}`;
      case 'cancelled': return `Cancelled${t.note ? `: ${t.note}` : '.'}`;
      default: return t.note || '';
    }
  }
  const ownTab = t => !t ? 'details' : t.status === 'awaiting_approval' ? 'plan' : t.status === 'ready' ? 'changes' : 'activity';
  function cardDrawer() {
    const c = S.cards.find(x => x.id === S.sel), lt = syTask(S.sel), t = S.task && S.task.id === S.sel ? { ...lt, ...S.task } : lt;
    const title = (t && t.title) || (c && c.title) || S.sel;
    const s = stage(t, c), sess = t ? sessOfTask(t.id) : null;
    const runs = (t && t.runs) || [];
    const kinds = new Set(runs.map(runKind));
    const seg = t && runs.length ? `<span class="seg" role="group" aria-label="Agent">${[['all', 'All'], ['plan', 'Planner'], ['build', 'Builder'], ['review', 'Reviewer']].map(([k, l]) => `<button type="button" data-act="agent" data-v="${k}" aria-pressed="${S.agent === k}" ${k !== 'all' && !kinds.has(k) && !(k === 'build' && kinds.has('answer')) ? 'disabled' : ''}>${l}</button>`).join('')}</span>` : '';
    const tabs = `<div class="tabs" role="tablist" aria-label="Card views">${[['activity', 'Activity'], ['plan', 'Plan'], ['changes', 'Changes'], ['details', 'Details']].map(([k, l]) => `<button class="tab" role="tab" type="button" aria-selected="${S.sub === k}" data-act="sub" data-sub="${k}" id="tab-${k}">${l}</button>`).join('')}
      <span class="sp"></span>${S.sub === 'activity' ? seg : ''}</div>`;
    const repo = c ? repoName(c.project_id) : t ? repoName(t.project_id) : '';
    let body;
    if (S.sub === 'plan') body = planTab(t);
    else if (S.sub === 'changes') body = changesTab(t);
    else if (S.sub === 'details') body = detailsTab(t, c);
    else body = activityTab(t, c);
    return `<section class="drawer" id="drawer" aria-label="Card ${A(sid(S.sel))}">
      <div class="dhead">
        <div class="crumbs"><button class="btn sm" type="button" data-act="close" id="close-drawer">${ICON.back} Board</button><span class="mono mu" title="${A(S.sel)}">${E(sid(S.sel))}</span>${repo ? `<span class="repo">${E(repo)}</span>` : ''}${t ? `<span class="chip ${s.tone}" data-status="${A(t.status)}">${E(s.label)}</span>` : c ? `<span class="chip idle">${E((COLS.find(x => x[0] === c.column) || [, c.column])[1])}</span>` : ''}
          ${t && t.sandbox ? `<span class="mu">crow ${E(crowOf(t.workspace) ?? '?')} \u00b7 <span class="mono">${E(t.sandbox)}</span></span>` : ''}${t && t.plan_model ? `<span class="mu">planned by <span class="mono">${E(t.plan_model)}</span></span>` : ''}</div>
        <h1 id="card-title">${E(title)}</h1>
        <div class="sentence">${E(sentence(t, c))}</div>
        ${t && t.late_edit ? '<div class="note" id="late-edit">Edited after approval: this build uses the earlier text.</div>' : ''}
        ${t && s.i >= 0 ? `<div class="strip" aria-label="Stages">${STAGES.map((n, i) => `<span class="${i < s.i ? 'd' : i === s.i ? TONE[s.tone] : ''}"><i></i><em>${n}</em></span>`).join('')}</div><div class="stagenote">Stage ${Math.min(s.i + 1, 7)} of 7 \u00b7 ${STAGES[Math.min(s.i, 6)]}</div>` : ''}
        ${tabs}
      </div>
      <div class="dbody" data-keep="dbody-${A(S.sel)}-${S.sub}">${body}</div>
      <div class="yourcall" id="yourcall">${yourCall(t, c, sess)}</div>
    </section>`;
  }

  // The bar's buttons stay together (and to the right) when the bar wraps.
  function groupActs(bar) {
    if (!bar) return;
    const kids = [...bar.children], i = kids.findIndex(k => k.classList.contains('txt') || k.classList.contains('sp'));
    const rest = kids.slice(i + 1); if (i < 0 || !rest.length) return;
    const acts = document.createElement('div'); acts.className = 'acts';
    rest.forEach(k => acts.appendChild(k)); bar.appendChild(acts);
    if (kids[i].classList.contains('sp')) kids[i].remove();
  }
  function yourCall(t, c, sess) {
    const show = sess ? `<button class="btn" type="button" data-act="showsess" data-key="${A(sess.key)}">${ICON.term} Show live</button>` : '';
    const cancel = '<button class="btn bad" type="button" data-act="cancel">Cancel</button>';
    const lb = l => `<span class="lb">${E(l)}</span>`;
    if (!t) {
      if (!c) return lb('Card') + '<span class="txt">This card isn\u2019t on this project\u2019s board.</span>';
      if (c.column === 'backlog') return `${lb('Your call')}<span class="txt">Move it to To do and the planner starts when there\u2019s room.</span><button class="btn pri" type="button" data-act="move" data-col="todo" id="move-todo">Move to To do</button>`;
      return `${lb(c.column === 'done' ? 'Done' : 'Starting')}<span class="txt">${c.column === 'done' ? 'Nothing to decide.' : 'Planning starts as soon as a sandbox has room.'}</span>`;
    }
    switch (t.status) {
      case 'queued': return `${lb('Queued')}<span class="txt">${E(t.waiting ? `Waiting: ${t.waiting}.` : 'It plans as soon as a sandbox has room.')}</span>${cancel}`;
      case 'blocked': return `${lb('Blocked')}<span class="txt">${E(t.note || '')}</span><button class="btn pri" type="button" data-act="retry">Retry</button>${cancel}`;
      case 'planning': return `${lb('Planning')}<span class="txt"><span class="mono">${E(t.plan_model || '')}</span> is writing the plan, read\u2011only.</span>${show}${cancel}`;
      case 'awaiting_approval': {
        const p = t.proposal, b = p && p.binding, cur = b ? dv('mode', b.mode) : '';
        return `${lb('Your call')}${p ? `<span class="seg" role="group" aria-label="Mode">${(p.modes || []).map(m => `<button type="button" data-act="mode" data-v="${A(m.requested)}" aria-pressed="${cur === m.requested}" ${m.available ? '' : 'disabled'}>${E(cap1(m.requested))}</button>`).join('')}</span>` : ''}<span class="sp"></span>${cancel}<button class="btn" type="button" data-act="reject" id="reject">Send back</button><button class="btn pri" type="button" data-act="approve" id="approve" ${S.busy ? 'disabled' : ''}>Approve &amp; run</button>`;
      }
      case 'approved': return `${lb('Approved')}<span class="txt">${E(t.waiting ? `Waiting: ${t.waiting}.` : 'Starting\u2026')}</span>${cancel}`;
      case 'building':
        if (!t.phase) return `${lb('You\u2019re driving')}<span class="txt">Type in the terminal under Sessions. When you exit, mark it done or reopen it.</span>${show}<button class="btn" type="button" data-act="open-term">${ICON.term} Open in terminal</button>${cancel}`;
        return `${lb(cap1(stage(t).label))}<span class="txt">${t.mode === 'auto' ? 'Auto: it answers bounded technical questions itself; product calls come to you.' : 'Assisted: it stops and asks if it needs you.'}</span>${show}${t.take_over ? '<span class="chip you">taking over when this run ends</span>' : `<button class="btn" type="button" data-act="takeover" id="takeover">${ICON.term} Take over</button>`}${cancel}`;
      case 'ended': return `${lb('Your call')}<span class="txt">The session ended.</span><button class="btn" type="button" data-act="finish" data-outcome="failed">Mark failed</button><button class="btn" type="button" data-act="reopen">Reopen session</button><button class="btn pri" type="button" data-act="finish" data-outcome="done" id="done">Mark done</button>`;
      case 'needs_you': {
        const tf = t.question && t.question.source === 'terraform';
        return `${lb('Your call')}<span class="txt">${tf ? 'Take over to continue in a session you drive, or mark it failed.' : 'It carries on as soon as you answer.'}</span><button class="btn bad" type="button" data-act="finish" data-outcome="failed">Mark failed</button><button class="btn ${tf ? 'pri' : ''}" type="button" data-act="takeover" id="takeover">${ICON.term} Take over</button>${tf ? '' : '<button class="btn pri" type="button" data-act="answer" id="answer-btn">Send answer</button>'}`;
      }
      case 'ready':
        if (t.pushed) return `${lb('Your call')}<span class="txt">Pushed <span class="mono">${E(short(t.pushed.sha, 7))}</span>. Done removes the worktree.</span><button class="btn" type="button" data-act="push">Push again</button><button class="btn pri" type="button" data-act="finish" data-outcome="done" id="done">Mark done</button>`;
        return `${lb('Your call')}<span class="txt">Push branch <span class="mono">${E(t.tree || '')}</span> into your repo, fast\u2011forward only.</span><button class="btn bad" type="button" data-act="finish" data-outcome="failed">Mark failed</button><button class="btn" type="button" data-act="takeover">Take over</button><button class="btn" type="button" data-act="finish" data-outcome="done" id="done">Mark done</button><button class="btn pri" type="button" data-act="push" id="push-bar">Push branch</button>`;
      case 'done': return `${lb('Done')}<span class="txt">Nothing to decide.</span>`;
      case 'failed': return `${lb('Failed')}<span class="txt">Retry plans it again.</span><button class="btn pri" type="button" data-act="retry">Retry (plan again)</button>`;
      case 'cancelled': return `${lb('Cancelled')}<span class="txt">Nothing running.</span>`;
      default: return lb(t.status);
    }
  }

  // Activity: the card's journal, with each run's transcript in readable rows.
  function activityTab(t, c) {
    if (!t) return `<div class="box"><h3>Description</h3><div class="md">${MD((c && c.body) || '*(no description)*')}</div></div><div class="box"><p class="t2">Not started yet. Nothing has run.</p></div>`;
    let top = '';
    if (ownTab(t) === 'activity') {
      if (t.status === 'needs_you') top = questionBox(t) + pushBox(t);
      else if (t.status === 'ended') top = endedBox(t) + pushBox(t);
      else if (t.status === 'building' && !t.phase) top = drivingBox(t);
      else if (t.status === 'building') top = (budgetLeft(t) || t.take_over) ? `<div class="box" id="running">${budgetLeft(t)}${t.take_over ? '<div class="t2">You take over when this run and its helpers finish.</div>' : ''}</div>` : '';
      else if (t.status === 'blocked' || t.status === 'failed') top = `<div class="box badb"><h3 class="bad">${E(STATUS[t.status][0])}</h3><p>${E(t.note || '')}</p></div>`;
      else if (t.status === 'done') top = pushBox(t);
    }
    return top + `<div class="box"><div class="row"><h3>Activity</h3><span class="sp"></span><label class="switch"><input type="checkbox" id="raw" data-act="raw" ${S.raw ? 'checked' : ''}><span>Raw</span></label></div>
      <div class="feed" id="feed">${timeline(t)}</div></div>`;
  }
  const runKind = id => { const m = /^cm-([a-z]+)-/.exec(id || ''); return m ? m[1] : ''; };
  const AGENT_OF = { plan: 'plan', build: 'build', answer: 'build', review: 'review' };
  function evAgent(e) {
    const k = e.kind, d = e.data || {};
    if (k.startsWith('plan.') || k === 'task.rejected' || k === 'tree.ready') return 'plan';
    if (k.startsWith('review.') || (k === 'step.started' && d.phase === 'review') || (k === 'run.finished' && d.phase === 'review')) return 'review';
    if (k === 'run.started' && d.run_id) return AGENT_OF[runKind(d.run_id)] || 'all';
    if (k.startsWith('question.') || k.startsWith('checks.') || k.startsWith('build.') || k === 'step.started' || k === 'run.finished' || k.startsWith('session.') || k === 'takeover.requested' || k === 'budget.extended') return 'build';
    return 'all';
  }
  const ev = (ic, html, at, cls = '', icCls = '') => `<div class="ev ${cls}"><span class="ic ${icCls}" aria-hidden="true">${ic}</span><div class="bd">${html}</div><span class="tm">${E(hhmm(at))}</span></div>`;
  function milestone(e) {
    const d = e.data || {}, at = e.at;
    switch (e.kind) {
      case 'task.queued': return ev('\u25b8', '<div class="t2">Queued for planning</div>', at);
      case 'tree.ready': return ev('\u25b8', `<div class="t2">Worktree ready \u00b7 base <span class="mono">${E(short(d.base_sha, 7))}</span></div>`, at);
      case 'plan.started': return ev('\u25b8', `<div class="t2">Planner started \u00b7 <span class="mono">${E(d.model || '')}</span>${d.sandbox ? ` \u00b7 ${E(d.sandbox)}` : ''}</div>`, at);
      case 'plan.ready': return ev('\u2713', `<div>Plan ready${d.cost_usd != null ? ` \u00b7 $${(+d.cost_usd).toFixed(2)}` : ''} <button type="button" class="mono" style="color:var(--vi);text-decoration:underline" data-act="sub" data-sub="plan">see the plan</button></div>`, at, '', 'okc');
      case 'plan.failed': return ev('\u2717', `<div>Planning failed: ${E(d.error || d.reason || '')}</div>`, at, '', 'badc');
      case 'task.rejected': return ev('\u21a9', `<div>You sent the plan back: \u201c${E(d.feedback || '')}\u201d</div>`, at);
      case 'task.approved': { const b = d.binding || {}; const bud = b.budget && (b.budget.turns != null || b.budget.minutes != null || b.budget.dollars != null) ? ` \u00b7 budget ${[b.budget.turns != null && b.budget.turns + ' turns', b.budget.minutes != null && b.budget.minutes + ' min', b.budget.dollars != null && '$' + b.budget.dollars].filter(Boolean).join(' / ')}` : ''; return ev('\u2713', `<div>You approved \u00b7 <b>${E(b.mode || '')}</b>${b.models ? ` \u00b7 build <span class="mono">${E(b.models.build)}</span>` : ''}${E(bud)}</div>`, at, '', 'okc'); }
      case 'step.started': return ev('\u25b8', `<div class="t2">${E({ build: d.resumed ? 'Builder resumed' : 'Builder started', checks: 'Checks started', review: 'Reviewer started', auto_answer: 'Auto-answerer started' }[d.phase] || 'Step started')}${d.mode ? ` \u00b7 ${E(d.mode)}` : ''}</div>`, at);
      case 'run.started': return '';
      case 'run.finished': return d.is_error || d.cancelled || (d.exit_code != null && d.exit_code !== 0) ? ev('\u2717', `<div>Run ${d.cancelled ? 'stopped' : 'failed'}${d.exit_code != null ? ` (exit ${E(d.exit_code)})` : ''}</div>`, at, '', 'badc') : '';
      case 'checks.finished': return ev(d.passed ? '\u2713' : '\u2717', `<div>Checks ${d.passed ? '<span class="ok">passed</span>' : '<span class="bad">failed</span>'}</div>${(d.results || []).map(r => `<div class="krow"><span class="${r.passed ? 'ok' : 'bad'}">${r.passed ? '\u2713' : '\u2717'}</span><span class="grow mono">${E(r.cmd)}</span><span class="mu">${r.seconds != null ? E(r.seconds) + ' s' : ''}</span></div>${!r.passed && r.output ? `<pre class="pre">${E(String(r.output).slice(-1500))}</pre>` : ''}`).join('')}`, at, '', d.passed ? 'okc' : 'badc');
      case 'review.finished': return ev('R', `<div>Reviewer: <b class="${d.approved ? 'ok' : 'amt'}">${d.approved ? 'approve' : 'changes wanted'}</b></div>${d.notes ? `<div class="md">${MD(d.notes)}</div>` : ''}`, at, 'say');
      case 'question.asked': return ev('?', `<div><b>Asked you:</b> ${E(d.text || (d.question && d.question.text) || '')}</div>`, at, 'qa', 'q');
      case 'question.answered': return ev('\u21b3', `<div>You answered: <b>${E(d.text || '')}</b></div>`, at);
      case 'question.auto_answered': return ev('A', `<div>Auto answered: ${E((d.question && d.question.text) || d.question || '')} \u2192 <b>${E(d.answer || d.text || '')}</b></div>`, at);
      case 'secrets.found': return ev('!', `<div class="bad">Possible credentials found${d.count ? ` (${E(d.count)})` : ''}</div>`, at, '', 'badc');
      case 'build.started': return ev('$', '<div>Manual session started</div>', at);
      case 'build.ended': return ev('\u25a0', `<div class="t2">Session ended${d.exit_status != null ? ` (exit ${E(d.exit_status)})` : ''}</div>`, at);
      case 'build.input': case 'session.trusted': case 'session.attached': case 'session.detached': return '';
      case 'build.continue': return ev('\u25b8', '<div class="t2">Carried on</div>', at);
      case 'step.resumed': return ev('\u21bb', `<div class="t2">Resumed after a restart${d.phase ? ` \u00b7 ${E(d.phase)}` : ''}</div>`, at);
      case 'session.killed': return ev('\u25a0', '<div class="t2">Session stopped</div>', at);
      case 'session.terminal_opened': return ev('$', '<div class="t2">Opened in your terminal</div>', at);
      case 'takeover.requested': return ev('\u21b3', '<div>You asked to take over</div>', at);
      case 'task.ready': return ev('\u2713', '<div>Ready: built, checked and reviewed</div>', at, '', 'okc');
      case 'branch.pushed': return ev('\u2191', `<div>Pushed <span class="mono">${E(d.branch || '')}</span> \u00b7 <span class="mono">${E(short(d.sha, 7))}</span>${d.to ? ` to <span class="mono">${E(d.to)}</span>` : ''}</div>`, at, '', 'okc');
      case 'task.finished': return ev(d.outcome === 'done' ? '\u2713' : '\u2717', `<div>Marked ${E(d.outcome || '')}</div>`, at, '', d.outcome === 'done' ? 'okc' : 'badc');
      case 'task.cancelled': return ev('\u2717', `<div>Cancelled${d.reason ? `: ${E(d.reason)}` : ''}</div>`, at);
      case 'task.blocked': return ev('!', `<div class="bad">Blocked: ${E(d.note || d.reason || '')}</div>`, at, '', 'badc');
      case 'task.retried': return ev('\u21bb', '<div>Retried</div>', at);
      case 'budget.extended': return ev('+', '<div>You added budget</div>', at);
      case 'tree.removed': return ev('\u25a0', '<div class="t2">Worktree removed</div>', at);
      case 'task.edited': return ev('\u270e', '<div class="t2">Card edited</div>', at);
      default: return ev('\u00b7', `<div class="t2 mono">${E(e.kind)}</div>`, at);
    }
  }
  // A run's stream-json as events: Claude's messages, tool calls (consecutive
  // reads grouped), and how it ended.
  const READS = new Set(['Read', 'Grep', 'Glob', 'LS', 'NotebookRead']);
  const resText = p => { if (!p) return ''; const c = p.content; return typeof c === 'string' ? c : Array.isArray(c) ? c.map(x => x.text || '').join('\n') : JSON.stringify(c || ''); };
  function runEvents(r) {
    const res = {}, out = [];
    for (const l of r.lines) if (l.type === 'user') for (const p of (l.message && l.message.content) || []) if (p.type === 'tool_result') res[p.tool_use_id] = p;
    for (const l of r.lines) {
      if (l.type === 'system' && l.subtype === 'init') { const a = l.args || []; const i = a.indexOf('--model'); out.push({ k: 'init', model: l.model || (i >= 0 ? a[i + 1] : '') }); }
      else if (l.type === 'assistant') for (const p of (l.message && l.message.content) || []) {
        if (p.type === 'text' && String(p.text || '').trim()) out.push({ k: 'say', text: p.text });
        else if (p.type === 'tool_use') out.push({ k: 'tool', name: p.name, input: p.input || {}, res: res[p.id] });
      }
      else if (l.type === 'result') out.push({ k: 'end', ok: !l.is_error && (l.subtype || 'success') === 'success', subtype: l.subtype, turns: l.num_turns, cost: l.total_cost_usd, text: l.result || '' });
      else if (l.type === 'crowmark.raw') out.push({ k: 'raw', text: l.text });
    }
    const g = [];
    for (const e of out) {
      if (e.k === 'tool' && READS.has(e.name)) { const last = g[g.length - 1]; if (last && last.k === 'look') last.items.push(e); else g.push({ k: 'look', items: [e] }); }
      else g.push(e);
    }
    return g;
  }
  const pathOf = i => i.file_path || i.path || i.file || i.notebook_path || '';
  const lines = s => String(s || '').split('\n');
  function diffOf(oldS, newS, cap = 40) {
    const o = oldS ? lines(oldS) : [], n = newS ? lines(newS) : [];
    const rows = [...o.map(x => ['d', '- ' + x]), ...n.map(x => ['a', '+ ' + x])];
    const more = rows.length > cap ? rows.length - cap : 0;
    return `<div class="diff">${rows.slice(0, cap).map(([c, x]) => `<div class="${c}">${E(x)}</div>`).join('')}${more ? `<div class="h2">\u2026 ${more} more line${more === 1 ? '' : 's'}</div>` : ''}</div>`;
  }
  function toolRow(e) {
    const i = e.input, p = pathOf(i), out = resText(e.res), err = e.res && e.res.is_error;
    const last = lines(out).map(x => x.trim()).filter(Boolean).pop() || '';
    switch (e.name) {
      case 'Edit': case 'MultiEdit': {
        const edits = e.name === 'MultiEdit' ? (i.edits || []) : [i];
        const add = edits.reduce((k, x) => k + (x.new_string ? lines(x.new_string).length : 0), 0), del = edits.reduce((k, x) => k + (x.old_string ? lines(x.old_string).length : 0), 0);
        return { ic: '\u270e', html: `<div>Edited <code>${E(p)}</code>${add || del ? ` <span class="ok">+${add}</span> <span class="bad">\u2212${del}</span>` : ''}</div>${edits.some(x => x.old_string || x.new_string) ? diffOf(edits.map(x => x.old_string || '').join('\n'), edits.map(x => x.new_string || '').join('\n')) : ''}` };
      }
      case 'Write': return { ic: '\u270e', html: `<div>Wrote <code>${E(p)}</code>${i.content ? ` \u00b7 ${lines(i.content).length} lines` : ''}</div>${i.content ? diffOf('', i.content, 12) : ''}` };
      case 'Bash': return { ic: '$', html: `<div>Ran <code>${E(short(lines(i.command)[0], 200))}</code>${i.description ? ` <span class="mu">(${E(i.description)})</span>` : ''}${last ? ` \u00b7 <span class="${err ? 'bad' : 'mu'}">${E(short(last, 160))}</span>` : ''}</div>` };
      case 'Task': case 'Agent': return { ic: '\u2398', html: `<div>Started a helper: ${E(i.description || i.subagent_type || '')}</div>` };
      case 'TodoWrite': return { ic: '\u2611', html: `<div>Updated its to-do list</div>${(i.todos || []).length ? `<ul style="margin:0;padding-left:18px">${i.todos.map(x => `<li class="${x.status === 'completed' ? 'mu' : ''}">${E(x.content || x.activeForm || '')}${x.status === 'in_progress' ? ' <span class="amt">(doing)</span>' : ''}</li>`).join('')}</ul>` : ''}` };
      case 'WebFetch': case 'WebSearch': return { ic: '\u2197', html: `<div>Looked up <code>${E(i.url || i.query || '')}</code></div>` };
      default: return { ic: '\u2022', html: `<div>Used <code>${E(e.name)}</code> <span class="mu">${E(short(JSON.stringify(i), 120))}</span></div>` };
    }
  }
  function lookRow(g) {
    const reads = [], searches = [], other = [];
    for (const e of g.items) { const p = pathOf(e.input); if (e.name === 'Read') reads.push(p.split('/').pop()); else if (e.name === 'Grep') searches.push('\u201c' + (e.input.pattern || '') + '\u201d'); else other.push(e.input.pattern || p || e.name); }
    const bits = [reads.length && 'read ' + reads.slice(0, 4).join(', ') + (reads.length > 4 ? ` +${reads.length - 4}` : ''), searches.length && 'searched ' + searches.slice(0, 3).join(', '), other.length && 'listed ' + other.slice(0, 3).join(', ')].filter(Boolean);
    return `<div>Looked around the repo \u00b7 ${g.items.length} step${g.items.length === 1 ? '' : 's'} <span class="mu">(${E(bits.join('; '))})</span></div>`;
  }
  function runBlock(rid, t) {
    const r = S.runs[rid], kind = runKind(rid);
    const name = { plan: 'Planner', build: 'Builder', answer: 'Auto-answerer', review: 'Reviewer' }[kind] || 'Run';
    const init = r && r.lines.find(l => l.type === 'system' && l.subtype === 'init'), ia = (init && init.args) || [], model = init && (init.model || (ia.indexOf('--model') >= 0 ? ia[ia.indexOf('--model') + 1] : ''));
    const head = `<div class="runhead"><span>${E(name)}</span>${model ? `<span class="mono">${E(model)}</span>` : ''}<span class="mono mu" title="${A(rid)}">${E(rid.replace(/^cm-[a-z]+-/, ''))}</span></div>${r && r.prompt ? `<details class="prompt"><summary>The prompt Crowmark sent</summary><div class="md">${MD(r.prompt)}</div></details>` : ''}`;
    if (!r) return head + '<div class="mu">Loading\u2026</div>';
    if (S.raw) return head + r.lines.map(l => `<div class="ev raw"><div class="bd">${E((l.type === 'crowmark.raw' ? l.text : JSON.stringify(l)).slice(0, 3000))}</div></div>`).join('');
    const evs = runEvents(r); let said = false; const out = [];
    for (const e of evs) {
      if (e.k === 'init') continue;
      if (e.k === 'say') { said = true; out.push(ev('C', `<div class="msg md">${MD(e.text)}</div>`, null, 'say')); }
      else if (e.k === 'look') out.push(ev(ICON.search, lookRow(e), null));
      else if (e.k === 'tool') { const x = toolRow(e); out.push(ev(x.ic, x.html, null)); }
      else if (e.k === 'raw') out.push(ev('\u00b7', `<div class="mono t2">${E(short(e.text, 600))}</div>`, null));
      else if (e.k === 'end') {
        if (kind === 'plan' && e.ok) out.push(ev('\u2713', `<div>Wrote the plan \u00b7 ${E(e.turns ?? '?')} turns${e.cost != null ? ` \u00b7 $${(+e.cost).toFixed(2)}` : ''}</div>`, null, '', 'okc'));
        else {
          if (e.text && !said) out.push(ev('C', `<div class="msg md">${MD(e.text)}</div>`, null, 'say'));
          out.push(ev(e.ok ? '\u25a0' : '\u2717', `<div class="${e.ok ? 't2' : 'bad'}">${e.ok ? 'Finished' : `Stopped: ${E(e.subtype || 'error')}`}${e.turns != null ? ` \u00b7 ${E(e.turns)} turns` : ''}${e.cost != null ? ` \u00b7 $${(+e.cost).toFixed(2)}` : ''}</div>`, null, '', e.ok ? '' : 'badc'));
        }
      }
    }
    if (t && t.current_run === rid && ['planning', 'building'].includes(t.status) && !evs.some(e => e.k === 'end')) out.push(ev('<span class="live"></span>', `<div class="t2">Working\u2026${t.spent && t.spent.turns ? ` ${E(t.spent.turns)} turns \u00b7 $${(+t.spent.dollars || 0).toFixed(2)} so far` : ''}</div>`, null));
    return head + (out.join('') || '<div class="mu">Nothing yet.</div>');
  }
  function timeline(t) {
    const evs = S.feed.filter(e => e.task_id === t.id), shown = new Set(), out = [];
    const ok = a => S.agent === 'all' || a === 'all' || a === S.agent;
    for (const e of evs) {
      if (!ok(evAgent(e))) continue;
      if (S.raw) { out.push(`<div class="ev raw"><div class="bd">${E(`${e.at} ${e.kind} ${e.actor} ${JSON.stringify(e.data)}`.slice(0, 2000))}</div></div>`); }
      else out.push(milestone(e));
      const rid = e.data && e.data.run_id;
      if (rid && (e.kind === 'plan.started' || e.kind === 'step.started' || e.kind === 'run.started') && !shown.has(rid) && (t.runs || []).includes(rid)) { shown.add(rid); out.push(runBlock(rid, t)); }
    }
    for (const rid of t.runs || []) if (!shown.has(rid) && ok(AGENT_OF[runKind(rid)] || 'all')) out.push(runBlock(rid, t));
    return out.join('') || '<div class="mu">Nothing logged yet.</div>';
  }

  function questionBox(t) {
    const q = t.question || {};
    const extra = q.failing ? q.failing.map(f => `<pre class="pre">${E(f)}</pre>`).join('') : q.notes ? `<div class="md">${MD(q.notes)}</div>` : q.files ? `<pre class="pre">${E(q.files.join('\n'))}</pre>` : '';
    const tf = q.source === 'terraform';
    return `<div class="box you" id="question"><div class="row"><span class="chip you">${E(SRC[q.source] || 'Stopped')}</span>${q.kind ? `<span class="chip idle">${E(q.kind === 'product' ? 'Product call' : q.kind)}</span>` : ''}<span class="mu">\u00b7 waiting ${E(rel(t.updated_at))}</span></div>
      <div class="question">${E(q.text || '')}</div>${extra}${budgetLeft(t)}
      ${tf ? '<div class="t2">Terraform always runs manually: take over to continue in a session you drive, or mark it failed.</div>' : `
      <label class="f" for="answer">Your answer</label><textarea class="ta" id="answer" data-draft="answer" rows="3" placeholder="Answer, or tell it what to do next">${E(draft('answer'))}</textarea>
      ${hasBudget(t) ? `<div class="budget"><span class="mu">Add budget:</span><label>turns <input class="in num" id="add-turns" data-draft="add-turns" type="number" min="0" value="${A(dv('add-turns', 0))}"></label><label>min <input class="in num" id="add-min" data-draft="add-min" type="number" min="0" value="${A(dv('add-min', 0))}"></label><label>$ <input class="in num" id="add-usd" data-draft="add-usd" type="number" min="0" step="0.5" value="${A(dv('add-usd', 0))}"></label></div>` : ''}`}</div>`;
  }
  function endedBox(t) {
    const sc = S.screen[t.id];
    return `<div class="box you" id="session-ended"><div class="row"><span class="chip you">Session ended</span><span class="mu">Its last screen, read\u2011only.</span></div><pre class="pre screen" id="screen" data-keep="screen" data-stick="1">${E(sc ? sc.text : 'loading\u2026')}</pre></div>`;
  }
  const termSwitch = () => `<label class="switch"><input type="checkbox" data-act="term-auto" id="term-auto" ${S.settings.open_sessions_in_terminal ? 'checked' : ''}><span>Open manual sessions in my terminal</span>${tip('termauto')}</label>`;
  function termCmdView(id, withIds) {
    const c = S.termCmd[id]; if (!c) return '';
    return `<div class="note" ${withIds ? 'id="term-cmd"' : ''}><div>${E(c.why)}. Run this in a terminal instead:</div>
      <pre class="pre" ${withIds ? 'id="term-cmd-text"' : ''} style="margin:6px 0">${E(c.command)}</pre><div class="row"><button class="btn sm" type="button" data-act="copy-cmd" data-id="${A(id)}" ${withIds ? 'id="copy-cmd"' : ''}>Copy</button><span class="mu">Ctrl+] detaches; the session keeps running.</span></div></div>`;
  }
  function drivingBox(t) {
    const sess = sessOfTask(t.id), d = S.detail[t.id] || {}, T = TT.get(t.id);
    const others = d.viewers != null ? d.viewers - (T && T.ready ? 1 : 0) : 0;
    return `<div class="box you" id="driving"><div class="row"><span class="chip you">You\u2019re driving</span><span class="mu">The terminal is under Sessions.${others > 0 ? ` ${others} other terminal${others > 1 ? 's' : ''} attached.` : ''}</span></div>
      <div class="row"><button class="btn pri" type="button" data-act="open-term" id="open-term" ${S.busy ? 'disabled' : ''}>${ICON.term} Open in terminal</button>${tip('openterm')}${sess ? `<button class="btn" type="button" data-act="showsess" data-key="${A(sess.key)}">Show live</button>` : ''}</div>
      ${termSwitch()}${termCmdView(t.id, true)}</div>`;
  }
  function pushBox(t) {
    const p = t.pushed;
    return `<div class="box" id="push"><div class="row"><b>Branch <span class="mono">${E(t.tree || '')}</span></b>${p ? `<span class="chip ok t-ok">pushed ${E(short(p.sha, 10))}</span>` : ''}<span class="sp"></span><button class="btn sm" type="button" data-act="push" id="push-btn" ${S.busy ? 'disabled' : ''}>${p ? 'Push again' : 'Push branch'}</button></div>
      <div class="mu" style="font-size:12px">Sends this card's branch to your repo${p && p.to ? ` (<span class="mono">${E(p.to)}</span>)` : ''}. Only Crowmark pushes; agents can't.</div></div>`;
  }

  const AUTO_NOTE = 'Auto: checks and the review run code the build can change, so read the changes before you push.';
  const MODE_TXT = { manual: 'You drive a Claude Code terminal.', assisted: 'Builds alone, stops for every question.', auto: 'Also answers bounded technical questions.' };
  function planTab(t) {
    if (!t) return '<div class="box"><p class="t2">No plan yet. The planner writes one when this card reaches To do and a sandbox has room.</p></div>';
    if (t.status === 'awaiting_approval') return approvalView(t);
    const plan = t.plan;
    if (!plan) return `<div class="box"><p class="t2">${t.status === 'planning' ? 'The plan is being written (read\u2011only). It shows up here when it\u2019s done.' : 'No plan yet.'}</p></div>`;
    return `<div class="box"><h3>${t.approval ? 'Approved plan' : 'Plan'} <span class="mono" style="text-transform:none;letter-spacing:0">${E(short(plan.hash, 10))}</span>${plan.risk ? `<span class="chip idle">risk ${E(plan.risk)}</span>` : ''}</h3>${planFacts(plan)}<div class="md">${MD(planBody(plan.text))}</div></div>`;
  }
  function approvalView(t) {
    const p = t.proposal; if (!p) return '<div class="box">Loading the plan\u2026</div>';
    const b = p.binding, plan = t.plan || {}, cur = dv('mode', b.mode);
    const ws = S.cmws.find(w => w.id === t.workspace), sw = syWs(t.workspace), ag = (sw.agents || []).find(a => a.sandbox === t.sandbox);
    const m = (ws && ws.memory) || {}, n = ag ? agentSessions(ag).length : 0, max = ag ? (ag.max_sessions ?? sw.max_sessions) : m.max_sessions;
    const est = ag ? (m.base_gb ?? 0.8) + (m.per_session_gb ?? 0.6) * (n + 1) : null;
    const rows = STEPS.map(s => `<span class="row" style="gap:4px">${E(s.name)} ${tipT(s.name, s.help)}</span>${s.k === 'plan'
      ? `<span class="mono">${E(t.plan_model || b.models.plan)}</span>` : `<select class="sel" id="m-${s.k}" data-act="est" data-draft="m-${s.k}" aria-label="${A(s.name)} model">${MODELS.map(x => `<option ${x === dv('m-' + s.k, b.models[s.k]) ? 'selected' : ''}>${x}</option>`).join('')}</select>`}`).join('');
    return `<div id="approval" style="display:flex;flex-direction:column;gap:12px">
      <div class="box you"><h3>Plan ${plan.risk ? `<span class="chip idle">risk ${E(plan.risk)}</span>` : ''}${p.terraform ? '<span class="chip bad">terraform \u2192 manual only</span>' : ''}</h3>
        ${secretsWarn(p.secrets)}${planFacts(plan)}<div class="md">${MD(planBody(plan.text))}</div></div>
      <div class="box" id="approve-box"><h3>Mode ${tip('modes')}</h3>
        <div class="modes" role="radiogroup" aria-label="Mode">${(p.modes || []).map(x => `<button class="mode" type="button" role="radio" aria-checked="${cur === x.requested}" data-act="mode" data-v="${A(x.requested)}" ${x.available ? '' : 'disabled'}><b>${E(cap1(x.requested))}</b><span>${E(MODE_TXT[x.requested] || '')}${x.effective !== x.requested ? ` Runs as ${E(x.effective)}.` : ''}${x.available ? '' : ' Not available here.'}</span></button>`).join('')}</div>
        ${(p.why || []).length ? `<div class="mu">${E(p.why.join('; '))}</div>` : ''}
        <div class="t2" id="auto-note" ${cur === 'auto' ? '' : 'hidden'}>${E(AUTO_NOTE)}</div>
        ${cur === 'manual' ? termSwitch() : ''}
        <details class="models" id="models" ${S.modelsOpen ? 'open' : ''}><summary data-act="models-toggle">Models per step ${tip('models')} <span id="est" class="mu" style="font-weight:400"></span></summary>
          <div class="mtable">${rows}</div></details>
        <div class="budget"><span class="t2" style="display:inline-flex;align-items:center;gap:4px">Budget ${tip('budget')}</span><label>turns <input class="in num" id="b-turns" data-draft="b-turns" type="number" min="1" placeholder="no limit" value="${A(dv('b-turns', b.budget.turns))}"></label><label>minutes <input class="in num" id="b-min" data-draft="b-min" type="number" min="1" placeholder="no limit" value="${A(dv('b-min', b.budget.minutes))}"></label><label>$ <input class="in num" id="b-usd" data-draft="b-usd" type="number" min="0.01" step="0.01" placeholder="no limit" value="${A(dv('b-usd', b.budget.dollars))}"></label></div>
        ${ag ? `<div class="conseq" id="consequence">Runs on <b>crow ${E(ws ? ws.crow : '?')} \u00b7 ${E(t.sandbox)}</b> as session ${n + 1} of ${E(max ?? '?')}, about ${est.toFixed(1)} of ${E(m.limit_gb ?? '?')} GB once it starts.${cur === 'manual' ? ' A terminal opens under Sessions for you to drive.' : ''}</div>` : ''}
        <div class="binds">approving binds plan ${E(short(b.plan_hash, 12))} \u00b7 base ${E(short(b.base_sha, 10))} \u00b7 ${E(cur)} \u00b7 models \u00b7 budget</div></div>
      <div class="box"><h3>Or send it back</h3><textarea class="ta" id="feedback" data-draft="feedback" placeholder="What should the planner change?">${E(draft('feedback'))}</textarea></div></div>`;
  }
  function estimate() {
    const el = $('#est'); if (!el || !S.task || !S.task.proposal) return;
    const d = S.task.proposal.binding.models, ms = { plan: d.plan };
    STEPS.forEach(s => { if (s.k !== 'plan') ms[s.k] = ($('#m-' + s.k) || {}).value || d[s.k]; });
    const cost = m => { const p = PRICE[m] || PRICE['claude-sonnet-5-5']; return p[0] * 0.8 + p[1] * 0.2; };
    const f = x => STEPS.reduce((a, s) => a + s.share * cost(x[s.k]), 0);
    const pct = Math.round((f(ms) / f(d) - 1) * 100);
    el.innerHTML = pct === 0 ? '\u00b7 same estimated cost as the defaults' : `\u00b7 <b class="${pct > 0 ? 'bad' : 'ok'}">${pct > 0 ? '+' : '\u2212'}${Math.abs(pct)}%</b> estimated token cost vs the defaults`;
  }

  function changesTab(t) {
    if (!t) return '<div class="box"><p class="t2">No changes yet. The card gets a worktree when it reaches To do.</p></div>';
    let top = '';
    if (t.status === 'ready') {
      const r = t.review || {}, c = t.checks;
      top = `<div class="box okb" id="ready"><h3>Built, checked and reviewed</h3>
        ${c ? (c.results || []).map(x => `<div class="krow"><span class="${x.passed ? 'ok' : 'bad'}">${x.passed ? '\u2713' : '\u2717'}</span><span class="grow mono">${E(x.cmd)}</span><span class="mu">${x.seconds != null ? E(x.seconds) + ' s' : ''}</span></div>`).join('') || `<div class="mu">Checks: ${c.passed ? 'all passed' : 'failed'}</div>` : '<div class="mu">No checks in the plan.</div>'}
        <div class="krow"><span class="${r.approved === false ? 'bad' : 'ok'}">${r.approved === false ? '\u2717' : '\u2713'}</span><span class="grow"><b>Review</b></span></div><div class="md">${MD(r.notes || '(no notes)')}</div></div>`;
    }
    const push = ['ready', 'needs_you', 'ended', 'done'].includes(t.status) ? pushBox(t) : '';
    if (['queued', 'blocked', 'planning', 'awaiting_approval', 'approved'].includes(t.status) && !t.tree) return top + '<div class="box"><p class="t2">No changes yet: the worktree stays read\u2011only until you approve the plan.</p></div>';
    const d = S.diff;
    let diff;
    if (!d) diff = '<div class="box mu">Loading changes\u2026</div>';
    else if (d.error) diff = `<div class="box">${E(d.error)}</div>`;
    else {
      const rows = (d.diff || '').split('\n').map(l => {
        const c = l.startsWith('diff --git') ? 'f' : l.startsWith('@@') ? 'h2' : l.startsWith('+') && !l.startsWith('+++') ? 'a' : l.startsWith('-') && !l.startsWith('---') ? 'd' : '';
        return `<div class="${c}">${E(l) || ' '}</div>`;
      }).join('');
      diff = `<div class="box"><div class="row"><h3>${E(d.files.length)} file${d.files.length === 1 ? '' : 's'} changed</h3><span class="mono mu">${E(short(d.base, 10))}..${E(d.branch)}</span><span class="sp"></span><button class="btn sm" type="button" data-act="diff-reload">Refresh</button></div>
        ${secretsWarn(d.secrets)}${d.files.map(f => `<div class="krow"><span class="grow mono">${E(f)}</span></div>`).join('') || '<div class="mu">none</div>'}
        ${d.truncated ? '<div class="mu">Showing the first 400 KB.</div>' : ''}<div class="diff" id="diff">${rows}</div></div>`;
    }
    return top + push + diff;
  }
  function detailsTab(t, c) {
    const editable = c && (c.column === 'backlog' || c.column === 'todo');
    const pm = c ? dv('ce-model', c.plan_model) : '';
    const card = !c ? '<div class="box mu">This card isn\u2019t on this project\u2019s board.</div>' : editable ? `<div class="box" id="card-edit"><h3>Card</h3>
      <label class="f" for="ce-title" style="margin-top:0">Title</label><input class="in full" id="ce-title" data-draft="ce-title" maxlength="300" value="${A(dv('ce-title', c.title))}">
      <label class="f" for="ce-body">Description</label><textarea class="ta" id="ce-body" data-draft="ce-body" style="min-height:140px">${E(dv('ce-body', c.body))}</textarea>
      <label class="f" for="ce-model">Plan model ${tipT('Plan model', 'Which model writes this card\u2019s plan. Default: ' + ((S.models && S.models.defaults.plan) || ''))}</label>
      <select class="sel" id="ce-model" data-draft="ce-model"><option value="">default</option>${MODELS.map(m => `<option ${m === pm ? 'selected' : ''}>${m}</option>`).join('')}</select>
      <div class="row" style="margin-top:6px"><button class="btn pri" type="button" data-act="ce-save">Save</button>${c.column === 'backlog' ? '<button class="btn" type="button" data-act="move" data-col="todo">Move to To do (plan it)</button>' : ''}<span class="sp"></span><button class="btn bad" type="button" data-act="ce-delete">Delete card</button></div></div>`
      : `<div class="box"><h3>Description</h3><div class="md">${MD(c.body || '*(no description)*')}</div><div class="mu">Cards can be edited in Backlog or To do.</div></div>`;
    if (!t) return card;
    const ws = S.cmws.find(w => w.id === t.workspace);
    const facts = `<div class="box"><h3>Details</h3>
      <div class="krow"><span class="k">Branch</span><span class="grow mono">${E(t.tree || '\u2014')}</span></div>
      <div class="krow"><span class="k">Sandbox</span><span class="grow mono">${E(t.sandbox || '\u2014')}</span></div>
      <div class="krow"><span class="k">Workspace</span><span class="grow mono">${E(t.workspace || '\u2014')}${ws ? ` \u00b7 crow ${E(ws.crow)}` : ''}</span></div>
      ${ws && t.tree ? `<div class="krow"><span class="k">Worktree</span><span class="grow mono">${E(`${ws.root}/crow-${ws.crow}/trees/${t.tree}`)}</span></div>` : ''}
      ${t.plan ? `<div class="krow"><span class="k">Plan</span><span class="grow mono">${E(short(t.plan.hash, 12))}${t.base_sha ? ` \u00b7 base ${E(short(t.base_sha, 10))}` : ''}</span></div>` : ''}
      ${t.approval ? `<div class="krow"><span class="k">Mode</span><span class="grow">${E(t.approval.mode)} \u00b7 build <span class="mono">${E(t.approval.models.build)}</span> \u00b7 review <span class="mono">${E(t.approval.models.review)}</span></span></div>` : ''}
      ${t.spent ? `<div class="krow"><span class="k">Spent</span><span class="grow">${E(t.spent.turns)} turns \u00b7 ${E(Math.round((t.spent.seconds || 0) / 60))} min \u00b7 $${(+t.spent.dollars || 0).toFixed(2)}</span></div>` : ''}</div>`;
    const evs = S.feed.filter(e => e.task_id === t.id);
    const log = `<div class="box" id="log"><h3>Log</h3>${evs.length ? evs.map(e => `<div class="krow"><span class="mono mu">${E(String(e.at).slice(11, 19))}</span><span class="grow"><b class="mono">${E(e.kind)}</b> <span class="mu">${E(e.actor)}</span>${e.data && (e.data.reason || e.data.text || e.data.error || e.data.summary) ? `<div class="mu" style="white-space:pre-wrap">${E(String(e.data.reason || e.data.text || e.data.error || e.data.summary).slice(0, 600))}</div>` : ''}</span></div>`).join('') : '<div class="mu">Nothing logged yet.</div>'}</div>`;
    return card + facts + log;
  }

  function masterHTML() {
    const m = S.master;
    const items = (m.history || []).map(h => {
      if (h.kind === 'master.asked') return `<div class="bub you"><div class="who">you \u00b7 ${E(hhmm(h.at))}</div>${E(h.data.text)}</div>`;
      const d = h.data || {};
      const acts = (d.actions || []).map(a => `<span class="chip ${a.allowed ? 'run' : 'idle'}" title="${A(a.why || (a.action && a.action.why) || '')}">${E(a.action && a.action.do)}${a.action && a.action.task ? ' ' + E(a.action.task) : ''}${a.allowed ? '' : ' \u00b7 refused'}</span>`).join(' ');
      return `<div class="bub"><div class="who">master \u00b7 ${E(d.trigger === 'watch' ? 'routine check' : 'reply')} \u00b7 ${E(hhmm(h.at))}</div>${d.error ? `<span class="bad">${E(d.error)}</span>` : `<div class="md">${MD(d.summary || '')}</div>`}${acts ? `<div style="margin-top:4px">${acts}</div>` : ''}</div>`;
    }).join('');
    return `<section class="drawer" id="drawer" aria-label="Master agent">
      <div class="dhead"><div class="crumbs"><button class="btn sm" type="button" data-act="close" id="close-drawer">${ICON.back} Board</button><span class="live" aria-hidden="true"></span><span class="mu">${m.watch_minutes ? `Watching every ${E(m.watch_minutes)} min` : 'Looks when you ask'} \u00b7 <span class="mono">${E(m.model)}</span></span></div>
        <h1>Master agent</h1><div class="sentence">It can pause dispatch or stop a stuck headless run. It can\u2019t approve, answer, type into sessions or push.</div></div>
      <div class="dbody" data-keep="master" data-stick="1"><div id="master-chat">${items || '<div class="mu">No messages yet.</div>'}</div>
        <div class="box"><label for="ask" class="mu">Ask it about what\u2019s running</label><textarea class="ta" id="ask" data-draft="ask" rows="2" placeholder="e.g. is anything stuck?">${E(S.draft['|ask'] || '')}</textarea></div></div>
      <div class="yourcall"><span class="lb">Master</span><span class="txt">It answers here, and says what it would do.</span><button class="btn pri" type="button" data-act="ask" id="ask-btn" ${S.busy ? 'disabled' : ''}>${S.busy === 'ask' ? 'Asking\u2026' : 'Ask'}</button></div></section>`;
  }

  // ── sessions ──────────────────────────────────────────────────────────
  // Manual sessions are xterm.js terminals on the attach WebSocket (the same
  // connection `crowmark attach` uses: your browser session, Origin checked),
  // so every key reaches the session as a terminal sends it. One terminal per
  // card on show. Its element lives outside the re-rendered column: each
  // render puts the same element back in its pane's slot, so live updates
  // never reset it; and while it has focus the column isn't re-rendered at
  // all (see editing()). If it can't connect, the pane falls back to text.
  const TT = new Map();
  const TERM_THEME = { background: '#0b0b0e', foreground: '#d6d6de', cursor: '#b3a5ff', cursorAccent: '#0b0b0e', selectionBackground: '#3a3550' };
  const enc = new TextEncoder();
  function termGet(id, pane) {
    let T = TT.get(id);
    if (T && T.pane !== pane) { termDrop(id); T = null; }
    if (T) return T;
    if (!window.Terminal || !window.FitAddon) { T = { card: id, pane, failed: 'the terminal didn\'t load' }; TT.set(id, T); return T; }
    const el = document.createElement('div'); el.className = 'term';
    const term = new window.Terminal({ cursorBlink: true, fontSize: 13, scrollback: 5000, theme: TERM_THEME,
      fontFamily: 'ui-monospace, Menlo, Consolas, "DejaVu Sans Mono", "Liberation Mono", monospace' });
    const fit = new window.FitAddon.FitAddon(); term.loadAddon(fit);
    // Ctrl+V (⌘V) pastes, and Ctrl+Shift+C (⌘C) copies a selection, as in a
    // terminal app: left to the browser (xterm.js then pastes as the
    // program asked, bracketed or not) instead of sent as control keys.
    term.attachCustomKeyEventHandler(e => {
      if (e.type !== 'keydown' || e.altKey) return true;
      const k = (e.key || '').toLowerCase();
      if ((e.ctrlKey || e.metaKey) && k === 'v') return false;
      if (((e.ctrlKey && e.shiftKey) || e.metaKey) && k === 'c' && term.hasSelection()) return false;
      return true;
    });
    T = { card: id, pane, el, term, fit, ws: null, opened: false, ready: false, ended: '', failed: '' };
    TT.set(id, T);
    return T;
  }
  function termDrop(id) {
    const t = TT.get(id); TT.delete(id); if (!t) return;
    if (t.ws) { t.ws.onclose = null; try { t.ws.close(); } catch { /* gone */ } }
    if (t.ro) t.ro.disconnect();
    if (t.term) { try { t.term.dispose(); } catch { /* gone */ } }
    if (t.el) t.el.remove();
  }
  function termFail(t, why) {
    if (TT.get(t.card) !== t || t.failed) return;
    if (t.term && t.el.contains(document.activeElement)) t.term.blur();
    if (t.ws) { t.ws.onclose = null; try { t.ws.close(); } catch { /* gone */ } }
    if (t.ro) t.ro.disconnect();
    if (t.term) { try { t.term.dispose(); } catch { /* gone */ } }
    if (t.el) t.el.remove();
    Object.assign(t, { failed: why, term: null, el: null, ws: null });
    refresh(true);
  }
  function termFit(t) {
    if (!t || !t.term || !t.el.isConnected || !t.el.offsetParent) return;
    const d = t.fit.proposeDimensions();
    if (d && d.cols > 0 && d.rows > 0 && (d.cols !== t.term.cols || d.rows !== t.term.rows)) t.term.resize(d.cols, d.rows);
  }
  // After each render of the sessions column: each terminal into its slot
  // (opened and connected the first time); the ones no pane shows are dropped.
  function termMount() {
    const seen = new Set();
    for (const slot of $$('#sess .term-slot[data-id]')) {
      const T = TT.get(slot.dataset.id); if (!T || T.failed) continue;
      seen.add(T.card);
      if (T.el.parentNode !== slot) slot.appendChild(T.el);
      if (!T.opened) {
        T.opened = true;
        T.term.open(T.el);
        termFit(T);
        T.ro = new ResizeObserver(() => termFit(T)); T.ro.observe(T.el);
        termConnect(T);
      }
    }
    for (const id of [...TT.keys()]) if (!seen.has(id) && !$(`#sess .pane[data-task="${CSS.escape(id)}"]`)) termDrop(id);
  }
  function termConnect(t) {
    const url = `${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}/api/cm/tasks/${encodeURIComponent(t.card)}/attach?rows=${t.term.rows}&cols=${t.term.cols}`;
    let ws; try { ws = new WebSocket(url); } catch (e) { termFail(t, e.message); return; }
    ws.binaryType = 'arraybuffer'; t.ws = ws;
    const open = () => ws.readyState === WebSocket.OPEN && !t.ended && TT.get(t.card) === t;
    ws.onmessage = ev => {
      if (TT.get(t.card) !== t || !t.term) return;
      if (typeof ev.data !== 'string') { t.term.write(new Uint8Array(ev.data)); return; }
      let m; try { m = JSON.parse(ev.data); } catch { return; }
      if (m.type === 'hello') { t.ready = true; return; }
      if (m.type === 'ended' || m.type === 'closed') {
        t.ended = m.message || 'the session ended';
        t.term.options.disableStdin = true;
        t.term.write(`\r\n\x1b[2m[${t.ended.replace(/[\x00-\x1f]/g, '')}]\x1b[0m\r\n`);
        // Let go of the keyboard so the page can show what happens next.
        if (t.el.contains(document.activeElement)) t.term.blur();
        refresh(true);
      }
    };
    ws.onclose = ev => {
      if (TT.get(t.card) !== t || t.ended) return;
      termFail(t, t.ready ? 'the connection was lost' : `the server didn't accept it${ev.code && ev.code !== 1006 ? `, code ${ev.code}` : ''}`);
    };
    t.term.onData(d => { if (open()) ws.send(enc.encode(d)); });
    t.term.onBinary(d => { if (open()) ws.send(Uint8Array.from(d, c => c.charCodeAt(0) & 255)); });
    t.term.onResize(({ rows, cols }) => { if (open()) ws.send(JSON.stringify({ resize: { rows, cols } })); });
  }
  const termText = id => {
    const T = id ? TT.get(id) : [...TT.values()].find(x => x.term);
    if (!T || !T.term) return '';
    const b = T.term.buffer.active, out = [];
    for (let i = 0; i < b.length; i++) out.push(b.getLine(i).translateToString(true));
    return out.join('\n');
  };

  // A headless run as a terminal would show it: tool calls and replies.
  function streamHTML(t) {
    const rid = t && t.current_run, r = rid && S.runs[rid];
    const head = `<span class="dim">${E(t ? `headless ${stage(t).label.toLowerCase()} \u00b7 live activity \u00b7 read\u2011only` : '')}</span>\n\n`;
    if (!r) return head + '<span class="dim">waiting for output\u2026</span>';
    const out = [];
    for (const e of runEvents(r)) {
      if (e.k === 'init') out.push(`<span class="dim">\u25b8 started${e.model ? ' \u00b7 ' + E(e.model) : ''}</span>`);
      else if (e.k === 'say') out.push(`<span class="say">\u25cf ${E(e.text.trim())}</span>`);
      else if (e.k === 'look') out.push(...e.items.map(x => `<span class="gr">\u25cf</span> ${E(x.name)}(${E(pathOf(x.input) || x.input.pattern || '')})`));
      else if (e.k === 'tool') {
        const i = e.input, arg = e.name === 'Bash' ? short(lines(i.command)[0], 120) : pathOf(i) || i.description || '';
        const res = lines(resText(e.res)).map(x => x.trim()).filter(Boolean).pop();
        let extra = '';
        if (e.name === 'Edit' && (i.old_string || i.new_string)) extra = '\n' + [...lines(i.old_string || '').filter(Boolean).slice(0, 4).map(x => `<span class="rd">  - ${E(x)}</span>`), ...lines(i.new_string || '').filter(Boolean).slice(0, 6).map(x => `<span class="gr">  + ${E(x)}</span>`)].join('\n');
        out.push(`<span class="gr">\u25cf</span> ${E(e.name)}(${E(arg)})${res ? `\n  <span class="dim">\u2514 ${E(short(res, 140))}</span>` : ''}${extra}`);
      }
      else if (e.k === 'raw') out.push(`<span class="dim">${E(short(e.text, 400))}</span>`);
      else if (e.k === 'end') {
        const qs = [...String(e.text).matchAll(/^QUESTION \[(\w+)\]:\s*(.+)$/gm)];
        if (qs.length) out.push(...qs.map(q => `<span class="am">? ${E(q[2])}</span>\n  <span class="dim">\u2514 ${E(q[1])} question for you</span>`));
        out.push(`<span class="${e.ok ? 'dim' : 'rd'}">\u25a0 ${e.ok ? 'finished' : E(e.subtype || 'stopped')}${e.turns != null ? ` \u00b7 ${E(e.turns)} turns` : ''}${e.cost != null ? ` \u00b7 $${(+e.cost).toFixed(2)}` : ''}</span>`);
      }
    }
    if (['planning', 'building'].includes(t.status) && !runEvents(r).some(e => e.k === 'end')) out.push(`<span class="vi">\u280b Working\u2026${t.spent && t.spent.turns ? ` ${E(t.spent.turns)} turns \u00b7 $${(+t.spent.dollars || 0).toFixed(2)}` : ''}</span>`);
    return head + out.join('\n\n');
  }
  function tline(s, all) {
    const mine = all.filter(x => x.sandbox === s.sandbox);
    return `<div class="tline"><span class="sb">[${E(s.sandbox)}]</span>${mine.map((x, i) => { const nm = `${i}:${x.task && x.kind !== 'external' ? 'cm-' + short(x.task, 4) : 'you'}`; return x.key === s.key ? `<span class="${isYou(x) ? 'on' : 'onv'}">${E(nm)}*</span>` : `<span>${E(nm)}</span>`; }).join('')}</div>`;
  }
  function paneHTML(s, all) {
    const ext = s.kind === 'external', t = s.task && !ext ? syTask(s.task) : null, you = isYou(s), solo = S.sfocus && S.layout === 1;
    const kind = s.kind, mode = s.mode || (t && t.mode);
    const who = s.task && !ext ? `${{ plan: 'Planner \u00b7 read\u2011only', build: `Builder${mode ? ' \u00b7 ' + mode : ''}`, review: 'Reviewer', auto_answer: 'Auto-answerer', checks: 'Checks', manual: 'You\u2019re driving' }[kind] || cap1(kind)}` : `Your session \u00b7 ${s.sandbox}`;
    const term = kind === 'manual' && liveTerm(t);
    const headless = !you && !!t;
    let body, foot;
    if (term) {
      const d = S.detail[t.id];
      if (!d) { body = '<pre class="term-out"><span class="dim">connecting\u2026</span></pre>'; foot = ''; }
      else {
        const T = termGet(t.id, d.pane);
        if (T.failed) {
          const sc = S.screen[t.id];
          body = `<pre class="term-out screen-text" data-keep="p:${A(s.key)}" data-stick="1">${E(sc ? sc.text : 'loading\u2026')}</pre>`;
          foot = `<div class="pfoot"><div class="warn term-fallback" style="width:100%">The terminal couldn't connect (${E(T.failed)}), so this is the text view: Send types your message and presses Enter. Arrow keys, Esc and Ctrl+C need the terminal. <button class="btn sm" type="button" data-act="term-retry" data-id="${A(t.id)}">Retry terminal</button></div>
            <input class="in send" type="text" data-draft="send-${A(t.id)}" data-id="${A(t.id)}" aria-label="Type to the session" placeholder="Type here \u00b7 Send presses Enter" value="${A(S.draft['|send-' + t.id] || '')}"><button class="btn sm pri" type="button" data-act="send" data-id="${A(t.id)}">Send</button></div>`;
        } else {
          body = `<div class="term-slot" data-id="${A(t.id)}"></div>`;
          foot = `<div class="pfoot"><span class="txt">Click the terminal to type; click outside it to leave.</span>${S.sel === t.id ? '' : termCmdView(t.id, false)}</div>`;
        }
      }
    } else if (headless) {
      body = `<pre class="term-out" data-keep="p:${A(s.key)}" data-stick="1" data-stream="${A(t.id)}">${streamHTML(t)}</pre>`;
      foot = kind === 'build' || kind === 'auto_answer' ? `<div class="pfoot"><span class="txt">Runs on its own. Take over to type into it.</span>${tip('takeover')}</div>`
        : `<div class="pfoot"><span class="txt">${kind === 'plan' ? 'Read\u2011only plan. Nothing changes until you approve.' : kind === 'review' ? 'Headless review. Read\u2011only.' : 'Headless. Read\u2011only.'}</span></div>`;
    } else if (t) {
      body = `<pre class="term-out"><span class="dim">${E(t.status === 'ended' ? 'The session ended. Its last screen is on the card.' : 'Not running.')}</span></pre>`; foot = '';
    } else {
      body = `<pre class="term-out"><span class="dim">A terminal you opened yourself in ${E(s.sandbox)}${s.folder ? ` (${E(s.folder)})` : ''}.\nCrowmark can't show it here: it's in the terminal you opened it from.</span></pre>`;
      foot = `<div class="pfoot"><span class="txt">Opened by hand. It counts toward this sandbox's sessions.</span>${tip('ext')}</div>`;
    }
    return `<section class="pane ${you ? 'you' : ''} ${S.focusPane === s.key ? 'focus' : ''}" data-key="${A(s.key)}" ${t ? `data-task="${A(t.id)}"` : ''} aria-label="Session ${A(s.task ? sid(s.task) : 'yours')}">
      <div class="phead"><div class="r1">${you ? '<span class="youdot" aria-hidden="true"></span>' : '<span class="live" aria-hidden="true"></span>'}
        <span class="who ${you ? (t ? 'you' : 'ext') : 'agent'}">${E(who)}</span>
        ${term ? `<button class="btn sm" type="button" data-act="open-term" data-id="${A(t.id)}" aria-label="Open in terminal">${ICON.term} Open<span class="wide"> in terminal</span></button>` : ''}
        ${headless && (kind === 'build' || kind === 'auto_answer') && t.status === 'building' ? (t.take_over ? '<span class="chip you">taking over</span>' : `<button class="btn sm pri" type="button" data-act="takeover" data-id="${A(t.id)}">${ICON.term} Take over</button>`) : ''}
        <button class="ib lay" type="button" data-act="solo" data-key="${A(s.key)}" aria-label="${solo ? 'Back to split' : 'Expand this pane'}">${solo ? ICON.shrink : ICON.expand}</button>
        <button class="ib" type="button" data-act="closepane" data-key="${A(s.key)}" aria-label="Close this pane">${ICON.close}</button></div>
        ${t ? `<button type="button" class="pt" data-act="select" data-id="${A(t.id)}"><span class="mono mu">${E(sid(t.id))}</span> ${E(t.title)}</button>` : `<span class="pt">${E(s.task && s.title ? `In ${sid(s.task)} ${s.title}` : s.folder || 'Opened by hand')}</span>`}
      </div>${body}${tline(s, all)}${foot}</section>`;
  }
  function shownPanes(all) {
    const keys = new Set(all.map(s => s.key));
    S.panes = S.panes.filter(k => keys.has(k));
    for (const k of [...S.closed]) if (!keys.has(k)) S.closed.delete(k);
    // Fill free panes: your sessions first, then the rest.
    const rest = [...all.filter(isYou), ...all.filter(s => !isYou(s))].filter(s => !S.panes.includes(s.key) && !S.closed.has(s.key));
    while (S.panes.length < S.layout && rest.length) S.panes.push(rest.shift().key);
    return S.panes.slice(0, S.layout).map(k => all.find(s => s.key === k)).filter(Boolean);
  }
  function renderSess() {
    const el = $('#sess'); if (!el) return;
    if (editing(el)) { dirty.sess = true; return; }
    dirty.sess = false;
    const all = allSessions();
    if (rcol()) {
      el.innerHTML = `<div class="rail"><button class="ib" type="button" data-act="rcol" aria-label="Show the sessions" id="rcol-open">${ICON.left}</button>${all.map(s => `<button class="railsbx" type="button" data-act="showsess" data-key="${A(s.key)}" aria-label="${A(s.kind !== 'external' ? sid(s.task) + ' ' + (KIND[s.kind] || s.kind) : 'Your session')}">${isYou(s) ? '<span class="youdot"></span>' : '<span class="live"></span>'}<span>${E(s.kind !== 'external' ? sid(s.task) : 'you')}</span></button>`).join('')}</div>`;
      termMount();
      return;
    }
    const shown = shownPanes(all);
    keepScroll(el, () => {
      el.innerHTML = `<div class="colhead"><button class="ib colapse" type="button" data-act="rcol" aria-label="Collapse the sessions" id="rcol">${ICON.right}</button><h2>Sessions</h2>${tip('livesessions')}<span class="ct">${all.length}</span><span class="sp"></span>
        <span class="seg lay" role="group" aria-label="Panes">${[1, 2, 4].map(n => `<button type="button" data-act="layout" data-v="${n}" aria-pressed="${S.layout === n}" id="layout-${n}" aria-label="${n === 1 ? 'One pane' : n === 2 ? 'Two panes' : 'Four panes'}">${n === 4 ? '2\u00d72' : n}</button>`).join('')}</span>
        <button class="ib lay" type="button" data-act="sfocus" aria-label="${S.sfocus ? 'Give the board its column back' : 'Widen the sessions over the board'}" id="sfocus">${S.sfocus ? ICON.shrink : ICON.expand}</button></div>
      ${all.length ? `<div class="stabs" role="group" aria-label="Choose sessions">${all.map(s => `<button class="stab ${isYou(s) ? (s.kind === 'external' ? 'you ext' : 'you') : ''}" type="button" data-act="showsess" data-key="${A(s.key)}" aria-pressed="${shown.some(x => x.key === s.key)}"><i aria-hidden="true"></i>${E(s.kind === 'external' ? 'Your session' : `${sid(s.task)} ${KIND[s.kind] || cap1(s.kind)}`)}</button>`).join('')}</div>
      <div class="panes l${S.layout} n${shown.length}">${shown.map(s => paneHTML(s, all)).join('') || '<div class="empty">No pane open. Pick a session above.</div>'}</div>`
        : '<div class="empty">No sessions running. Manual builds and take\u2011overs open here as terminals; headless plans, builds and reviews show their activity as it happens.</div>'}`;
    });
    termMount();
  }
  // Only the headless streams, for run output (cheap, and keeps terminals alone).
  function renderStreams() {
    for (const pre of $$('#sess pre[data-stream]')) {
      const t = syTask(pre.dataset.stream); if (!t) continue;
      const stick = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 6;
      pre.innerHTML = streamHTML(t);
      if (stick) pre.scrollTop = pre.scrollHeight;
    }
  }
  function renderPtabs() {
    const el = $('#ptabs'); if (!el) return;
    const n = needList().length, live = allSessions().length;
    el.innerHTML = [['fleet', 'Fleet', `${live} live`], ['board', 'Board', n ? `${n} need you` : ''], ['sess', 'Sessions', `${live}`]].map(([k, l, b]) => `<button type="button" role="tab" aria-selected="${S.ptab === k}" data-act="ptab" data-v="${k}" id="ptab-${k}">${l}${b ? `<span class="${k === 'board' ? 'bdg' : 'mu'}">${E(b)}</span>` : ''}</button>`).join('');
  }
  // After the shown panes change: fetch what they need (run output, pane ids), then redraw them.
  function panesChanged() { render(); refreshPanes().then(() => { renderSess(); renderStreams(); }).catch(() => {}); }
  function showSess(key) {
    S.closed.delete(key);
    const i = S.panes.indexOf(key);
    if (i < 0 || i >= S.layout || phone()) S.panes = [key, ...S.panes.filter(x => x !== key)];
    S.focusPane = key; S.rcol = false;
    if (phone()) S.ptab = 'sess';
  }

  // ── add project ───────────────────────────────────────────────────────
  function addDialog() {
    const a = S.adding; const d = $('#add'); if (!d) return;
    const wsOpts = S.cmws.map(w => `<option value="${A(w.id)}">${E(w.id)}</option>`).join('');
    d.innerHTML = `<h2>Add project</h2>
      <div class="seg" role="tablist">${[['new', 'New repo'], ['into', 'Repo into a workspace'], ['import', 'Import from slot']].map(([k, l]) => `<button type="button" aria-pressed="${a.kind === k}" data-act="add-kind" data-kind="${k}" ${k === 'into' && !S.cmws.length ? 'disabled' : ''}>${l}</button>`).join('')}</div>
      ${a.kind === 'import' ? `<p class="t2">A folder you use with the slot tool (it has a <span class="mono">sandbox.toml</span>). Crowmark only reads it: it makes its own project in <span class="mono">${E(S.projectsDir)}/&lt;name&gt;</span> with the same repos, secrets and hooks, and its own sandbox. The slot folder, its clones and sandboxes stay as they are.</p>
        <label class="f" for="ap-import">Slot folder or its sandbox.toml (full path)</label><input class="in full" id="ap-import" placeholder="/home/you/my-slot">`
      : `<label class="f" for="ap-repo">Git repo (full path on this machine)</label><input class="in full" id="ap-repo" placeholder="/home/you/code/my-app">
        <label class="f" for="ap-name">Name (optional)</label><input class="in full" id="ap-name" placeholder="my-app">
        ${a.kind === 'into' ? `<label class="f" for="ap-ws">Workspace (cloned into each of its crows)</label><select class="sel" id="ap-ws">${wsOpts}</select>`
        : `<label class="f" for="ap-mem">Sandbox memory</label><select class="sel" id="ap-mem">${['4g', '6g', '8g', '12g', '16g'].map(m => `<option>${m}</option>`).join('')}</select>
        <p class="t2">Creates <span class="mono">${E(S.projectsDir)}/&lt;name&gt;</span>, clones the repo there and starts a sandbox. Cards get their own worktrees and branches in it.</p>`}`}
      ${a.log ? `<pre class="pre" id="add-log">${E(a.log.join('\n'))}</pre>` : ''}
      ${a.skipped && a.skipped.length ? `<div class="warn" id="add-skipped"><b>Skipped ${a.skipped.length} project(s) that can't be cloned</b> (not in the new workspace):
        <ul>${a.skipped.map(p => `<li><b>${E(p.name)}</b>: ${E(p.reason)}<br><span class="t2">To add it: ${E(p.fix)}</span></li>`).join('')}</ul></div>` : ''}
      ${a.warnings && a.warnings.length ? `<div class="note" id="add-warnings">${a.warnings.map(w => E(w)).join('<br>')}</div>` : ''}
      ${a.error ? `<div class="warn" id="add-error" style="white-space:pre-wrap">${E(a.error)}</div>` : ''}
      <div class="row" style="margin-top:12px"><span class="sp"></span><button class="btn quiet" type="button" data-act="add-close">Close</button><button class="btn pri" type="button" data-act="add-go" id="add-go" ${S.busy ? 'disabled' : ''}>${S.busy === 'add' ? 'Adding\u2026 (a sandbox can take a minute)' : 'Add'}</button></div>`;
  }

  // ── actions ───────────────────────────────────────────────────────────
  async function act(name, fn, okMsg) {
    if (S.busy) return; S.busy = name;
    // Don't re-render here: fn reads the form, and a re-render would reset it.
    document.querySelectorAll('button[data-act]').forEach(b => { if (!b.disabled) { b.disabled = true; b.dataset.busy = '1'; } });
    try { const r = await fn(); if (okMsg) toast(typeof okMsg === 'function' ? okMsg(r) : okMsg); await refresh(true); return r; }
    catch (e) { toast(e.message); throw e; }
    finally {
      S.busy = ''; render(); if (S.adding) addDialog();
      document.querySelectorAll('button[data-busy]').forEach(b => { b.disabled = false; delete b.dataset.busy; });
    }
  }
  const tid = el => encodeURIComponent((el && el.dataset && el.dataset.id) || S.sel);
  const num = sel => +(($(sel) || {}).value || 0);
  // Empty field → null (no limit).
  const opt = sel => { const v = (($(sel) || {}).value || '').trim(); return v === '' ? null : +v; };

  async function select(cid) {
    if (S.sel !== cid) { S.sel = cid; S.task = null; S.diff = null; S.agent = 'all'; S.sub = ownTab(syTask(cid)); S.subPicked = false; S.subStatus = (syTask(cid) || {}).status; }
    S.drawer = null; S.ptab = 'board'; if (S.sfocus) S.sfocus = false;
    render();
    await refreshTask(); render();
  }
  function closeDrawer() { S.sel = null; S.task = null; S.drawer = null; render(); }

  const handlers = {
    project: el => { S.pid = el.value; lsSet('cm-project', S.pid); S.sel = null; S.drawer = null; S.panes = []; loadCards().then(render); },
    theme: el => { S.theme = el.dataset.v; lsSet('cm-theme', S.theme === 'system' ? null : S.theme); render(); },
    cap: el => act('cap', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/mode_cap`, { mode_cap: el.value }), 'Mode cap saved').catch(() => {}),
    maxsbx: el => act('maxsbx', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/max_sandboxes`, { max_sandboxes: +el.dataset.v }), `Up to ${el.dataset.v} sandbox${el.dataset.v === '1' ? '' : 'es'} in this crow`).catch(() => {}),
    pull: el => act('pull', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/pull`), r => r.results.map(x => `${x.project}: ${x.message}`).join(' \u00b7 ')).catch(() => {}),
    stop: el => { if (confirm('Stop this crow\'s sandboxes? Sessions you opened in them stop too. Its cards wait until you start it again.')) act('stop', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/stop`), 'Sandboxes stopped').catch(() => {}); },
    start: el => act('start', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/start`), 'Started: its cards carry on').catch(() => {}),
    pause: () => act('pause', () => call('POST', '/api/cm/dispatch/pause'), 'Dispatch paused: nothing new starts').catch(() => {}),
    resume: () => act('resume', () => call('POST', '/api/cm/dispatch/resume'), 'Dispatch resumed').catch(() => {}),
    signout: () => call('DELETE', '/api/session').finally(() => location.reload()),
    'add-open': () => { S.adding = { kind: 'new' }; addDialog(); $('#add').showModal(); },
    'add-close': () => { S.adding = null; $('#add').close(); },
    'add-kind': el => { S.adding = { kind: el.dataset.kind }; addDialog(); },
    'add-go': () => {
      const k = S.adding.kind, v = s => ($(s) || {}).value || '';
      const body = k === 'import' ? { import: v('#ap-import') } : { repo: v('#ap-repo'), name: v('#ap-name') || null, ...(k === 'into' ? { workspace: v('#ap-ws') } : { memory: v('#ap-mem') }) };
      S.adding.error = null;
      act('add', () => call('POST', '/api/cm/projects', body), r => `Added ${r.workspace}${(r.skipped || []).length ? ` (${r.skipped.length} project(s) skipped)` : ''}`)
        .then(r => { Object.assign(S.adding, { log: r.log, skipped: r.skipped || [], warnings: r.warnings || [], done: true }); addDialog(); })
        .catch(e => { if (S.adding) { S.adding.error = e.message; addDialog(); } });
    },
    'needs-all': () => { S.needsAll = !S.needsAll; renderBoard(); },
    jump: () => { const n = needList()[0]; if (n) select(n.t.id); },
    master: () => { S.drawer = 'master'; S.sel = null; S.task = null; S.ptab = 'board'; S.sfocus = false; render(); loadMaster().then(renderBoard).catch(() => {}); },
    sub: el => { S.sub = el.dataset.sub; S.subPicked = true; renderBoard(); refreshTask().then(renderBoard); },
    agent: el => { S.agent = el.dataset.v; renderBoard(); },
    raw: el => { S.raw = el.checked; renderBoard(); },
    'models-toggle': (el, e) => { e.preventDefault(); S.modelsOpen = !S.modelsOpen; const d = $('#models'); if (d) d.open = S.modelsOpen; },
    select: el => select(el.dataset.id),
    close: () => closeDrawer(),
    lcol: () => { S.lcol = !lcol(); render(); },
    rcol: () => { S.rcol = !rcol(); if (S.rcol) S.sfocus = false; panesChanged(); },
    lane: el => {
      const k = el.dataset.v;
      if (S.minLanes.includes(k)) {
        S.minLanes = S.minLanes.filter(x => x !== k);
        // Not enough room for another full column: fold the other edge one.
        const bw = $('#board').clientWidth, open = 4 - S.minLanes.length;
        if (open * 184 + (4 - open) * 52 + 24 > bw) { const v = ['backlog', 'done', 'todo'].find(x => x !== k && !S.minLanes.includes(x)); if (v) S.minLanes.push(v); }
      } else S.minLanes.push(k);
      renderBoard();
    },
    pcol: el => { S.pcol = el.dataset.v; renderBoard(); },
    ptab: el => { S.ptab = el.dataset.v; render(); },
    layout: el => { S.layout = +el.dataset.v; lsSet('cm-layout', String(S.layout)); if (S.layout === 4) S.sfocus = true; else if (S.layout === 1 && S.sfocus) S.sfocus = false; panesChanged(); },
    sfocus: () => { S.sfocus = !S.sfocus; if (!S.sfocus && S.layout === 4) S.layout = 2; if (S.sfocus) { S.sel = S.sel; } render(); },
    solo: el => { const k = el.dataset.key; if (S.sfocus && S.layout === 1) { S.sfocus = false; S.layout = 2; } else { S.panes = [k, ...S.panes.filter(x => x !== k)]; S.layout = 1; S.sfocus = true; } S.focusPane = k; panesChanged(); },
    closepane: el => { const k = el.dataset.key; S.panes = S.panes.filter(x => x !== k); S.closed.add(k); if (S.layout > 1 && S.panes.length < S.layout) S.layout = Math.max(1, S.panes.length >= 2 ? 2 : 1); panesChanged(); },
    showsess: el => { showSess(el.dataset.key); panesChanged(); },
    'nc-open': el => { S.newcard = el.dataset.col; S.minLanes = S.minLanes.filter(x => x !== el.dataset.col); S.pcol = el.dataset.col; closeDrawerQuiet(); renderBoard(); const t = $('#nc-title'); if (t) t.focus(); },
    'nc-cancel': () => { S.newcard = null; renderBoard(); },
    'nc-save': el => {
      const title = $('#nc-title').value.trim(); if (!title) { toast('Give the card a title'); return; }
      const g = group();
      const body = { title, body: $('#nc-body').value, project_id: ($('#nc-repo') || {}).value || (g && g.repos[0].id) || S.pid, column: el.dataset.col, plan_model: $('#nc-model').value || null };
      act('nc', () => call('POST', '/api/tasks', body)).then(c => { S.newcard = null; delete S.draft['new|title']; delete S.draft['new|body']; S.sel = null; select(c.id).then(() => { S.sub = 'details'; renderBoard(); }); }).catch(() => {});
    },
    'ce-save': () => act('ce', () => call('PUT', '/api/tasks/' + tid(), { title: $('#ce-title').value, body: $('#ce-body').value, plan_model: $('#ce-model').value || null }), 'Saved').then(clearDrafts('ce-title', 'ce-body', 'ce-model')).catch(() => {}),
    'ce-delete': () => { if (confirm('Delete this card?')) act('del', () => call('DELETE', '/api/tasks/' + tid()), 'Deleted').then(() => closeDrawer()).catch(() => {}); },
    move: el => act('move', () => call('PUT', '/api/tasks/' + tid(), { column: el.dataset.col }), 'Moved to To do: planning starts when there\'s room').catch(() => {}),
    mode: el => {
      setDraft('mode', el.dataset.v);
      $$('[data-act=mode]').forEach(b => { if (b.getAttribute('role') === 'radio') b.setAttribute('aria-checked', String(b.dataset.v === el.dataset.v)); else b.setAttribute('aria-pressed', String(b.dataset.v === el.dataset.v)); });
      const n = $('#auto-note'); if (n) n.hidden = el.dataset.v !== 'auto';
      renderBoard();
    },
    approve: () => {
      const b = S.task.proposal.binding, models = { ...b.models };
      STEPS.forEach(s => { const el = $('#m-' + s.k); if (el) models[s.k] = el.value; });
      const mode = dv('mode', b.mode);
      const body = { plan_hash: b.plan_hash, base_sha: b.base_sha, criteria_hash: b.criteria_hash, mode, models,
        budget: { turns: opt('#b-turns'), minutes: opt('#b-min'), dollars: opt('#b-usd') } };
      const card = S.sel;
      act('approve', () => call('POST', `/api/cm/tasks/${tid()}/approve`, body), 'Approved').then(() => { clearDrafts(...APPROVAL)(); S.sub = 'activity'; if (mode === 'manual') { showSess('t:' + card); render(); } }).catch(() => {});
    },
    reject: () => {
      const fb = ($('#feedback') || {}).value || draft('feedback');
      if (!fb.trim()) { S.sub = 'plan'; renderBoard(); const f = $('#feedback'); if (f) { f.focus(); f.scrollIntoView({ block: 'center' }); } toast('Say what the planner should change'); return; }
      act('reject', () => call('POST', `/api/cm/tasks/${tid()}/reject`, { feedback: fb }), 'Sent back to the planner').then(clearDrafts('feedback', ...APPROVAL)).catch(() => {});
    },
    retry: () => act('retry', () => call('POST', `/api/cm/tasks/${tid()}/retry`), 'Queued again').catch(() => {}),
    cancel: el => { if (confirm('Cancel this card? Its run stops and the card goes back to Backlog.')) act('cancel', () => call('POST', `/api/cm/tasks/${tid(el)}/cancel`, {}), 'Cancelled').catch(() => {}); },
    answer: () => {
      const add = { turns: num('#add-turns'), minutes: num('#add-min'), dollars: num('#add-usd') };
      const text = ($('#answer') || {}).value ?? draft('answer');
      const body = { text, ...(add.turns || add.minutes || add.dollars ? { add_budget: add } : {}) };
      act('answer', () => call('POST', `/api/cm/tasks/${tid()}/answer`, body), 'Answered: it carries on').then(clearDrafts('answer', 'add-turns', 'add-min', 'add-usd')).catch(() => {});
    },
    takeover: el => { const card = (el.dataset.id) || S.sel; act('takeover', () => call('POST', `/api/cm/tasks/${encodeURIComponent(card)}/takeover`), r => r.pending ? 'You take over when the current run finishes' : 'Session opened').then(r => { if (r && !r.pending) { showSess('t:' + card); render(); } }).catch(() => {}); },
    finish: el => act('finish', () => call('POST', `/api/cm/tasks/${tid()}/finish`, { outcome: el.dataset.outcome }), el.dataset.outcome === 'done' ? 'Done' : 'Marked failed').catch(() => {}),
    reopen: () => { const card = S.sel; act('reopen', () => call('POST', `/api/cm/tasks/${tid()}/reopen`), 'Session reopened').then(() => { showSess('t:' + card); render(); }).catch(() => {}); },
    'open-term': el => {
      const card = (el.dataset.id) || S.sel;
      act('term', () => call('POST', `/api/cm/tasks/${encodeURIComponent(card)}/terminal`), r => r.opened ? `Opening ${r.terminal}` : 'Paste the command in a terminal')
        .then(r => { if (r.opened) delete S.termCmd[card]; else S.termCmd[card] = r; render(); }).catch(() => {});
    },
    // A switch: saved straight away, even while something else is being done.
    'term-auto': el => call('POST', '/api/cm/settings', { open_sessions_in_terminal: el.checked })
      .then(r => { S.settings = r; toast(r.open_sessions_in_terminal ? 'Manual sessions open in your terminal' : 'Manual sessions stay in the browser'); })
      .catch(e => { el.checked = !el.checked; toast(e.message); }),
    'copy-cmd': el => {
      const c = S.termCmd[el.dataset.id || S.sel]; if (!c) return;
      const done = () => toast('Copied');
      const box = el.closest('.note'), pre = box && $('pre', box);
      const fallback = () => { const r = document.createRange(); r.selectNodeContents(pre); const s = getSelection(); s.removeAllRanges(); s.addRange(r); try { document.execCommand('copy'); done(); } catch { toast('Select the command and copy it'); } };
      if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(c.command).then(done, fallback); else fallback();
    },
    'term-retry': el => { termDrop(el.dataset.id); renderSess(); },
    send: el => {
      const id = el.dataset.id, inp = el.parentNode.querySelector('.send');
      act('send', () => call('POST', `/api/cm/tasks/${encodeURIComponent(id)}/send`, { text: inp ? inp.value : '' }), 'Sent').then(() => { delete S.draft['|send-' + id]; renderSess(); }).catch(() => {});
    },
    push: () => act('push', () => call('POST', `/api/cm/tasks/${tid()}/push`, {}), r => `Pushed ${r.branch}`).catch(e => {
      if (e.info && e.info.secrets && confirm(`${e.message}\n\n${e.info.secrets.map(f => `${f.kind} in ${f.file}:${f.line}`).join('\n')}\n\nPush anyway?`)) {
        act('push', () => call('POST', `/api/cm/tasks/${tid()}/push`, { allow_secrets: true }), r => `Pushed ${r.branch}`).catch(() => {});
      }
    }),
    'diff-reload': () => { S.diff = null; renderBoard(); refreshTask().then(renderBoard); },
    est: () => estimate(),
    ask: () => {
      const q = $('#ask').value.trim(); if (!q) return;
      act('ask', () => call('POST', '/api/cm/master', { question: q })).then(() => { delete S.draft['|ask']; return loadMaster(); }).then(renderBoard).catch(() => loadMaster().then(renderBoard));
    },
  };
  function closeDrawerQuiet() { if (S.sel || S.drawer) { S.sel = null; S.task = null; S.drawer = null; } }

  document.addEventListener('click', e => {
    const el = e.target.closest('[data-act]');
    if (!el || el.tagName === 'SELECT' || (el.tagName === 'INPUT' && el.type !== 'button')) {
      const card = !el && e.target.closest('[data-card]'); if (card) select(card.dataset.card); return;
    }
    const h = handlers[el.dataset.act]; if (h) { e.preventDefault(); h(el, e); }
  });
  document.addEventListener('change', e => { const el = e.target.closest('[data-act]'); if (el && (el.tagName === 'SELECT' || el.type === 'checkbox')) { const h = handlers[el.dataset.act]; if (h) h(el, e); } });
  document.addEventListener('input', e => {
    const el = e.target;
    if (el.dataset && el.dataset.draft) { if (el.dataset.draft === 'ask' || el.dataset.draft.startsWith('send-')) S.draft['|' + el.dataset.draft] = el.value; else setDraft(el.dataset.draft, el.value); }
    if (el.id === 'nc-title') S.draft['new|title'] = el.value;
    if (el.id === 'nc-body') S.draft['new|body'] = el.value;
  });
  document.addEventListener('keydown', e => {
    if (e.key === 'Escape') {
      if ($('#tip.on')) { hideTip(); return; }
      if ($('#add[open]')) return;
      if (/^(INPUT|TEXTAREA|SELECT)$/.test((document.activeElement || {}).tagName || '')) return;
      if (S.sel || S.drawer) closeDrawer();
      return;
    }
    if ((e.key === 'Enter' || e.key === ' ') && e.target.matches && e.target.matches('[data-card]')) { e.preventDefault(); select(e.target.dataset.card); }
    if (e.key === 'Enter' && e.target.classList && e.target.classList.contains('send')) { e.preventDefault(); const b = e.target.parentNode.querySelector('[data-act=send]'); if (b) b.click(); }
  });
  document.addEventListener('focusout', () => setTimeout(() => { if (dirty.fleet) renderFleet(); if (dirty.board) renderBoard(); if (dirty.sess) renderSess(); }, 0));
  // Drag cards between columns.
  document.addEventListener('dragstart', e => { const c = e.target.closest && e.target.closest('[data-card]'); if (c) { S.dragging = true; e.dataTransfer.setData('text/plain', c.dataset.card); } });
  // The drag is over (dropped or abandoned): catch up on what changed meanwhile.
  document.addEventListener('dragend', () => { S.dragging = false; $$('.lane.drop').forEach(l => l.classList.remove('drop')); if (dirty.board) renderBoard(); });
  document.addEventListener('dragover', e => { const col = e.target.closest && e.target.closest('.lane'); if (col) { e.preventDefault(); col.classList.add('drop'); } });
  document.addEventListener('dragleave', e => { const col = e.target.closest && e.target.closest('.lane'); if (col && !col.contains(e.relatedTarget)) col.classList.remove('drop'); });
  document.addEventListener('drop', e => {
    const col = e.target.closest && e.target.closest('.lane'); if (!col) return; e.preventDefault(); col.classList.remove('drop');
    const cid = e.dataTransfer.getData('text/plain'); const c = S.cards.find(x => x.id === cid);
    if (c && c.column !== col.dataset.col) call('PUT', '/api/tasks/' + encodeURIComponent(cid), { column: col.dataset.col }).then(() => refresh(true)).catch(err => toast(err.message));
  });
  // Folding the side columns by hand holds until the window crosses a size step.
  const wcat = () => innerWidth <= 700 ? 0 : innerWidth < 960 ? 1 : innerWidth < 1180 ? 2 : 3;
  let lastCat = wcat();
  addEventListener('resize', () => { clearTimeout(window.__cmRs); window.__cmRs = setTimeout(() => { if (wcat() !== lastCat) { lastCat = wcat(); S.lcol = S.rcol = null; } render(); }, 120); });
  window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => render());
  window.CM = { select, refresh: () => refresh(true), state: S, termText, term: id => (id ? TT.get(id) : [...TT.values()].find(x => x.term)), showSess: k => { showSess(k); render(); } };

  // ── tooltips: one floating element in <body>, never clipped ─────────
  let tipFor = null;
  function showTip(t) {
    const tipEl = $('#tip'); if (!tipEl) return;
    tipEl.innerHTML = `<b>${E(t.dataset.tipTitle || '')}</b>${E(t.dataset.tip)}`;
    tipEl.classList.add('on'); tipFor = t; t.setAttribute('aria-describedby', 'tip');
    const r = t.getBoundingClientRect(), m = 8, vw = innerWidth, vh = innerHeight;
    tipEl.style.left = '0px'; tipEl.style.top = '0px';
    const w = tipEl.offsetWidth, h = tipEl.offsetHeight;
    let top = r.bottom + 6; if (top + h > vh - m) top = r.top - 6 - h; if (top < m) top = Math.max(m, Math.min(vh - m - h, r.bottom + 6));
    let left = r.left + r.width / 2 - w / 2; left = Math.max(m, Math.min(vw - m - w, left));
    tipEl.style.left = left + 'px'; tipEl.style.top = top + 'px';
  }
  function hideTip() { const tipEl = $('#tip'); if (tipEl) tipEl.classList.remove('on'); if (tipFor) tipFor.removeAttribute('aria-describedby'); tipFor = null; }
  document.addEventListener('mouseover', ev => { const t = ev.target.closest && ev.target.closest('[data-tip]'); if (t) showTip(t); else if (tipFor) hideTip(); });
  document.addEventListener('focusin', ev => { const t = ev.target.closest && ev.target.closest('[data-tip]'); if (t) showTip(t); else hideTip(); });
  addEventListener('scroll', () => { if (!tipFor) return; const r = tipFor.getBoundingClientRect(); if (!tipFor.isConnected || r.bottom < 0 || r.top > innerHeight) hideTip(); else showTip(tipFor); }, true);

  // ── resizable columns ────────────────────────────────────────────────
  function dragHandle(id, side) {
    const h = document.getElementById(id);
    const apply = px => {
      const vw = innerWidth, other = side === 'l' ? $('#sess').offsetWidth : $('#fleet').offsetWidth;
      const minB = S.sfocus ? 0 : 480;
      const max = side === 'l' ? Math.min(440, vw - other - minB - 14) : Math.min(S.sfocus ? vw : 760, vw - other - minB - 14);
      const v = Math.round(Math.max(side === 'l' ? 248 : 320, Math.min(max, px)));
      document.documentElement.style.setProperty(side === 'l' ? '--wl' : '--wr', v + 'px');
      lsSet(side === 'l' ? 'cm-wl' : 'cm-wr', String(v));
      h.setAttribute('aria-valuenow', v);
    };
    h.addEventListener('pointerdown', e => {
      if ((side === 'l' && lcol()) || (side === 'r' && rcol())) return;
      h.setPointerCapture(e.pointerId); h.classList.add('drag');
      const mv = ev => apply(side === 'l' ? ev.clientX : innerWidth - ev.clientX);
      const up = () => { h.classList.remove('drag'); h.removeEventListener('pointermove', mv); h.removeEventListener('pointerup', up); };
      h.addEventListener('pointermove', mv); h.addEventListener('pointerup', up);
    });
    h.addEventListener('keydown', e => {
      const cur = (side === 'l' ? $('#fleet') : $('#sess')).offsetWidth;
      const d = e.key === 'ArrowLeft' ? -16 : e.key === 'ArrowRight' ? 16 : 0; if (!d) return;
      e.preventDefault(); apply(cur + (side === 'l' ? d : -d));
    });
    h.addEventListener('dblclick', () => { document.documentElement.style.removeProperty(side === 'l' ? '--wl' : '--wr'); lsSet(side === 'l' ? 'cm-wl' : 'cm-wr', null); });
  }

  // ── refresh: live events, plus a slow poll as a safety net ───────────
  async function refreshTask() {
    if (!S.sel) return;
    await loadTask();
    const t = S.task;
    if (!t) return;
    // The card moved on (planned, built, pushed): show its own tab, unless you picked one.
    if (t.status !== S.subStatus) { if (!S.subPicked) S.sub = ownTab(t); S.subStatus = t.status; S.subPicked = false; }
    await loadFeed().catch(() => {});
    if (S.sub === 'activity') for (const r of t.runs || []) if (!S.runs[r] || r === t.current_run) await loadRun(r);
    if (S.sub === 'changes') { try { S.diff = await call('GET', `/api/cm/tasks/${tid()}/diff`); } catch (e) { S.diff = { error: e.message }; } }
    if (t.status === 'ended' && S.sub === 'activity') { try { S.screen[t.id] = await call('GET', `/api/cm/tasks/${tid()}/screen?lines=300`); } catch { /* gone */ } }
    if (liveTerm(t)) S.detail[t.id] = { ...(S.detail[t.id] || {}), pane: t.pane };
  }
  // What the shown panes need: a manual session's pane id, a headless run's output.
  async function refreshPanes() {
    const all = allSessions(); const shown = rcol() ? [] : shownPanes(all);
    await Promise.all(shown.map(async s => {
      const t = s.task && syTask(s.task); if (!t) return;
      if (s.kind === 'manual' && liveTerm(t)) {
        try { const d = await call('GET', '/api/cm/tasks/' + encodeURIComponent(t.id)); S.detail[t.id] = { pane: d.pane }; } catch { /* gone */ }
        const T = TT.get(t.id);
        if (T && T.failed) { try { S.screen[t.id] = await call('GET', `/api/cm/tasks/${encodeURIComponent(t.id)}/screen?lines=300`); } catch { /* gone */ } }
      } else if (t.current_run) await loadRun(t.current_run);
    }));
  }
  let pending = null, inflight = false;
  async function refresh(now) {
    if (!now) { clearTimeout(pending); pending = setTimeout(() => refresh(true), 150); return; }
    if (inflight) { clearTimeout(pending); pending = setTimeout(() => refresh(true), 200); return; }
    inflight = true;
    try { await loadAll(); await refreshTask(); await refreshPanes(); render(); }
    catch (e) { toast(e.message); }
    finally { inflight = false; }
  }
  function live() {
    const es = new EventSource('/api/cm/stream');
    es.onmessage = ev => {
      let m; try { m = JSON.parse(ev.data); } catch { return; }
      if (m.kind === 'run') {
        const onShow = $(`#sess pre[data-stream="${CSS.escape(m.task || '')}"]`);
        if (m.task === S.sel || onShow) loadRun(m.run_id).then(() => { renderStreams(); if (m.task === S.sel && S.sub === 'activity') renderBoard(); });
        return;
      }
      refresh();
    };
  }
  // A pane in text view (no terminal): look at the screen every second.
  setInterval(() => {
    if (document.hidden) return;
    for (const [id, T] of TT) {
      if (!T.failed) continue;
      const pre = $(`#sess .pane[data-task="${CSS.escape(id)}"] .screen-text`); if (!pre) continue;
      call('GET', `/api/cm/tasks/${encodeURIComponent(id)}/screen?lines=300`).then(sc => { S.screen[id] = sc; pre.textContent = sc.text; pre.scrollTop = pre.scrollHeight; }).catch(() => {});
    }
  }, 1000);
  setInterval(() => { if (!document.hidden) refresh(); }, 15000);

  renderShell();
  refresh(true).then(live);
})();
