import { $, $$, K, MOCK, activeProject, allProjects, api, applyAccent, basename, byName, desk, emptyEl, enc, h, icon, inboxHref, inProject, isAssistantSession, isEditing, ls, names, normPath, projectList, render, route, sessionById, sessionProject, setSig, sigOf, store, taskById, toMs, ui } from './core.js';
import { assistantConversation, sv, talkToAssistant } from './session.js';
import { itemPage } from './item.js';
import { ap, projectPage, requestProjectTab, selectProjectTab, workflowRunPage } from './views.js';
import { openAddMemory, openMemoryItem, openNewWork, openTask, missionRows, reviewedRunLink } from './work.js';
import { resetStepInspector } from './workflows.js';

// The rail destinations; the palette and the router share them. Settings and Glossary come last.
export const destinations = Object.freeze([
  { id: 'home', label: 'Home', href: '#/' },
  { id: 'assistant', label: 'Assistant', href: '#/assistant' },
  { id: 'missions', label: 'Missions', href: '#/missions' },
  { id: 'inbox', label: 'Inbox', href: '#/inbox' },
  { id: 'agents', label: 'Agents', href: '#/agents' },
  { id: 'workflows', label: 'Workflows', href: '#/workflows' },
  { id: 'projects', label: 'Projects', href: '#/projects' },
  { id: 'connections', label: 'Connections', href: '#/connections' },
  { id: 'addons', label: 'Add-ons', href: '#/addons' },
  { id: 'settings', label: 'Settings', href: '#/settings' },
  { id: 'glossary', label: 'Glossary', href: '#/glossary' },
]);

export default destinations;

const RAIL_ICONS = { home: 'sparkle', assistant: 'message', inbox: 'inbox', missions: 'board', workflows: 'flow', agents: 'team', connections: 'branch', projects: 'folder', addons: 'plug', settings: 'gear', glossary: 'book' };
const WORKSPACE_DESTINATIONS = new Set(['home', 'assistant', 'missions', 'inbox', 'agents', 'workflows']);

const labelOf = (d) => d.id === 'home' || d.id === 'assistant' ? names()[d.id] : d.label;

// The destination a route belongs to, so the rail always shows where you are.
export function railTarget() {
  if (route.view === 'session') return assistantConversation(route.id) ? 'assistant' : 'missions';
  if (route.view === 'workflow-run') return $('#view-workflow-run').classList.contains('is-reviewed') ? 'missions' : 'workflows';
  return {
    home: 'home', assistant: 'assistant', inbox: 'inbox', missions: 'missions', settings: 'settings',
    agents: 'agents', agent: 'agents', item: 'missions', connections: 'connections', projects: 'projects', project: 'projects', addons: 'addons',
    workflows: 'workflows', glossary: 'glossary',
  }[route.view] || null;
}

export function setupRail() {
  const nav = $('#rail');
  for (const d of destinations) {
    $(WORKSPACE_DESTINATIONS.has(d.id) ? '#rail-workspace' : '#rail-tools').append(
      h('a', { href: d.href, class: 'rail-link', 'data-nav': d.id, id: `rail-${d.id}` },
        icon(RAIL_ICONS[d.id]), h('span', { class: 'rail-label' }, labelOf(d)),
        d.id === 'inbox' ? h('span', { class: 'rail-badge', id: 'rail-badge', hidden: true }) : null));
  }
  nav.addEventListener('keydown', (e) => {
    if (e.key === 'Tab' && document.body.classList.contains('nav-open')) {
      const stops = $$('a, button', nav).filter((el) => el.tabIndex >= 0 && !el.disabled);
      const edge = e.shiftKey ? stops[0] : stops.at(-1);
      if (edge === document.activeElement) {
        e.preventDefault();
        (e.shiftKey ? stops.at(-1) : stops[0])?.focus();
      }
    }
    const links = $$('.rail-link', nav);
    const at = links.indexOf(document.activeElement);
    if (at < 0 || e.altKey || e.ctrlKey || e.metaKey) return;
    const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key];
    let to = null;
    if (step) to = (at + step + links.length) % links.length;
    else if (e.key === 'Home') to = 0;
    else if (e.key === 'End') to = links.length - 1;
    if (to == null) return;
    e.preventDefault();
    links[to].focus();
  });
  const trigger = $('#btn-menu');
  trigger.addEventListener('click', () => {
    if (!drawer.matches) return;
    document.body.classList.add('nav-open');
    trigger.setAttribute('aria-expanded', 'true');
    $('#nav-scrim').hidden = false;
    $('.skip').inert = $('.topbar').inert = $('#main').inert = true;
    $('#rail-close').focus();
  });
  $('#rail-close').addEventListener('click', () => closeRail());
  $('#nav-scrim').addEventListener('click', () => closeRail());
  nav.addEventListener('click', (e) => {
    if (!e.defaultPrevented && e.target.closest('a, #btn-new')) closeRail();
  }, true);
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && document.body.classList.contains('nav-open')) { e.preventDefault(); closeRail(); }
  });
  drawer.addEventListener('change', () => {
    if (!drawer.matches) closeRail(false);
    else if (nav.contains(document.activeElement)) trigger.focus();
  });
}

const drawer = matchMedia('(max-width: 1040px)');

export function closeRail(restoreFocus = true) {
  if (!document.body.classList.contains('nav-open')) return;
  document.body.classList.remove('nav-open');
  const trigger = $('#btn-menu');
  trigger.setAttribute('aria-expanded', 'false');
  $('#nav-scrim').hidden = true;
  $('.skip').inert = $('.topbar').inert = $('#main').inert = false;
  if (restoreFocus) trigger.focus({ preventScroll: true });
}

function renderRecentMissions() {
  const box = $('#rail-recent');
  const recent = missionRows(desk().tasks).filter((t) => inProject(t.workspace, activeProject()))
    .sort((a, b) => (toMs(b.updated_at || b.created_at) || 0) - (toMs(a.updated_at || a.created_at) || 0))
    .slice(0, 4);
  if (!setSig(box, sigOf(recent.map((t) => [t.id, t.run_id, t.title, t.status]), route.view, route.id))) return;
  box.replaceChildren(...(recent.length ? recent.map((t) => {
    const label = t.title || t.code || 'Untitled mission';
    const children = [h('span', { class: 'rail-mission-dot', 'data-status': t.status }), h('span', null, label)];
    return t.run_id ? h('a', { href: reviewedRunLink(t), class: 'rail-recent-item', title: label,
      'aria-current': route.view === 'workflow-run' && route.id === t.run_id ? 'page' : null }, children)
      : h('button', { type: 'button', class: 'rail-recent-item', title: label, onclick: () => { closeRail(); openTask(t.id); } }, children);
  }) : [h('p', null, activeProject() ? 'No recent missions in this project.' : 'Your first mission will appear here.')]));
}

export function renderNav() {
  const on = railTarget();
  const links = $$('#rail .rail-link');
  for (const a of links) {
    const current = a.dataset.nav === on;
    if (current) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
  }
  const destination = destinations.find((d) => d.id === on);
  $('#top-page').textContent = route.view === 'session' && on !== 'assistant' ? 'Conversation'
    : route.view === 'workflow-run' ? on === 'missions' ? 'Mission' : 'Workflow run'
    : destination ? labelOf(destination) : names().home;
  const needs = (desk().needs_you || []).length;
  const inboxLabel = needs ? `Inbox, ${needs} need you` : 'Inbox';
  for (const [badge, link] of [['#rail-badge', '#rail-inbox'], ['#top-inbox-count', '#top-inbox']]) {
    $(badge).hidden = !needs;
    $(badge).textContent = needs > 99 ? '99+' : needs ? String(needs) : '';
    $(link).setAttribute('aria-label', inboxLabel);
  }
  renderRecentMissions();
}

export function renderCounts() {
  const box = $('#counts');
  if (!store.desk) { box.replaceChildren(); return; }
  const d = desk();
  const needs = (d.needs_you || []).length;
  const running = (d.sessions || []).filter((s) => s.state === 'running').length;
  const tasks = missionRows(d.tasks).filter((t) => t.run_id
    ? !['completed', 'cancelled'].includes(t.status) : ['open', 'active', 'blocked'].includes(t.status)).length;
  if (!setSig(box, sigOf(needs, running, tasks))) return;
  box.replaceChildren(
    h('a', { class: `count count-needs${needs ? ' has' : ''}`, href: '#/inbox', title: 'Your Inbox: what needs you' },
      h('span', { class: 'dot' }), h('span', { class: 'num' }, needs), ' in Inbox'),
    h('a', { class: `count count-run${running ? ' has' : ''}`, href: '#/missions', title: 'Agents working right now' },
      h('span', { class: 'dot' }), h('span', { class: 'num' }, running), ' working'),
    h('a', { class: 'count', href: '#/missions', title: 'Missions not done yet: ready, waiting, active or blocked' },
      h('span', { class: 'num' }, tasks), tasks === 1 ? ' open mission' : ' open missions'),
  );
}

// One place for the tab title, so the Inbox count and the page name never fight.
export function updateTitle() {
  const needs = (desk().needs_you || []).length;
  let page = '';
  if (route.view === 'assistant') page = names().assistant;
  else if (route.view === 'session') page = sv.title;
  else if (route.view === 'agent') page = ap.title;
  else if (route.view === 'item') page = itemPage.detail?.task?.title || 'Item';
  else if (route.view === 'project') page = projectPage.title || 'Project';
  else if (route.view === 'workflow-run') {
    const loaded = workflowRunPage.run?.id === route.id ? workflowRunPage.run.run_number : undefined;
    const number = Number.isInteger(loaded) ? loaded : (desk().workflow_runs || []).find((r) => r.id === route.id)?.run_number;
    page = Number.isInteger(number) ? `Run ${number}` : 'Workflow run';
  }
  else if (route.view !== 'home') page = destinations.filter((d) => d.id === railTarget()).map(labelOf)[0] || '';
  const title = `${needs ? `(${needs}) ` : ''}${page ? `${page} · ` : ''}${names().product}`;
  if (document.title !== title) document.title = title;
}

// Personal names and the accent are data: they only ever reach the page as text or a CSS value we validate.
export function renderIdentity() {
  const { product, home, assistant, operator } = names();
  const accent = desk().settings?.accent;
  if (!setSig($('.brand'), sigOf(product, home, assistant, operator, accent))) return;
  applyAccent(accent);
  $('.brand-name').textContent = product;
  for (const el of $$('[data-product]')) el.textContent = product;
  $('.brand').setAttribute('aria-label', `${product}, ${home}`);
  const railHome = $('#rail-home .rail-label');
  if (railHome) railHome.textContent = home;
  $('#rail-assistant .rail-label').textContent = assistant;
  const name = operator === 'the operator' ? 'Operator' : operator;
  $('#operator-name').textContent = name;
  const initials = name.split(/\s+/).slice(0, 2).map((word) => Array.from(word)[0]?.toUpperCase()).join('');
  $('#operator-initials').textContent = initials;
  $('#top-avatar').textContent = initials;
  $('#home-byline').textContent = assistant === 'Assistant' ? `${product} assistant` : assistant;
  $('#handoff-assistant').textContent = assistant;
  for (const el of $$('.back-home')) el.textContent = home;
  $('#home-talk > span:last-child').textContent = `Talk to ${assistant}`;
  $('.ask-title').textContent = assistant;
  $('#sec-ask').setAttribute('aria-label', `Ask ${assistant}`);
  $('label[for=ask-input]').textContent = `Ask ${assistant}`;
  $('#ask-input').placeholder = `Ask ${assistant}: set up an agent, give a mission, check on things…`;
}

// The Glossary page lists each term the product uses and what it means.
export async function renderGlossary() {
  const box = $('#glossary-list');
  if (box.dataset.loaded || box.dataset.loading) return;
  box.dataset.loading = '1';
  try {
    const data = await api('GET', '/api/glossary');
    const entries = Array.isArray(data) ? data : data?.entries;
    if (!Array.isArray(entries) || !entries.every((e) => typeof e?.term === 'string' && typeof e.meaning === 'string')) throw new Error('Invalid glossary response');
    box.dataset.loaded = '1';
    box.replaceChildren(...entries.map((e) => h('div', { class: 'panel' }, h('h2', null, e.term), h('p', null, e.meaning),
      e.avoid ? h('p', { class: 'hint' }, `Avoid: ${e.avoid}`) : null)));
  } catch {
    box.replaceChildren(emptyEl('alert', 'The glossary can’t load right now.', 'Try again in a moment.'));
  } finally { delete box.dataset.loading; }
}

export function renderConn() {
  const el = $('#conn');
  // Connection is only news when it is lost: a working connection shows nothing at all.
  let state = 'connecting';
  let text = '';
  if (MOCK) { state = 'mock'; text = 'Showing sample data'; }
  else if (store.status === 'live') state = 'live';
  else if (store.status === 'offline') { state = 'offline'; text = 'You’re offline. Reconnecting…'; }
  el.title = text ? store.error || text : '';
  if (!setSig(el, sigOf(state, text))) return;
  el.className = `conn-banner ${state}`;
  el.dataset.state = state;
  el.hidden = !text;
  el.replaceChildren(...(text ? [h('span', { class: 'conn-text' }, text)] : []));
}

export function renderDatalist() {
  const list = projectList();
  const dl = $('#ws-options');
  if (!setSig(dl, sigOf(list))) return;
  dl.replaceChildren(...list.map((w) => h('option', { value: w.path, label: w.name || basename(w.path) })));
}

export function renderLoadError(err) {
  const box = { home: '#home-error', assistant: '#assistant-error', inbox: '#needs-list' }[route.view];
  if (box) $(box).replaceChildren(emptyEl('alert', 'Can’t reach Krino.', `${err.message} Retrying…`));
}

// ---------- project scope ----------

export function setProject(path) {
  ui.inboxScope = '';
  ui.project = path || '';
  if (ui.project) ls.set(K.project, ui.project); else ls.del(K.project);
  resetStepInspector();
  render();
}

// A route that names a project (the project page, or an item or conversation inside one) puts the global scope on that
// project once per visit, so the selector, recent missions and Inbox never show another project's work.
// Picking another scope afterwards stays the person's choice until they leave and come back.
// A private (Krino-managed) project is never remembered: its scope lasts for the visit and is undone on leaving.
let scopedRoute = '';
let visitScope = null;
export function reconcileRouteScope() {
  if (!['project', 'item', 'session'].includes(route.view) || (route.view === 'session' && isAssistantSession(route.id))) {
    scopedRoute = '';
    if (visitScope && normPath(ui.project) === normPath(visitScope.path)) ui.project = visitScope.before;
    visitScope = null;
    return;
  }
  const key = `${route.view}:${route.id}`;
  if (scopedRoute === key) return;
  const path = route.view === 'project'
    ? allProjects().find((w) => String(w.id) === String(route.id))?.path
    : route.view === 'session' ? sessionProject(sessionById(route.id))
    : (itemPage.detail?.task || taskById(route.id))?.workspace;
  const project = path && allProjects().find((w) => normPath(w.path) === normPath(path));
  if (!project) return;
  scopedRoute = key;
  if (normPath(ui.project) === normPath(path)) return;
  if (project.managed) { visitScope = visitScope || { path, before: ui.project }; visitScope.path = path; ui.project = path; return; }
  visitScope = null;
  ui.project = path;
  ls.set(K.project, path);
}

// The Inbox scope. A route that names a project carries it; an unknown or removed id is all projects.
// A bare Inbox keeps the chosen filter for this visit.
export const inboxProject = () => {
  if (route.view !== 'inbox') return activeProject();
  if (route.project !== undefined) return allProjects().find((w) => String(w.id) === String(route.project))?.path || '';
  return ui.inboxScope && allProjects().some((w) => normPath(w.path) === normPath(ui.inboxScope)) ? ui.inboxScope : activeProject();
};

export function renderProjectScope() {
  $('#scope').hidden = route.view === 'assistant';
  const project = inboxProject();
  const sel = $('#project-filter');
  const list = projectList().slice().sort(byName);
  $('#scope').classList.toggle('on', !!project);
  sel.classList.toggle('on', !!project);
  if ((store.desk && document.activeElement === sel) || !setSig(sel, sigOf(list.map((w) => [w.path, w.name]), project))) return;
  sel.replaceChildren(h('option', { value: '' }, 'All projects'),
    ...list.map((w) => h('option', { value: w.path, title: w.path }, w.name || basename(w.path))));
  sel.value = list.find((w) => normPath(w.path) === normPath(project))?.path || '';
}

export function setupProjectScope() {
  $('#project-filter').addEventListener('change', (e) => {
    const path = e.currentTarget.value;
    setProject(path);
    // On the Inbox the chosen scope is part of the route, so a reload or a shared link keeps it.
    if (route.view === 'inbox') location.hash = path ? inboxHref(path) : '#/inbox?project=';
  });
}

// ---------- quick jump palette (Ctrl+K, Cmd+K on macOS) ----------

function paletteEntries() {
  const d = desk();
  const entries = destinations.map((x) => ({ group: 'Go to', label: labelOf(x), hint: 'Destination', run: () => { location.hash = x.href; } }));
  entries.push({ group: 'Do', label: 'New mission', hint: 'Command', run: () => openNewWork() });
  entries.push({ group: 'Do', label: 'Add to memory', hint: 'Command', run: () => openAddMemory() });
  entries.push({ group: 'Do', label: `Talk to ${names().assistant}`, hint: 'Command', run: () => talkToAssistant() });
  for (const t of missionRows(d.tasks)) entries.push(t.run_id
    ? { group: 'Missions', label: t.title || 'Untitled mission', hint: t.status, run: () => { location.hash = reviewedRunLink(t); } }
    : { group: 'Missions', label: `${t.code || `T-${t.id}`} ${t.title || ''}`.trim(), hint: t.status, run: () => openTask(t.id) });
  for (const a of d.agents || []) entries.push({ group: 'Agents', label: a.name || a.id, hint: a.role || 'Agent', run: () => { location.hash = `#/agents/${enc(a.id)}`; } });
  for (const w of d.workflows || []) entries.push({ group: 'Workflows', label: w.name || w.id, hint: 'Workflow', run: () => revealWorkflow(w.id) });
  for (const p of projectList()) entries.push({ group: 'Projects', label: p.name || basename(p.path || ''), hint: p.managed ? 'Project' : p.path || 'Project', run: () => { location.hash = p.id != null ? `#/projects/${enc(p.id)}` : '#/projects'; } });
  return entries;
}

// The workflows page lists every workflow, so the chosen one is brought into view and focused.
function revealWorkflow(id, tries = 20) {
  if (tries === 20) location.hash = '#/workflows';
  else if (location.hash !== '#/workflows') return;
  const card = Array.from($('#workflows-list')?.children || []).find((c) => c.dataset.key === String(id));
  if (card && !$('#view-workflows').hidden) {
    card.tabIndex = -1;
    card.scrollIntoView({ block: 'center' });
    card.focus({ preventScroll: true });
  } else if (tries > 0) setTimeout(() => revealWorkflow(id, tries - 1), 50);
}

const palette = { shown: [], at: 0, opener: null, memory: [], gen: 0, seq: 0, timer: 0 };

function paletteMatches(query) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const local = paletteEntries().filter((e) => words.every((w) => `${e.label} ${e.hint} ${e.group}`.toLowerCase().includes(w))).slice(0, 40);
  return [...local, ...palette.memory];
}

// Memory comes from the existing cross-project knowledge search; text stays literal data.
function memoryEntry(k) {
  const project = allProjects().find((p) => k.workspace && normPath(p.path || '') === normPath(k.workspace));
  const where = k.workspace ? (project?.name || basename(k.workspace)) : 'No project';
  return {
    group: 'Memory', label: String(k.title || 'Untitled'), hint: where, key: `kn:${k.id}`,
    run: () => {
      if (project?.id == null) { openMemoryItem(k); return; }
      if (String(projectPage.id) === String(project.id)) selectProjectTab('memory', false);
      else {
        requestProjectTab('memory');
        location.hash = `#/projects/${enc(project.id)}`;
      }
      openMemoryItem(k);
    },
  };
}

function searchMemory(query) {
  clearTimeout(palette.timer);
  const seq = ++palette.seq;
  const gen = palette.gen;
  if (palette.memory.length) { palette.memory = []; paintPalette(); }
  const q = query.trim();
  if (q.length < 2 || store.authFailed) return;
  palette.timer = setTimeout(async () => {
    try {
      const res = await api('GET', `/api/knowledge?q=${enc(q)}`);
      if (seq !== palette.seq || gen !== palette.gen || !$('#palette').open) return;
      palette.memory = (Array.isArray(res?.items) ? res.items : []).slice(0, 8).map(memoryEntry);
      paintPalette();
    } catch { /* memory results are optional; the local results stay */ }
  }, 200);
}

function paintPalette() {
  const list = $('#palette-list');
  const input = $('#palette-input');
  palette.shown = paletteMatches(input.value);
  palette.at = Math.min(palette.at, Math.max(0, palette.shown.length - 1));
  list.replaceChildren(...(palette.shown.length ? palette.shown.map((e, i) => h('li', {
    role: 'option', id: `palette-opt-${i}`, class: `palette-opt${i === palette.at ? ' on' : ''}`, 'aria-selected': String(i === palette.at),
    onclick: () => choosePalette(i),
  }, h('span', { class: 'palette-group' }, e.group), h('span', { class: 'palette-label' }, e.label), h('span', { class: 'palette-hint' }, e.hint || '')))
    : [h('li', { class: 'palette-none', role: 'presentation' }, 'Nothing matches.')]));
  if (palette.shown.length) input.setAttribute('aria-activedescendant', `palette-opt-${palette.at}`); else input.removeAttribute('aria-activedescendant');
  $('#palette-status').textContent = `${palette.shown.length} result${palette.shown.length === 1 ? '' : 's'}`;
}

function choosePalette(i) {
  const entry = palette.shown[i];
  closePalette(false);
  entry?.run();
}

export function openPalette() {
  const dlg = $('#palette');
  if (dlg.open) return;
  palette.opener = document.activeElement;
  palette.at = 0;
  palette.gen++;
  palette.seq++;
  palette.memory = [];
  clearTimeout(palette.timer);
  $('#palette-input').value = '';
  dlg.showModal();
  paintPalette();
  $('#palette-input').focus();
}

function closePalette(restore = true) {
  const dlg = $('#palette');
  if (dlg.open) dlg.close();
  if (restore) palette.opener?.focus?.();
}

export function setupPalette() {
  const dlg = $('#palette');
  const input = $('#palette-input');
  input.addEventListener('input', () => { palette.at = 0; paintPalette(); searchMemory(input.value); });
  dlg.addEventListener('close', () => { if (dlg.open) return; palette.gen++; palette.seq++; palette.memory = []; clearTimeout(palette.timer); });
  input.addEventListener('keydown', (e) => {
    const n = palette.shown.length;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (n) palette.at = (palette.at + (e.key === 'ArrowDown' ? 1 : n - 1)) % n;
      paintPalette();
      $(`#palette-opt-${palette.at}`)?.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'Enter') {
      e.preventDefault();
      if (n) choosePalette(palette.at);
    }
  });
  dlg.addEventListener('click', (e) => { if (e.target === dlg) closePalette(); });
  $('#btn-jump').addEventListener('click', openPalette);
  $('#btn-jump').prepend(icon('search', 'ico-sm'));
}

// Cmd+K on macOS, Ctrl+K elsewhere; Ctrl+K stays a text-editing command on macOS.
const isMac = () => /Mac|iPhone|iPad/i.test(navigator.platform || '');
const isPaletteKey = (e) => (isMac() ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey)
  && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'k';

export function setupKeys() {
  document.addEventListener('keydown', (e) => {
    if (e.defaultPrevented) return;
    if (isPaletteKey(e)) {
      e.preventDefault();
      closeRail();
      openPalette();
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    if (isEditing(document.activeElement) || document.querySelector('dialog[open]')) return;
    if (e.key === 'n' || e.key === 'N') { e.preventDefault(); closeRail(); openNewWork(); }
    else if (e.key === '/') { e.preventDefault(); closeRail(); talkToAssistant(); }
  });
}
