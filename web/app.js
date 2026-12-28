// Crowmark UI: one tab. The board on the left; on the right, the selected
// card (plan → approve → build → changes → push) or the master agent.
// Live updates come over /api/cm/stream (server-sent events).
// Everything from the server is escaped (E/A) or sanitised markdown (MD).
'use strict';
(() => {
  const $ = (s, el = document) => el.querySelector(s);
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
    queued: ['Queued', 'faint'], blocked: ['Blocked', 'bad'], planning: ['Planning', 'run'], awaiting_approval: ['Approve plan', 'you'],
    approved: ['Approved', 'run'], building: ['Building', 'run'], ended: ['Session ended', 'you'], needs_you: ['Needs you', 'you'],
    ready: ['Ready', 'ok'], done: ['Done', 'ok'], failed: ['Failed', 'bad'], cancelled: ['Cancelled', 'faint'],
  };
  const chip = (st, extra) => { const [l, t] = STATUS[st] || [st, 'faint']; return `<span class="chip t-${t}" data-status="${A(st)}">${E(l)}${extra ? ' · ' + E(extra) : ''}</span>`; };
  const help = tip => `<span class="help" tabindex="0" data-tip="${A(tip)}">?</span>`;
  const short = (s, n) => (s || '').slice(0, n);

  const S = {
    projects: [], ws: [], projectsDir: '', sy: { tasks: [], paused: false, workspaces: [] }, cards: [], pid: localStorage.getItem('cm-project') || '',
    sel: null, task: null, tab: 'card', sub: 'overview', runs: {}, runSel: null, follow: true, full: false, diff: null, screen: null,
    master: { history: [], model: '', watch_minutes: 0 }, models: null, draft: {}, busy: '', adding: null, newcard: null, feed: [],
    settings: { open_sessions_in_terminal: false }, termCmd: {},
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
  const clearDrafts = (...ks) => () => { ks.forEach(clearDraft); renderRight(); };
  const APPROVAL = ['mode', 'm-build', 'm-sub', 'm-auto', 'm-review', 'b-turns', 'b-min', 'b-usd'];

  // ── data ──────────────────────────────────────────────────────────────
  const syTask = id => S.sy.tasks.find(t => t.id === id);
  const wsOf = pid => S.ws.find(w => w.projects.some(p => p.board_project === pid));
  const projName = id => (S.projects.find(p => p.id === id) || {}).name || id;

  async function loadAll() {
    const [projects, ws, sy, settings] = await Promise.all([call('GET', '/api/projects'), call('GET', '/api/cm/projects'), call('GET', '/api/cm/state'), call('GET', '/api/cm/settings')]);
    S.projects = projects; S.ws = ws.workspaces; S.projectsDir = ws.projects_dir; S.sy = sy; S.settings = settings;
    if (!S.projects.some(p => p.id === S.pid)) S.pid = (S.projects[0] || {}).id || '';
    if (!S.models) S.models = await call('GET', '/api/cm/models');
    await loadCards();
  }
  async function loadCards() { S.cards = S.pid ? await call('GET', '/api/tasks?project_id=' + encodeURIComponent(S.pid)) : []; }
  async function loadTask() {
    if (!S.sel) { S.task = null; return; }
    try { S.task = await call('GET', '/api/cm/tasks/' + encodeURIComponent(S.sel)); }
    catch (e) { if (e.status === 404) S.task = null; else throw e; }
    const runs = (S.task && S.task.runs) || [];
    if (runs.length && (S.follow || !runs.includes(S.runSel))) S.runSel = runs[runs.length - 1];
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
  async function loadFeed() {
    const d = await call('GET', '/api/cm/feed?since=0&limit=1000');
    S.feed = d.entries.filter(e => e.task_id === S.sel);
  }

  // ── render ────────────────────────────────────────────────────────────
  function render() { renderShell(); renderLeft(); renderRight(); }
  function editing(root) { const a = document.activeElement; return a && root && root.contains(a) && /^(INPUT|TEXTAREA|SELECT)$/.test(a.tagName); }
  let dirty = { left: false, right: false };

  function renderShell() {
    if ($('#shell')) { renderTop(); return; }
    $('#app').innerHTML = `<div class="shell" id="shell"><header class="top" id="top"></header>
      <div class="split"><main class="left" id="left"></main><aside class="right" id="right"></aside></div></div>
      <dialog id="add"></dialog>`;
    renderTop();
  }

  function renderTop() {
    const ws = wsOf(S.pid);
    const opts = S.projects.map(p => { const w = wsOf(p.id); return `<option value="${A(p.id)}" ${p.id === S.pid ? 'selected' : ''}>${E(p.name)}${w ? '' : ' (no sandbox)'}</option>`; }).join('');
    const agents = ws ? ws.agents.map(a => `<span class="agent" title="${A(a.status)}"><span class="dot ${a.running ? 'busy' : /run|up/i.test(a.status) ? 'on' : ''}"></span><span class="mono">${E(a.sandbox)}</span><span class="mute">${E(a.running)} ours${a.external ? ` · ${E(a.external)} yours` : ''}</span></span>`).join('') : '';
    const cap = ws ? (ws.from_config ? `<span class="mute">cap ${E(ws.mode_cap)}</span>` : `<label class="mute">cap <select class="sel" data-act="cap" data-ws="${A(ws.id)}">${['manual', 'assisted', 'auto'].map(m => `<option ${m === ws.mode_cap ? 'selected' : ''}>${m}</option>`).join('')}</select></label>`) : '';
    $('#top').innerHTML = `<span class="brand">Crowmark</span>
      ${S.projects.length ? `<select class="sel" id="proj" data-act="project" aria-label="Project">${opts}</select>` : ''}
      <div class="strip grow" id="strip">${ws ? `${agents}${cap}${help('Mode cap: the most automatic build mode this workspace allows. Terraform always runs manual.')}
        <button class="btn" data-act="pull" data-ws="${A(ws.id)}" ${S.busy ? 'disabled' : ''} title="Fast-forward the sandbox's clones from your repos">Update</button>
        ${ws.held ? `<button class="btn pri" data-act="start" data-ws="${A(ws.id)}" ${S.busy ? 'disabled' : ''} title="Stopped: its cards wait until you start it">Start sandbox</button>`
          : `<button class="btn" data-act="stop" data-ws="${A(ws.id)}" ${S.busy ? 'disabled' : ''}>Stop sandbox</button>`}`
        : S.pid ? '<span class="mute">This project has no sandbox: add it under Add project.</span>' : ''}</div>
      ${S.sy.dispatch_error ? `<span class="chip t-bad" title="${A(S.sy.dispatch_error)}">dispatcher error</span>` : ''}
      ${S.sy.sbx_error ? `<span class="chip t-bad" title="${A(S.sy.sbx_error)}">sbx needs a restart</span>` : ''}
      <button class="btn" data-act="${S.sy.paused ? 'resume' : 'pause'}" id="pause">${S.sy.paused ? 'Resume dispatch' : 'Pause dispatch'}</button>
      <button class="btn pri" data-act="add-open" id="add-btn">Add project</button>
      <button class="btn ghost" data-act="signout">Sign out</button>`;
  }

  function cardMeta(c) {
    const t = syTask(c.id); const bits = [];
    if (t) bits.push(chip(t.status, t.status === 'building' && t.phase ? t.phase : t.mode && ['approved', 'building'].includes(t.status) ? t.mode : ''));
    if (c.plan_model) bits.push(`<span class="mono faint">${E(c.plan_model.replace('claude-', ''))}</span>`);
    if (t && t.pushed) bits.push('<span class="chip t-ok">pushed</span>');
    if (t && t.secrets) bits.push('<span class="chip t-bad">credentials?</span>');
    if (t && t.waiting) bits.push(`<span class="faint">${E(t.waiting)}</span>`);
    return bits.join('');
  }

  function renderLeft() {
    const el = $('#left'); if (!el) return;
    // Not while you type in it, or drag a card: redrawing would drop the drag.
    if (editing(el) || S.dragging) { dirty.left = true; return; }
    dirty.left = false;
    if (!S.projects.length) {
      el.innerHTML = `<div class="empty"><h2>Add your first project</h2><p>Point Crowmark at a git repo (it creates a sandbox), or import a folder you use with the slot tool.</p>
        <button class="btn pri" data-act="add-open">Add project</button></div>`; return;
    }
    const cols = COLS.map(([k, label]) => {
      const cards = S.cards.filter(c => c.column === k);
      const form = S.newcard === k ? `<div class="newcard"><input class="in" style="width:100%" id="nc-title" placeholder="Title" maxlength="300" value="${A(S.draft['new|title'] || '')}">
        <textarea class="ta" id="nc-body" placeholder="What should change? (markdown)">${E(S.draft['new|body'] || '')}</textarea>
        <div class="row" style="margin-top:6px"><select class="sel" id="nc-model" aria-label="Plan model"><option value="">plan: default</option>${MODELS.map(m => `<option>${m}</option>`).join('')}</select>
        <span class="grow"></span><button class="btn ghost" data-act="nc-cancel">Cancel</button><button class="btn pri" data-act="nc-save" data-col="${k}">Add</button></div></div>`
        : (k === 'backlog' || k === 'todo') ? `<button class="btn ghost" data-act="nc-open" data-col="${k}">+ Card</button>` : '';
      return `<section class="col" data-col="${k}"><h3>${E(label)} <span class="faint">${cards.length}</span></h3>
        ${cards.map(c => `<article class="card ${c.id === S.sel ? 'sel' : ''}" draggable="true" data-card="${A(c.id)}" data-task-id="${A(c.id)}"><div class="ttl">${E(c.title)}</div><div class="meta">${cardMeta(c)}</div></article>`).join('')}
        ${form}</section>`;
    }).join('');
    el.innerHTML = `<div class="board" id="board">${cols}</div>`;
  }

  function renderRight() {
    const el = $('#right'); if (!el) return;
    if (editing(el)) { dirty.right = true; return; }
    dirty.right = false;
    const needs = S.sy.tasks.filter(t => ['awaiting_approval', 'needs_you', 'ready', 'ended'].includes(t.status)).length;
    const tabs = `<nav class="tabs"><button class="tab ${S.tab === 'card' ? 'on' : ''}" data-act="tab" data-tab="card">Card${needs ? `<span class="n" title="cards waiting for you">${needs}</span>` : ''}</button>
      <button class="tab ${S.tab === 'master' ? 'on' : ''}" data-act="tab" data-tab="master" id="master-tab">Master agent</button></nav>`;
    el.innerHTML = tabs + `<div class="pane" id="pane">${S.tab === 'master' ? masterView() : cardView()}</div>`;
    termMount();
    const sc = $('#screen'); if (sc) sc.scrollTop = sc.scrollHeight;
    const ch = $('#chat'); if (ch && S.follow) ch.scrollTop = ch.scrollHeight;
    if ($('#est')) estimate();
  }

  function waitingList() {
    const w = S.sy.tasks.filter(t => ['awaiting_approval', 'needs_you', 'ready', 'ended', 'blocked'].includes(t.status));
    if (!w.length) return '<div class="empty">Select a card. Cards you move to <b>To do</b> get a worktree and a plan.</div>';
    return `<div class="h">Waiting for you</div>${w.map(t => `<div class="box row" style="cursor:pointer" data-act="select" data-id="${A(t.id)}">${chip(t.status)}<b class="grow">${E(t.title)}</b><span class="mute">${E(projName(t.project_id))}</span></div>`).join('')}`;
  }

  function cardView() {
    if (!S.sel) return waitingList();
    const c = S.cards.find(x => x.id === S.sel); const t = S.task;
    const title = (t && t.title) || (c && c.title) || S.sel;
    const head = `<div class="row"><h2 class="grow" style="margin:0;font-size:17px">${E(title)}</h2>${t ? chip(t.status) : c ? `<span class="chip t-faint">${E(c.column)}</span>` : ''}
      <button class="btn ghost" data-act="close" title="Close">✕</button></div>
      <div class="row mute" style="font-size:12px;margin-top:3px">${t && t.sandbox ? `<span class="mono">${E(t.sandbox)}</span>` : ''}${t && t.tree ? `<span>branch <span class="mono">${E(t.tree)}</span></span>` : ''}
      ${t && t.plan_model ? `<span>planned by <span class="mono">${E(t.plan_model)}</span></span>` : ''}${t && t.approval ? `<span>${E(t.approval.mode)}</span>` : ''}</div>`;
    if (!t) return head + cardEdit(c, true);
    const late = t.late_edit ? '<div class="mute" id="late-edit" style="margin-top:4px">Edited after approval: this build uses the earlier text.</div>' : '';
    const subs = [['overview', 'Overview'], ['chat', 'Transcript'], ['changes', 'Changes'], ['log', 'Log'], ['card', 'Card']];
    const nav = `<div class="sub">${subs.map(([k, l]) => `<button class="${S.sub === k ? 'on' : ''}" data-act="sub" data-sub="${k}">${l}</button>`).join('')}</div>`;
    const body = S.sub === 'chat' ? chatView(t) : S.sub === 'changes' ? changesView(t) : S.sub === 'log' ? logView() : S.sub === 'card' ? cardEdit(c, false) : overview(t);
    return head + late + nav + body;
  }

  function cardEdit(c, fresh) {
    if (!c) return '<div class="box mute">This card isn\'t on the selected project\'s board.</div>';
    const pm = dv('ce-model', c.plan_model);
    const editable = c.column === 'backlog' || c.column === 'todo';
    return `${fresh && c.column === 'backlog' ? '<div class="box">Move it to <b>To do</b> and Crowmark makes its worktree and a read-only plan for you to approve.</div>' : ''}
      ${editable ? `<label class="f" for="ce-title">Title</label><input class="in" style="width:100%" id="ce-title" data-draft="ce-title" maxlength="300" value="${A(dv('ce-title', c.title))}">
      <label class="f" for="ce-body">Description</label><textarea class="ta" id="ce-body" data-draft="ce-body" style="min-height:160px">${E(dv('ce-body', c.body))}</textarea>
      <label class="f" for="ce-model">Plan model ${help('Which model writes this card\'s plan. Default: ' + ((S.models && S.models.defaults.plan) || ''))}</label>
      <select class="sel" id="ce-model" data-draft="ce-model"><option value="">default</option>${MODELS.map(m => `<option ${m === pm ? 'selected' : ''}>${m}</option>`).join('')}</select>
      <div class="row" style="margin-top:10px"><button class="btn pri" data-act="ce-save">Save</button>${c.column === 'backlog' ? '<button class="btn" data-act="move" data-col="todo">Move to To do (plan it)</button>' : ''}
      <span class="grow"></span><button class="btn bad" data-act="ce-delete">Delete card</button></div>`
      : `<div class="md box">${MD(c.body || '*(no description)*')}</div><div class="mute">Cards can be edited in Backlog or To do.</div>`}`;
  }

  const planBody = text => String(text || '').replace(/^---\n[\s\S]*?\n---\n?/, '');
  const planFacts = plan => {
    const li = xs => (xs || []).map(x => `<span class="tool">${E(x)}</span>`).join('') || '<span class="mute">none</span>';
    return `<div class="row" style="margin:6px 0"><span class="mute">Touches</span>${li(plan.touches)}</div><div class="row"><span class="mute">Checks</span>${li(plan.checks)}</div>`;
  };
  const secretsWarn = list => list && list.length ? `<div class="warn" id="secrets-warn"><b>Possible credentials</b> (masked): ${list.map(f => `${E(f.kind)}${f.file ? ` in ${E(f.file)}:${E(f.line)}` : f.line ? ` (line ${E(f.line)})` : ''} <span class="mono">${E(f.preview)}</span>`).join('; ')}</div>` : '';

  function overview(t) {
    const left = budgetLeft(t);
    const cancel = ['queued', 'blocked', 'planning', 'awaiting_approval', 'approved', 'building', 'needs_you'].includes(t.status) ? `<button class="btn bad" data-act="cancel">Cancel</button>` : '';
    switch (t.status) {
      case 'queued': return `<div class="box">Waiting to plan${t.waiting ? `: ${E(t.waiting)}` : ''}.</div><div class="row">${cancel}</div>`;
      case 'blocked': return `<div class="box bad"><b>Blocked</b><div>${E(t.note)}</div></div><div class="row"><button class="btn pri" data-act="retry">Retry</button>${cancel}</div>`;
      case 'planning': return `<div class="box">Planning with <span class="mono">${E(t.plan_model || '')}</span> (read-only)…</div>${liveChat(t)}<div class="row">${cancel}</div>`;
      case 'awaiting_approval': return approvalView(t);
      case 'approved': return `<div class="box">Approved (${E(t.approval && t.approval.mode)}). ${t.waiting ? `Waiting: ${E(t.waiting)}` : 'Starting…'}</div><div class="row">${cancel}</div>`;
      case 'building': return t.pane ? sessionView(t) : `<div class="box" id="running"><b>Working: ${E(t.phase || 'build')}</b>${left}
          ${t.take_over ? '<div class="mute">You take over when this run and its sub-agents finish.</div>' : ''}</div>${liveChat(t)}
          <div class="row">${t.take_over ? '' : '<button class="btn" data-act="takeover" id="takeover">Take over (manual)</button>'}${cancel}</div>`;
      case 'ended': return sessionView(t) + pushView(t);
      case 'needs_you': return questionView(t) + pushView(t);
      case 'ready': return readyView(t) + pushView(t);
      default: return `<div class="box ${t.status === 'done' ? 'ok' : t.status === 'failed' ? 'bad' : ''}">${chip(t.status)} ${E(t.note || '')}</div>${t.status === 'failed' ? '<div class="row"><button class="btn pri" data-act="retry">Retry (plan again)</button></div>' : ''}${t.status === 'done' ? pushView(t) : ''}`;
    }
  }

  const AUTO_NOTE = 'Auto: checks and the review run code the build can change, so read the changes before you push.';
  function approvalView(t) {
    const p = t.proposal; if (!p) return '<div class="box">Loading the plan…</div>';
    const b = p.binding, plan = t.plan || {};
    const modes = (p.modes || []).map(m => `<option value="${A(m.requested)}" ${m.requested === dv('mode', b.mode) ? 'selected' : ''} ${m.available ? '' : 'disabled'}>${E(m.requested)}${m.effective !== m.requested ? ` (runs as ${E(m.effective)})` : ''}</option>`).join('');
    const rows = STEPS.map(s => `<tr><td style="width:140px"><span class="row" style="gap:5px">${E(s.name)} ${help(s.help)}</span></td><td>${s.k === 'plan'
      ? `<span class="mono">${E(t.plan_model || b.models.plan)}</span>` : `<select class="sel" id="m-${s.k}" data-act="est" data-draft="m-${s.k}">${MODELS.map(m => `<option ${m === dv('m-' + s.k, b.models[s.k]) ? 'selected' : ''}>${m}</option>`).join('')}</select>`}</td></tr>`).join('');
    return `<div class="box you" id="approval"><div class="row"><b class="grow">Approve this plan</b>${p.terraform ? '<span class="chip t-bad">terraform → manual only</span>' : ''}${plan.risk ? `<span class="chip t-faint">risk ${E(plan.risk)}</span>` : ''}</div>
      ${secretsWarn(p.secrets)}${planFacts(plan)}<div class="md" style="margin-top:10px">${MD(planBody(plan.text))}</div>
      <div class="h">Mode ${help('Manual: you drive an interactive session. Assisted: it builds alone and stops for every question. Auto: it also answers bounded technical questions; needs at least one real check; product calls still come to you.')}</div>
      <div class="row"><select class="sel" id="mode" data-act="mode" data-draft="mode">${modes}</select><span class="mute">${E((p.why || []).join('; '))}</span></div>
      <div class="mute" id="auto-note" style="margin-top:6px" ${dv('mode', b.mode) === 'auto' ? '' : 'hidden'}>${E(AUTO_NOTE)}</div>
      <div class="row" style="margin-top:6px">${termSwitch()}</div>
      <div class="h">Models per step</div><table class="t">${rows}</table><div id="est" style="margin-top:6px"></div>
      <div class="h">Budget ${help('Optional limits for the whole build (all runs, answers and review). Leave a field empty for no limit. When a limit runs out it stops and asks you.')}</div>
      <div class="row"><label>turns <input class="in num" id="b-turns" data-draft="b-turns" type="number" min="1" placeholder="no limit" value="${A(dv('b-turns', b.budget.turns))}"></label><label>minutes <input class="in num" id="b-min" data-draft="b-min" type="number" min="1" placeholder="no limit" value="${A(dv('b-min', b.budget.minutes))}"></label><label>$ <input class="in num" id="b-usd" data-draft="b-usd" type="number" min="0.01" step="0.01" placeholder="no limit" value="${A(dv('b-usd', b.budget.dollars))}"></label></div>
      <div class="mono mute" style="margin-top:8px">plan ${E(short(b.plan_hash, 12))} · base ${E(short(b.base_sha, 10))}</div>
      <div class="row" style="margin-top:10px"><button class="btn pri" data-act="approve" id="approve" ${S.busy ? 'disabled' : ''}>Approve</button><button class="btn bad" data-act="cancel">Cancel</button></div>
      <div class="h">Or send it back</div><textarea class="ta" id="feedback" data-draft="feedback" placeholder="What should the planner change?">${E(draft('feedback'))}</textarea>
      <div class="row" style="margin-top:6px"><button class="btn" data-act="reject" id="reject">Replan with feedback</button></div></div>`;
  }

  function estimate() {
    const el = $('#est'); if (!el || !S.task || !S.task.proposal) return;
    const d = S.task.proposal.binding.models, ms = { plan: d.plan };
    STEPS.forEach(s => { if (s.k !== 'plan') ms[s.k] = ($('#m-' + s.k) || {}).value || d[s.k]; });
    const cost = m => { const p = PRICE[m] || PRICE['claude-sonnet-5-5']; return p[0] * 0.8 + p[1] * 0.2; };
    const f = x => STEPS.reduce((a, s) => a + s.share * cost(x[s.k]), 0);
    const pct = Math.round((f(ms) / f(d) - 1) * 100);
    el.innerHTML = pct === 0 ? '<span class="mute">Same estimated cost as the defaults.</span>'
      : `<b class="${pct > 0 ? 't-bad' : 't-ok'}">${pct > 0 ? '+' : '−'}${Math.abs(pct)}%</b> <span class="mute">estimated token cost vs the defaults (rough: list prices × typical share per step)</span>`;
  }

  // "Budget left: …" for the parts that have a limit; nothing when there's no budget.
  function budgetLeft(t) {
    const l = t.budget_left; if (!l) return '';
    const parts = [l.turns != null && `${E(l.turns)} turns`, l.minutes != null && `${E(l.minutes)} min`, l.dollars != null && `$${E(l.dollars)}`].filter(Boolean);
    return parts.length ? `<div class="mute" style="margin-top:6px">Budget left: ${parts.join(' · ')}</div>` : '';
  }
  const hasBudget = t => { const b = t.approval && t.approval.budget; return !!(b && (b.turns != null || b.minutes != null || b.dollars != null)); };

  function questionView(t) {
    const q = t.question || {};
    const src = { agent: 'The agent asked', checks: 'Checks failed', review: 'The reviewer asked for changes', terraform: 'Terraform', budget: 'Budget used up', secrets: 'Possible credentials in the changes', error: 'Something went wrong' }[q.source] || 'Stopped';
    const extra = q.failing ? q.failing.map(f => `<div class="pre">${E(f)}</div>`).join('') : q.notes ? `<div class="md">${MD(q.notes)}</div>` : q.files ? `<div class="pre">${E(q.files.join('\n'))}</div>` : '';
    const tf = q.source === 'terraform';
    const left = budgetLeft(t);
    return `<div class="box you" id="question"><div class="row"><b class="grow">${E(src)}</b>${q.kind ? `<span class="chip t-faint">${E(q.kind)}</span>` : ''}</div>
      <div style="margin-top:6px;white-space:pre-wrap">${E(q.text || '')}</div>${extra}${left}
      ${tf ? '<div class="mute" style="margin-top:8px">Terraform always runs manually: take over to continue in a session you drive, or mark it failed.</div>' : `
      <div class="h">Your answer</div><textarea class="ta" id="answer" data-draft="answer" placeholder="Answer, or tell it what to do next">${E(draft('answer'))}</textarea>
      ${hasBudget(t) ? `<div class="row" style="margin-top:6px"><span class="mute">Add budget:</span><label>turns <input class="in num" id="add-turns" data-draft="add-turns" type="number" min="0" value="${A(dv('add-turns', 0))}"></label><label>min <input class="in num" id="add-min" data-draft="add-min" type="number" min="0" value="${A(dv('add-min', 0))}"></label><label>$ <input class="in num" id="add-usd" data-draft="add-usd" type="number" min="0" step="0.5" value="${A(dv('add-usd', 0))}"></label></div>` : ''}
      <div class="row" style="margin-top:8px"><button class="btn pri" data-act="answer" id="answer-btn">Answer and continue</button></div>`}
      <div class="row" style="margin-top:8px"><button class="btn" data-act="takeover" id="takeover">Take over (manual)</button><button class="btn bad" data-act="finish" data-outcome="failed">Mark failed</button></div></div>`;
  }

  function readyView(t) {
    const r = t.review || {}, c = t.checks;
    return `<div class="box ok" id="ready"><b>Built, checked and reviewed</b>
      ${c ? `<div class="mute" style="margin-top:6px">Checks: ${c.passed ? 'all passed' : 'failed'} (${(c.results || []).map(x => E(x.cmd) + (x.passed ? ' ✓' : ' ✗')).join(', ')})</div>` : '<div class="mute" style="margin-top:6px">No checks in the plan.</div>'}
      <div class="h">Review</div><div class="md">${MD(r.notes || '(no notes)')}</div>
      <div class="row" style="margin-top:10px"><button class="btn" data-act="sub" data-sub="changes">See changes</button><button class="btn pri" data-act="finish" data-outcome="done" id="done">Mark done</button>
      <button class="btn" data-act="takeover">Take over (manual)</button><button class="btn bad" data-act="finish" data-outcome="failed">Mark failed</button></div></div>`;
  }

  function pushView(t) {
    const p = t.pushed;
    return `<div class="box" id="push"><div class="row"><b class="grow">Branch <span class="mono">${E(t.tree || '')}</span></b>
      ${p ? `<span class="chip t-ok">pushed ${E(short(p.sha, 10))}</span>` : ''}<button class="btn ${p ? '' : 'pri'}" data-act="push" id="push-btn" ${S.busy ? 'disabled' : ''}>${p ? 'Push again' : 'Push branch'}</button></div>
      <div class="mute" style="font-size:12px;margin-top:4px">Sends this card's branch to your repo${p && p.to ? ` (<span class="mono">${E(p.to)}</span>)` : ''}. Only Crowmark pushes; agents can't.</div></div>`;
  }

  // "Open manual sessions in my terminal": one switch, shown where sessions start.
  const termSwitch = () => `<label class="mute row" style="gap:5px;font-size:12.5px"><input type="checkbox" data-act="term-auto" id="term-auto" ${S.settings.open_sessions_in_terminal ? 'checked' : ''}> Open manual sessions in my terminal
    ${help('When a manual session starts (a manual build, Take over, Reopen), Crowmark opens your terminal app attached to it, as Open in terminal does. Off: the session stays in this pane until you open it.')}</label>`;
  function termCmdView() {
    const c = S.termCmd[S.sel]; if (!c) return '';
    return `<div class="box" id="term-cmd" style="margin-top:8px"><div class="mute">${E(c.why)}. Run this in a terminal instead:</div>
      <div class="pre mono" id="term-cmd-text">${E(c.command)}</div><div class="row" style="margin-top:6px"><button class="btn" data-act="copy-cmd" id="copy-cmd">Copy</button><span class="mute">Ctrl+] detaches; the session keeps running.</span></div></div>`;
  }
  function sessionView(t) {
    const sc = S.screen, live = t.status === 'building';
    const tm = live ? termFor(t) : null, inTerm = tm && !tm.failed;
    // Terminals attached besides this page's own.
    const others = sc && sc.alive ? (sc.attached || 0) - (inTerm && tm.ready ? 1 : 0) : 0;
    const attached = others > 0 ? `<span class="chip t-run" title="crowmark attach">${E(others)} terminal${others > 1 ? 's' : ''}</span>` : '';
    const head = `<div class="row"><b class="grow">Session ${live ? '(live)' : t.status === 'ended' ? '(exited)' : ''}</b>${attached}
      ${live ? `<button class="btn" data-act="open-term" id="open-term" ${S.busy ? 'disabled' : ''} title="Your terminal on this session (crowmark attach)">Open in terminal</button>` : ''}</div>
      ${live ? `<div class="row" style="margin:4px 0 6px">${termSwitch()}</div>${termCmdView()}` : ''}`;
    if (inTerm) {
      // The terminal itself isn't part of this HTML: termMount() puts it in the slot.
      return `<div class="box" id="session">${head}<div class="term-slot" id="term-slot"></div>
        <div class="row" style="margin-top:6px"><span class="mute grow" style="font-size:12px">Keys go to the session while the terminal has focus (click it); click outside it to leave.</span><button class="btn bad" data-act="cancel">Cancel</button></div></div>`;
    }
    return `<div class="box" id="session">${head}
      ${live ? `<div class="warn" id="term-fallback">The terminal couldn't connect (${E(tm.failed)}), so this is the text view: Send types your message and presses Enter. Arrow keys, Esc and Ctrl+C need the terminal. <button class="btn" data-act="term-retry" id="term-retry">Retry terminal</button></div>` : ''}
      <div class="pre screen" id="screen">${E(sc ? sc.text : 'loading…')}</div>
      ${live ? `<textarea class="ta" id="send" data-draft="send" placeholder="Type to the session; Send presses Enter">${E(draft('send'))}</textarea>
      <div class="row" style="margin-top:6px"><button class="btn pri" data-act="send" id="send-btn">Send</button><button class="btn bad" data-act="cancel">Cancel</button></div>`
      : `<div class="row" style="margin-top:6px"><button class="btn pri" data-act="finish" data-outcome="done" id="done">Mark done</button><button class="btn" data-act="reopen">Reopen session</button><button class="btn bad" data-act="finish" data-outcome="failed">Mark failed</button></div>`}</div>`;
  }

  // ── the session's terminal: xterm.js on the attach WebSocket ─────────
  // The same connection `crowmark attach` uses (your browser session, Origin
  // checked), so every key reaches the session as a terminal sends it. One
  // terminal for the live session on show. Its element lives outside the
  // re-rendered pane: each render puts the same element back in the Session
  // box's slot, so live updates never reset it; and while it has focus the
  // pane isn't re-rendered at all (see editing()). If it can't connect, the
  // Session box falls back to the text view.
  let T = null;
  const TERM_THEME = { background: '#16120d', foreground: '#efe7d6', cursor: '#d9b97a', cursorAccent: '#16120d', selectionBackground: '#4a3e2f' };
  const enc = new TextEncoder();
  function termFor(t) {
    if (T && (T.card !== t.id || T.pane !== t.pane)) termDrop();
    if (T) return T;
    if (!window.Terminal || !window.FitAddon) { T = { card: t.id, pane: t.pane, failed: 'the terminal didn\'t load' }; return T; }
    const el = document.createElement('div'); el.className = 'term'; el.id = 'term';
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
    T = { card: t.id, pane: t.pane, el, term, fit, ws: null, opened: false, ready: false, ended: '', failed: '' };
    return T;
  }
  function termDrop() {
    const t = T; T = null; if (!t) return;
    if (t.ws) { t.ws.onclose = null; try { t.ws.close(); } catch { /* gone */ } }
    if (t.ro) t.ro.disconnect();
    if (t.term) { try { t.term.dispose(); } catch { /* gone */ } }
    if (t.el) t.el.remove();
  }
  function termFail(t, why) {
    if (T !== t || t.failed) return;
    if (t.term && t.el.contains(document.activeElement)) t.term.blur();
    if (t.ws) { t.ws.onclose = null; try { t.ws.close(); } catch { /* gone */ } }
    if (t.ro) t.ro.disconnect();
    if (t.term) { try { t.term.dispose(); } catch { /* gone */ } }
    if (t.el) t.el.remove();
    Object.assign(t, { failed: why, term: null, el: null, ws: null });
    refresh(true);
  }
  function termFit() {
    const t = T; if (!t || !t.term || !t.el.isConnected || !t.el.offsetParent) return;
    const d = t.fit.proposeDimensions();
    if (d && d.cols > 0 && d.rows > 0 && (d.cols !== t.term.cols || d.rows !== t.term.rows)) t.term.resize(d.cols, d.rows);
  }
  // After each render of the right pane: the terminal into its slot (opened
  // and connected the first time); dropped once its session isn't the one shown.
  function termMount() {
    if (!T) return;
    const t = S.task;
    if (!(t && S.sel === T.card && t.pane === T.pane && t.status === 'building')) { termDrop(); return; }
    const slot = $('#term-slot'); if (!slot || T.failed) return;
    if (T.el.parentNode !== slot) slot.appendChild(T.el);
    if (!T.opened) {
      T.opened = true;
      T.term.open(T.el);
      termFit();
      T.ro = new ResizeObserver(() => termFit()); T.ro.observe(T.el);
      termConnect(T);
    }
  }
  function termConnect(t) {
    const url = `${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}/api/cm/tasks/${encodeURIComponent(t.card)}/attach?rows=${t.term.rows}&cols=${t.term.cols}`;
    let ws; try { ws = new WebSocket(url); } catch (e) { termFail(t, e.message); return; }
    ws.binaryType = 'arraybuffer'; t.ws = ws;
    const open = () => ws.readyState === WebSocket.OPEN && !t.ended && T === t;
    ws.onmessage = ev => {
      if (T !== t || !t.term) return;
      if (typeof ev.data !== 'string') { t.term.write(new Uint8Array(ev.data)); return; }
      let m; try { m = JSON.parse(ev.data); } catch { return; }
      if (m.type === 'hello') { t.ready = true; return; }
      if (m.type === 'ended' || m.type === 'closed') {
        t.ended = m.message || 'the session ended';
        t.term.options.disableStdin = true;
        t.term.write(`\r\n\x1b[2m[${t.ended.replace(/[\x00-\x1f]/g, '')}]\x1b[0m\r\n`);
        // Let go of the keyboard so the pane can show what happens next.
        if (t.el.contains(document.activeElement)) t.term.blur();
        refresh(true);
      }
    };
    ws.onclose = ev => {
      if (T !== t || t.ended) return;
      termFail(t, t.ready ? 'the connection was lost' : `the server didn't accept it${ev.code && ev.code !== 1006 ? `, code ${ev.code}` : ''}`);
    };
    t.term.onData(d => { if (open()) ws.send(enc.encode(d)); });
    t.term.onBinary(d => { if (open()) ws.send(Uint8Array.from(d, c => c.charCodeAt(0) & 255)); });
    t.term.onResize(({ rows, cols }) => { if (open()) ws.send(JSON.stringify({ resize: { rows, cols } })); });
  }
  const termText = () => {
    if (!T || !T.term) return '';
    const b = T.term.buffer.active, out = [];
    for (let i = 0; i < b.length; i++) out.push(b.getLine(i).translateToString(true));
    return out.join('\n');
  };

  function bubbles(r) {
    if (!r) return '<div class="mute">No transcript yet.</div>';
    let out = '', said = false;
    if (r.prompt) out += `<div class="bub you"><div class="who">you · prompt</div>${S.full ? `<div class="md">${MD(r.prompt)}</div>` : E(r.prompt.length > 500 ? r.prompt.slice(0, 500) + '…' : r.prompt)}</div>`;
    for (const l of r.lines) {
      if (l.type === 'assistant') {
        const parts = (l.message && l.message.content) || [];
        const text = parts.filter(p => p.type === 'text').map(p => p.text).join('\n').trim();
        const tools = parts.filter(p => p.type === 'tool_use');
        if (text) { said = true; out += `<div class="bub"><div class="md">${MD(text)}</div></div>`; }
        if (tools.length) out += `<div>${tools.map(x => `<span class="tool">${E(x.name)}</span>${S.full && x.input ? `<div class="pre">${E(JSON.stringify(x.input, null, 1).slice(0, 3000))}</div>` : ''}`).join('')}</div>`;
      } else if (l.type === 'user' && S.full) {
        const parts = (l.message && l.message.content) || [];
        for (const p of parts) if (p.type === 'tool_result') out += `<div class="pre">${E(JSON.stringify(p.content).slice(0, 2000))}</div>`;
      } else if (l.type === 'result') {
        out += `<div class="bub sys">■ ${E(l.subtype || 'done')}${l.num_turns != null ? ` · ${E(l.num_turns)} turns` : ''}${l.total_cost_usd != null ? ` · $${(+l.total_cost_usd).toFixed(2)}` : ''}</div>`;
        if (l.result && (S.full || !said)) out += `<div class="bub"><div class="md">${MD(l.result)}</div></div>`;
      } else if (S.full && l.type !== 'user') {
        out += `<div class="pre">${E((l.type === 'crowmark.raw' ? l.text : JSON.stringify(l)).slice(0, 3000))}</div>`;
      }
    }
    return out;
  }
  function liveChat(t) { const r = S.runs[S.runSel]; return S.runSel ? `<div class="h">Live · <span class="mono">${E(S.runSel)}</span></div><div id="chat" style="max-height:46vh;overflow:auto">${bubbles(r)}</div>` : ''; }
  function chatView(t) {
    const runs = t.runs || []; if (!runs.length) return '<div class="mute">No runs yet.</div>';
    const opts = runs.map(x => `<option value="${A(x)}" ${x === S.runSel ? 'selected' : ''}>${E(x)}</option>`).join('');
    return `<div class="row"><select class="sel grow" id="run-sel" data-act="run" aria-label="Run">${opts}</select>
      <label class="mute"><input type="checkbox" id="follow" data-act="follow" ${S.follow ? 'checked' : ''}> follow latest</label>
      <label class="mute"><input type="checkbox" id="full" data-act="full" ${S.full ? 'checked' : ''}> full view</label></div>
      <div id="chat" style="margin-top:8px">${bubbles(S.runs[S.runSel])}</div>`;
  }

  function changesView(t) {
    const d = S.diff;
    if (!d) return '<div class="mute">Loading changes…</div>';
    if (d.error) return `<div class="box">${E(d.error)}</div>`;
    const lines = (d.diff || '').split('\n').map(l => {
      const c = l.startsWith('diff --git') ? 'f' : l.startsWith('@@') ? 'h2' : l.startsWith('+') && !l.startsWith('+++') ? 'a' : l.startsWith('-') && !l.startsWith('---') ? 'd' : '';
      return `<div class="${c}">${E(l) || ' '}</div>`;
    }).join('');
    return `${secretsWarn(d.secrets)}<div class="row"><b class="grow">${E(d.files.length)} file(s) changed</b><span class="mono mute">${E(short(d.base, 10))}..${E(d.branch)}</span><button class="btn" data-act="diff-reload">Refresh</button></div>
      <div class="pre" style="max-height:140px">${E(d.files.join('\n')) || 'none'}</div>
      ${d.truncated ? '<div class="mute">Showing the first 400 KB.</div>' : ''}<div class="diff" id="diff">${lines}</div>`;
  }

  function logView() {
    if (!S.feed.length) return '<div class="mute">Nothing logged yet.</div>';
    return S.feed.map(e => `<div class="mono" style="padding:3px 0;border-bottom:1px solid var(--line)"><span class="faint">${E(e.at.slice(11, 19))}</span> <b>${E(e.kind)}</b> <span class="mute">${E(e.actor)}</span>
      ${e.data && (e.data.reason || e.data.text || e.data.error || e.data.summary) ? `<div class="mute" style="white-space:pre-wrap">${E(String(e.data.reason || e.data.text || e.data.error || e.data.summary).slice(0, 600))}</div>` : ''}</div>`).join('');
  }

  function masterView() {
    const m = S.master;
    const items = (m.history || []).map(h => {
      if (h.kind === 'master.asked') return `<div class="bub you"><div class="who">you</div>${E(h.data.text)}</div>`;
      const d = h.data;
      const acts = (d.actions || []).map(a => `<span class="chip ${a.allowed ? 't-run' : 't-faint'}" title="${A(a.why || (a.action && a.action.why) || '')}">${E(a.action && a.action.do)}${a.action && a.action.task ? ' ' + E(a.action.task) : ''}${a.allowed ? '' : ' · refused'}</span>`).join(' ');
      return `<div class="bub"><div class="who">master · ${E(d.trigger === 'watch' ? 'routine check' : 'reply')} · ${E(h.at.slice(11, 16))}</div>${d.error ? `<span class="t-bad">${E(d.error)}</span>` : `<div class="md">${MD(d.summary || '')}</div>`}${acts ? `<div style="margin-top:4px">${acts}</div>` : ''}</div>`;
    }).join('');
    return `<div class="mute" style="font-size:12.5px">Watches running cards${m.watch_minutes ? ` every ${E(m.watch_minutes)} min` : ' when you ask'} with <span class="mono">${E(m.model)}</span>. It can pause dispatch or stop a stuck run; it can't approve, answer, type into sessions or push.</div>
      <div id="master-chat" style="margin:10px 0">${items || '<div class="mute">No messages yet.</div>'}</div>
      <textarea class="ta" id="ask" data-draft="ask" placeholder="Ask about what's running, e.g. “is anything stuck?”">${E(S.draft['|ask'] || '')}</textarea>
      <div class="row" style="margin-top:6px"><button class="btn pri" data-act="ask" id="ask-btn" ${S.busy ? 'disabled' : ''}>${S.busy === 'ask' ? 'Asking…' : 'Ask'}</button></div>`;
  }

  // ── add project ───────────────────────────────────────────────────────
  function addDialog() {
    const a = S.adding; const d = $('#add'); if (!d) return;
    const wsOpts = S.ws.map(w => `<option value="${A(w.id)}">${E(w.id)}</option>`).join('');
    d.innerHTML = `<h2>Add project</h2>
      <div class="seg" role="tablist">${[['new', 'New repo'], ['into', 'Repo into a workspace'], ['import', 'Import from slot']].map(([k, l]) => `<button class="${a.kind === k ? 'on' : ''}" data-act="add-kind" data-kind="${k}" ${k === 'into' && !S.ws.length ? 'disabled' : ''}>${l}</button>`).join('')}</div>
      ${a.kind === 'import' ? `<p class="mute">A folder you use with the slot tool (it has a <span class="mono">sandbox.toml</span>). Crowmark only reads it: it makes its own project in <span class="mono">${E(S.projectsDir)}/&lt;name&gt;</span> with the same repos, secrets and hooks, and its own sandbox. The slot folder, its clones and sandboxes stay as they are.</p>
        <label class="f" for="ap-import">Slot folder or its sandbox.toml (full path)</label><input class="in" style="width:100%" id="ap-import" placeholder="/home/you/my-slot">`
      : `<label class="f" for="ap-repo">Git repo (full path on this machine)</label><input class="in" style="width:100%" id="ap-repo" placeholder="/home/you/code/my-app">
        <label class="f" for="ap-name">Name (optional)</label><input class="in" style="width:100%" id="ap-name" placeholder="my-app">
        ${a.kind === 'into' ? `<label class="f" for="ap-ws">Workspace (cloned into each of its crows)</label><select class="sel" id="ap-ws">${wsOpts}</select>`
        : `<label class="f" for="ap-mem">Sandbox memory</label><select class="sel" id="ap-mem">${['4g', '6g', '8g', '12g', '16g'].map(m => `<option>${m}</option>`).join('')}</select>
        <p class="mute" style="font-size:12.5px">Creates <span class="mono">${E(S.projectsDir)}/&lt;name&gt;</span>, clones the repo there and starts a sandbox. Cards get their own worktrees and branches in it.</p>`}`}
      ${a.log ? `<div class="pre">${E(a.log.join('\n'))}</div>` : ''}
      ${a.skipped && a.skipped.length ? `<div class="warn" id="add-skipped"><b>Skipped ${a.skipped.length} project(s) that can't be cloned</b> (not in the new workspace):
        <ul style="margin:4px 0 0;padding-left:18px">${a.skipped.map(p => `<li><b>${E(p.name)}</b>: ${E(p.reason)}<br><span class="mute">To add it: ${E(p.fix)}</span></li>`).join('')}</ul></div>` : ''}
      ${a.warnings && a.warnings.length ? `<div class="warn" id="add-warnings">${a.warnings.map(w => E(w)).join('<br>')}</div>` : ''}
      ${a.error ? `<div class="warn" style="white-space:pre-wrap">${E(a.error)}</div>` : ''}
      <div class="row" style="margin-top:12px"><span class="grow"></span><button class="btn ghost" data-act="add-close">Close</button><button class="btn pri" data-act="add-go" id="add-go" ${S.busy ? 'disabled' : ''}>${S.busy === 'add' ? 'Adding… (a sandbox can take a minute)' : 'Add'}</button></div>`;
  }

  // ── actions ───────────────────────────────────────────────────────────
  async function act(name, fn, okMsg) {
    if (S.busy) return; S.busy = name;
    // Don't re-render here: fn reads the form, and a re-render would reset it.
    document.querySelectorAll('button[data-act]').forEach(b => { b.disabled = true; });
    try { const r = await fn(); if (okMsg) toast(typeof okMsg === 'function' ? okMsg(r) : okMsg); await refresh(true); return r; }
    catch (e) { toast(e.message); throw e; }
    finally { S.busy = ''; render(); if (S.adding) addDialog(); }
  }
  const id = () => encodeURIComponent(S.sel);
  const num = sel => +(($(sel) || {}).value || 0);
  // Empty field → null (no limit).
  const opt = sel => { const v = (($(sel) || {}).value || '').trim(); return v === '' ? null : +v; };

  async function select(cid) {
    if (S.sel !== cid) { S.sel = cid; S.task = null; S.diff = null; S.screen = null; S.runSel = null; S.follow = true; S.sub = 'overview'; S.feed = []; }
    S.tab = 'card'; render();
    await refreshTask(); render();
  }

  const handlers = {
    project: el => { S.pid = el.value; localStorage.setItem('cm-project', S.pid); S.sel = null; loadCards().then(render); },
    cap: el => act('cap', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/mode_cap`, { mode_cap: el.value }), 'Mode cap saved').catch(() => {}),
    pull: el => act('pull', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/pull`), r => r.results.map(x => `${x.project}: ${x.message}`).join(' · ')).catch(() => {}),
    stop: el => { if (confirm('Stop this workspace\'s sandboxes? Sessions you opened in them stop too. Its cards wait until you start it again.')) act('stop', () => call('POST', `/api/cm/workspaces/${encodeURIComponent(el.dataset.ws)}/stop`), 'Sandboxes stopped').catch(() => {}); },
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
        .catch(e => { S.adding.error = e.message; addDialog(); });
    },
    tab: el => { S.tab = el.dataset.tab; if (S.tab === 'master') loadMaster().then(renderRight); renderRight(); },
    sub: el => { S.sub = el.dataset.sub; renderRight(); refreshTask().then(renderRight); },
    select: el => select(el.dataset.id),
    close: () => { S.sel = null; S.task = null; render(); },
    'nc-open': el => { S.newcard = el.dataset.col; renderLeft(); const t = $('#nc-title'); if (t) t.focus(); },
    'nc-cancel': () => { S.newcard = null; renderLeft(); },
    'nc-save': el => {
      const title = $('#nc-title').value.trim(); if (!title) { toast('Give the card a title'); return; }
      const body = { title, body: $('#nc-body').value, project_id: S.pid, column: el.dataset.col, plan_model: $('#nc-model').value || null };
      act('nc', () => call('POST', '/api/tasks', body)).then(c => { S.newcard = null; delete S.draft['new|title']; delete S.draft['new|body']; select(c.id); }).catch(() => {});
    },
    'ce-save': () => act('ce', () => call('PUT', '/api/tasks/' + id(), { title: $('#ce-title').value, body: $('#ce-body').value, plan_model: $('#ce-model').value || null }), 'Saved').then(clearDrafts('ce-title', 'ce-body', 'ce-model')).catch(() => {}),
    'ce-delete': () => { if (confirm('Delete this card?')) act('del', () => call('DELETE', '/api/tasks/' + id()), 'Deleted').then(() => { S.sel = null; render(); }).catch(() => {}); },
    move: el => act('move', () => call('PUT', '/api/tasks/' + id(), { column: el.dataset.col }), 'Moved to To do: planning starts when there\'s room').catch(() => {}),
    approve: () => {
      const b = S.task.proposal.binding, models = { ...b.models };
      STEPS.forEach(s => { const el = $('#m-' + s.k); if (el) models[s.k] = el.value; });
      const body = { plan_hash: b.plan_hash, base_sha: b.base_sha, criteria_hash: b.criteria_hash, mode: $('#mode').value, models,
        budget: { turns: opt('#b-turns'), minutes: opt('#b-min'), dollars: opt('#b-usd') } };
      act('approve', () => call('POST', `/api/cm/tasks/${id()}/approve`, body), 'Approved').then(clearDrafts(...APPROVAL)).catch(() => {});
    },
    reject: () => act('reject', () => call('POST', `/api/cm/tasks/${id()}/reject`, { feedback: $('#feedback').value }), 'Sent back to the planner').then(clearDrafts('feedback', ...APPROVAL)).catch(() => {}),
    retry: () => act('retry', () => call('POST', `/api/cm/tasks/${id()}/retry`), 'Queued again').catch(() => {}),
    cancel: () => { if (confirm('Cancel this card? Its run stops and the card goes back to Backlog.')) act('cancel', () => call('POST', `/api/cm/tasks/${id()}/cancel`, {}), 'Cancelled').catch(() => {}); },
    answer: () => {
      const add = { turns: num('#add-turns'), minutes: num('#add-min'), dollars: num('#add-usd') };
      const body = { text: $('#answer').value, ...(add.turns || add.minutes || add.dollars ? { add_budget: add } : {}) };
      act('answer', () => call('POST', `/api/cm/tasks/${id()}/answer`, body), 'Answered: it carries on').then(clearDrafts('answer', 'add-turns', 'add-min', 'add-usd')).catch(() => {});
    },
    takeover: () => act('takeover', () => call('POST', `/api/cm/tasks/${id()}/takeover`), r => r.pending ? 'You take over when the current run finishes' : 'Session opened').catch(() => {}),
    finish: el => act('finish', () => call('POST', `/api/cm/tasks/${id()}/finish`, { outcome: el.dataset.outcome }), el.dataset.outcome === 'done' ? 'Done' : 'Marked failed').catch(() => {}),
    reopen: () => act('reopen', () => call('POST', `/api/cm/tasks/${id()}/reopen`), 'Session reopened').catch(() => {}),
    'open-term': () => {
      const card = S.sel;
      act('term', () => call('POST', `/api/cm/tasks/${id()}/terminal`), r => r.opened ? `Opening ${r.terminal}` : 'Paste the command in a terminal')
        .then(r => { if (r.opened) delete S.termCmd[card]; else S.termCmd[card] = r; renderRight(); }).catch(() => {});
    },
    'term-auto': el => act('settings', () => call('POST', '/api/cm/settings', { open_sessions_in_terminal: el.checked }),
      r => r.open_sessions_in_terminal ? 'Manual sessions open in your terminal' : 'Manual sessions stay in the browser').catch(() => {}),
    'copy-cmd': () => {
      const c = S.termCmd[S.sel]; if (!c) return;
      const done = () => toast('Copied');
      const fallback = () => { const r = document.createRange(); r.selectNodeContents($('#term-cmd-text')); const s = getSelection(); s.removeAllRanges(); s.addRange(r); try { document.execCommand('copy'); done(); } catch { toast('Select the command and copy it'); } };
      if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(c.command).then(done, fallback); else fallback();
    },
    'term-retry': () => { termDrop(); renderRight(); },
    send: () => act('send', () => call('POST', `/api/cm/tasks/${id()}/send`, { text: $('#send').value }), 'Sent').then(clearDrafts('send')).catch(() => {}),
    push: () => act('push', () => call('POST', `/api/cm/tasks/${id()}/push`, {}), r => `Pushed ${r.branch}`).catch(e => {
      if (e.info && e.info.secrets && confirm(`${e.message}\n\n${e.info.secrets.map(f => `${f.kind} in ${f.file}:${f.line}`).join('\n')}\n\nPush anyway?`)) {
        act('push', () => call('POST', `/api/cm/tasks/${id()}/push`, { allow_secrets: true }), r => `Pushed ${r.branch}`).catch(() => {});
      }
    }),
    'diff-reload': () => { S.diff = null; renderRight(); refreshTask().then(renderRight); },
    run: el => { S.runSel = el.value; S.follow = false; loadRun(S.runSel).then(renderRight); },
    follow: el => { S.follow = el.checked; refreshTask().then(renderRight); },
    full: el => { S.full = el.checked; renderRight(); },
    est: () => estimate(),
    mode: el => { setDraft('mode', el.value); const n = $('#auto-note'); if (n) n.hidden = el.value !== 'auto'; },
    ask: () => {
      const q = $('#ask').value.trim(); if (!q) return;
      act('ask', () => call('POST', '/api/cm/master', { question: q })).then(() => { delete S.draft['|ask']; return loadMaster(); }).then(renderRight).catch(() => loadMaster().then(renderRight));
    },
  };

  document.addEventListener('click', e => {
    const el = e.target.closest('[data-act]'); if (!el || el.tagName === 'SELECT' || (el.tagName === 'INPUT' && el.type !== 'button')) {
      const card = e.target.closest('[data-card]'); if (card) select(card.dataset.card); return;
    }
    const h = handlers[el.dataset.act]; if (h) { e.preventDefault(); h(el); }
  });
  document.addEventListener('change', e => { const el = e.target.closest('[data-act]'); if (el && (el.tagName === 'SELECT' || el.type === 'checkbox')) { const h = handlers[el.dataset.act]; if (h) h(el); } });
  document.addEventListener('input', e => {
    const el = e.target;
    if (el.dataset && el.dataset.draft) { if (el.dataset.draft === 'ask') S.draft['|ask'] = el.value; else setDraft(el.dataset.draft, el.value); }
    if (el.id === 'nc-title') S.draft['new|title'] = el.value;
    if (el.id === 'nc-body') S.draft['new|body'] = el.value;
  });
  document.addEventListener('focusout', () => setTimeout(() => { if (dirty.left) renderLeft(); if (dirty.right) renderRight(); }, 0));
  // Drag cards between columns.
  document.addEventListener('dragstart', e => { const c = e.target.closest('[data-card]'); if (c) { S.dragging = true; e.dataTransfer.setData('text/plain', c.dataset.card); } });
  // The drag is over (dropped or abandoned): catch up on what changed meanwhile.
  document.addEventListener('dragend', () => { S.dragging = false; if (dirty.left) renderLeft(); });
  document.addEventListener('dragover', e => { const col = e.target.closest('.col'); if (col) { e.preventDefault(); col.classList.add('drop'); } });
  document.addEventListener('dragleave', e => { const col = e.target.closest('.col'); if (col) col.classList.remove('drop'); });
  document.addEventListener('drop', e => {
    const col = e.target.closest('.col'); if (!col) return; e.preventDefault(); col.classList.remove('drop');
    const cid = e.dataTransfer.getData('text/plain'); const c = S.cards.find(x => x.id === cid);
    if (c && c.column !== col.dataset.col) call('PUT', '/api/tasks/' + encodeURIComponent(cid), { column: col.dataset.col }).then(() => refresh(true)).catch(err => toast(err.message));
  });
  window.CM = { select, refresh: () => refresh(true), state: S, termText, term: () => T };

  // ── refresh: live events, plus a slow poll as a safety net ───────────
  async function refreshTask() {
    if (!S.sel) return;
    await loadTask();
    const t = S.task;
    if (t && S.runSel && (S.sub === 'chat' || ['planning', 'building'].includes(t.status))) await loadRun(S.runSel);
    if (t && S.sub === 'changes') { try { S.diff = await call('GET', `/api/cm/tasks/${id()}/diff`); } catch (e) { S.diff = { error: e.message }; } }
    if (t && S.sub === 'log') await loadFeed();
    if (t && t.pane && ['building', 'ended'].includes(t.status) && S.sub === 'overview') {
      try { S.screen = await call('GET', `/api/cm/tasks/${id()}/screen?lines=300`); } catch { S.screen = null; }
    }
  }
  let pending = null, inflight = false;
  async function refresh(now) {
    if (!now) { clearTimeout(pending); pending = setTimeout(() => refresh(true), 150); return; }
    if (inflight) { pending = setTimeout(() => refresh(true), 200); return; }
    inflight = true;
    try { await loadAll(); await refreshTask(); if (S.tab === 'master') await loadMaster(); render(); }
    catch (e) { toast(e.message); }
    finally { inflight = false; }
  }
  function live() {
    const es = new EventSource('/api/cm/stream');
    es.onmessage = ev => {
      let m; try { m = JSON.parse(ev.data); } catch { return; }
      if (m.kind === 'run') {
        if (S.task && m.task === S.sel && m.run_id === S.runSel) loadRun(S.runSel).then(renderRight);
        else if (m.task === S.sel) refresh();
        return;
      }
      refresh();
    };
  }
  // A live session's screen isn't an event: look at it every second while it's shown.
  setInterval(() => {
    const t = S.task;
    if (document.hidden || !t || !t.pane || t.status !== 'building' || S.tab !== 'card' || S.sub !== 'overview') return;
    if (T && !T.failed && T.card === t.id) return; // the terminal shows it as it happens
    call('GET', `/api/cm/tasks/${id()}/screen?lines=300`).then(sc => { S.screen = sc; const el = $('#screen'); if (el) { el.textContent = sc.text; el.scrollTop = el.scrollHeight; } }).catch(() => {});
  }, 1000);
  setInterval(() => { if (!document.hidden) refresh(); }, 15000);

  refresh(true).then(live);
})();
