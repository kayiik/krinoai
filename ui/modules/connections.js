// GitHub Connections UI: the Connections destination, the Connect
// dialog (GitHub App / OAuth), per-row Test / Edit repos / Revoke,
// and the pickers other pages reuse (agent form, workflow start,
// run bindings). Secrets are never rendered: the server only ever
// returns has_* flags, and the private key / refresh token fields
// are write-only textareas.
import { $, activeProject, act, agentById, api, byName, confirmBtn, desk, emptyEl, enc, h, icon, loadingEl, ls, K, plural, pollSoon, sigOf, store, timeEl, toast, wsName } from './core.js';
import { boardSection } from './github-board.js';

export const connState = { list: [], loaded: false, loading: false, workspaceId: null, selected: null, detail: null, promise: null, grantNotice: null };

const GITHUB_APPLICATIONS_URL = 'https://github.com/settings/applications';
const GITHUB_INSTALLATIONS_URL = 'https://github.com/settings/installations';

// The workspace id for a project folder path, or null when the path
// is not a known workspace.
export function workspaceIdForPath(path) {
  if (!path) return null;
  const hit = (desk().workspaces || []).find((w) => w.path === path || w.name === path);
  return hit?.id ?? null;
}

export function activeWorkspaceId() {
  return workspaceIdForPath(activeProject());
}

export async function loadConnections(workspaceId = null, force = false) {
  // J2: a load already in flight must return its promise, not the
  // (stale) list. Returning the list makes this async function resolve
  // at once, and every caller that chains .then(renderConnectionsPage)
  // re-renders as a microtask — which queues another render, forever:
  // the fetch's own continuation starves, loaded stays false, and the
  // tab wedges (evaluate and Debugger.pause starve too). The route
  // calls renderConnectionsPage twice in one task (applyRoute's switch
  // and its trailing render()), so the second call always hit this
  // while the first fetch was in flight.
  if (connState.loading && connState.promise) return connState.promise;
  if (connState.loaded && !force && connState.workspaceId === workspaceId) return connState.list;
  connState.loading = true;
  connState.promise = (async () => {
    try {
      const q = workspaceId != null ? `?workspace_id=${workspaceId}&kind=github` : '?kind=github';
      const data = await api('GET', `/api/connections${q}`);
      connState.list = Array.isArray(data.connections) ? data.connections : [];
      connState.loaded = true;
      connState.workspaceId = workspaceId;
      return connState.list;
    } finally {
      connState.loading = false;
      connState.promise = null;
    }
  })();
  return connState.promise;
}

export function connectionById(id) {
  return connState.list.find((c) => c.id === id) || null;
}

export const connectionLabel = (c) => c.display_name || c.account_login || c.id;
const kindBadge = (c) => (c.auth_kind === 'github_app' ? 'GitHub App' : 'OAuth');
const statusBadge = (c) => (c.status === 'active' ? 'Active' : c.status === 'revoked' ? 'Revoked' : 'Suspended');

// GitHub returned to us with ?code=&state= (or the same pair inside
// the hash, depending on how the provider appends them). Finish the
// OAuth exchange once, then strip the credentials from the URL.
export async function completeOAuthReturn() {
  const from = new URLSearchParams(location.search);
  const hash = new URLSearchParams((location.hash.split('?')[1] || '').replace(/^#/, ''));
  const code = from.get('code') || hash.get('code');
  const state = from.get('state') || hash.get('state');
  if (!code || !state) return false;
  // Drop the one-time credentials from the URL first so a reload cannot resubmit them.
  history.replaceState(null, '', `${location.pathname}#/connections`);
  try {
    const res = await api('POST', '/api/connections/oauth/callback', { state, code });
    toast(res.connection ? `Connected to GitHub as ${res.connection.account_login || 'GitHub'}.` : 'GitHub connected.');
    await loadConnections(connState.workspaceId, true);
    renderConnectionsPage();
  } catch (err) {
    toast(err.message || 'GitHub authorisation failed.', 'error', err.code);
  }
  return true;
}

function refreshConnections() {
  const box = $('#connections-list');
  if (box) delete box.dataset.sig;
  connState.loaded = false;
  return loadConnections(activeWorkspaceId(), true).then(() => { renderConnectionsPage(); pollSoon(); });
}

export function renderConnectionsPage() {
  const box = $('#connections-list');
  if (!box || !store.desk) { if (box) box.replaceChildren(loadingEl()); return; }
  void completeOAuthReturn();
  const wsId = activeWorkspaceId();
  if (!connState.loaded || connState.workspaceId !== wsId) {
    box.replaceChildren(loadingEl('Loading connections…'));
    void loadConnections(wsId).then(() => renderConnectionsPage());
    return;
  }
  const list = connState.list.slice().sort(byName);
  const sig = sigOf(list, connState.selected, activeProject());
  if (box.dataset.sig === sig) return;
  box.dataset.sig = sig;
  const head = h('div', { class: 'page-head' },
    h('div', { class: 'grow' },
      h('h1', null, 'Connections'),
      h('p', { class: 'page-sub' }, 'GitHub accounts Krino works as. One connection per account, shared by the agents you grant it to — never per-agent credentials.')),
    h('div', { class: 'page-actions' },
      h('button', { type: 'button', class: 'btn btn-primary', onclick: () => openConnectDialog(wsId) }, icon('plus'), 'Connect GitHub')));
  const note = h('p', { class: 'hint' }, 'Secrets are stored in Krino’s local database, same protection as runtime secrets; no separate vault exists yet. Access tokens are minted per launch and never stored.');
  const cards = list.length ? list.map((c) => connectionCard(c)) : [emptyEl('branch', 'No GitHub connections yet.', activeProject() ? 'Connect one for this project, or clear the project filter to see them all.' : 'Connect a GitHub App or authorise with OAuth to let agents work in your repos.')];
  const detail = connState.selected ? connectionDetail(connState.selected) : null;
  const notice = connState.grantNotice ? grantNotice(connState.grantNotice) : null;
  box.replaceChildren(head, ...(notice ? [notice] : []), note, ...(detail ? [detail] : []), h('div', { class: 'stack' }, cards));
}

// Shown after a revoke that Krino could not complete on GitHub: the
// connection is gone locally, but the authorisation remains there.
function grantNotice(notice) {
  const app = notice.kind === 'github_app';
  const link = app
    ? h('a', { href: GITHUB_INSTALLATIONS_URL, target: '_blank', rel: 'noopener noreferrer' }, 'GitHub installed apps')
    : h('a', { href: GITHUB_APPLICATIONS_URL, target: '_blank', rel: 'noopener noreferrer' }, 'GitHub authorised apps');
  const text = app
    ? `${notice.label} was revoked in Krino. The GitHub App is still installed. Uninstall it on GitHub to remove its access: `
    : `${notice.label} was revoked in Krino. Remove Krino's authorisation on GitHub: `;
  return h('div', { class: 'panel', role: 'status' },
    h('p', null, text, link, '.'),
    h('button', { type: 'button', class: 'btn btn-sm btn-ghost', onclick: () => { connState.grantNotice = null; renderConnectionsPage(); } }, 'Dismiss'));
}

function connectionCard(c) {
  const granted = connState.detail?.id === c.id ? connState.detail.agents?.length : null;
  return h('article', { class: 'card panel' },
    h('div', { class: 'page-head', style: 'margin-bottom:6px;gap:8px;align-items:center' },
      h('div', { class: 'grow' },
        h('h2', null, connectionLabel(c), ' ', h('span', { class: 'badge' }, kindBadge(c)), ' ', h('span', { class: `badge ${c.status === 'active' ? 'badge-running' : 'badge-needs'}` }, statusBadge(c))),
        h('p', { class: 'hint' },
          c.account_login ? `@${c.account_login}` : 'Account not verified yet',
          c.repos?.length ? ` · ${plural(c.repos.length, 'repo')}` : ' · no repos listed',
          c.last_verified_at ? [' · verified ', timeEl(c.last_verified_at)] : ' · never verified',
          granted != null ? ` · ${plural(granted, 'agent')} granted` : '')),
      h('div', { class: 'page-actions' },
        c.status === 'revoked' ? null : h('button', { type: 'button', class: 'btn btn-sm', onclick: () => testConnection(c) }, 'Test'),
        c.status === 'revoked' ? null : h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openEditReposDialog(c) }, 'Edit repos'),
        h('button', { type: 'button', class: 'btn btn-sm', onclick: () => { connState.selected = c.id; loadConnectionDetail(c.id); renderConnectionsPage(); } }, 'Details'))),
    c.status === 'revoked' ? h('p', { class: 'hint' }, 'Revoked: agents and schedules no longer have access. Kept as history.')
      : c.last_error ? h('p', { class: 'hint hint-warn' }, c.last_error) : null);
}

async function loadConnectionDetail(id) {
  try {
    const data = await api('GET', `/api/connections/${enc(id)}`);
    connState.detail = { ...data.connection, agents: data.agents || [] };
  } catch (err) {
    toast(err.message, 'error', err.code);
    return;
  }
  const box = $('#connections-list');
  if (box) delete box.dataset.sig;
  renderConnectionsPage();
}

// Take a changed connection (or the same one, changed in place) and redraw the page.
function applyConnection(next) {
  if (next?.id) {
    const i = connState.list.findIndex((x) => x.id === next.id);
    if (i >= 0) connState.list[i] = next;
  }
  const box = $('#connections-list');
  if (box) delete box.dataset.sig;
  renderConnectionsPage();
}

function connectionDetail(id) {
  const c = connectionById(id);
  if (!c) return null;
  const detail = connState.detail?.id === id ? connState.detail : null;
  const agents = detail?.agents || [];
  const schedules = (desk().schedules || []).filter((s) => (s.connection_ids || []).includes(id));
  const agentNames = agents.map((a) => agentById(a)?.name || a);
  return h('article', { class: 'card panel', style: 'border-width:2px' },
    h('div', { class: 'page-head' },
      h('div', { class: 'grow' }, h('h2', null, connectionLabel(c)), h('p', { class: 'hint' }, wsName(c.workspace_id ? (desk().workspaces || []).find((w) => w.id === c.workspace_id)?.path : ''))),
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => { connState.selected = null; connState.detail = null; renderConnectionsPage(); } }, 'Close')),
    h('dl', { class: 'plain' },
      h('dt', null, 'Account'), h('dd', null, c.account_login ? `@${c.account_login} (id ${c.account_id ?? '?'})` : 'Not verified yet'),
      h('dt', null, 'Kind'), h('dd', null, kindBadge(c), c.app_id ? ` · App ${c.app_id}` : '', c.installation_id != null ? ` · installation ${c.installation_id}` : ''),
      h('dt', null, 'Scopes'), h('dd', null, (c.scopes || []).join(', ') || '—'),
      h('dt', null, 'Repos'), h('dd', null, (c.repos || []).join(', ') || '—'),
      h('dt', null, 'Secrets on file'), h('dd', null, [c.has_app_key ? 'App private key' : null, c.has_refresh_token ? 'OAuth refresh token' : null, c.has_webhook_secret ? 'Webhook secret' : null, c.has_client_secret ? 'OAuth client secret' : null].filter(Boolean).join(', ') || 'None')),
    boardSection(c, { onChange: applyConnection }),
    h('p', null, 'Granted agents: ', agentNames.length ? agentNames.join(', ') : 'none yet — grant agents on their Agent page.'),
    h('p', null, 'Schedules using it: ', schedules.length ? schedules.map((s) => s.name || s.id).join(', ') : 'none.'),
    c.status === 'revoked' ? h('p', { class: 'hint' }, 'This connection is revoked and kept as history. It cannot be tested or edited.') : h('div', { class: 'need-actions' },
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => testConnection(c) }, 'Test'),
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openEditReposDialog(c) }, 'Edit repos'),
      confirmBtn({
        key: `conn-revoke:${c.id}`, cls: 'btn btn-sm btn-danger', label: 'Revoke', armedLabel: 'Confirm revoke',
        title: 'Revoking disconnects every agent and schedule using this connection.',
        run: async (b) => {
          const res = await act(b, () => api('DELETE', `/api/connections/${enc(c.id)}`),
            `${connectionLabel(c)} revoked. ${plural(agents.length, 'agent')} and ${plural(schedules.length, 'schedule')} lose access; runs already started keep the binding they ran under, but their next GitHub step will block.`);
          if (!res) return;
          connState.selected = null; connState.detail = null;
          connState.grantNotice = res.manual_grant_removal ? { label: connectionLabel(c), kind: c.auth_kind } : null;
          await refreshConnections();
        },
      })));
}

async function testConnection(c) {
  const res = await act(null, () => api('POST', `/api/connections/${enc(c.id)}/test`, {}),
    (r) => (r.verified ? `${connectionLabel(c)} verified.` : `${connectionLabel(c)} could not be verified: ${r.connection?.last_error || 'unknown error'}`));
  if (res?.connection) {
    const i = connState.list.findIndex((x) => x.id === c.id);
    if (i >= 0) connState.list[i] = res.connection;
    const box = $('#connections-list');
    if (box) delete box.dataset.sig;
    renderConnectionsPage();
    pollSoon();
  }
}

function openEditReposDialog(c) {
  let dialog = $('#connection-repos');
  if (!dialog) { dialog = h('dialog', { id: 'connection-repos', 'aria-label': 'Edit connection repos' }); document.body.appendChild(dialog); }
  if (dialog.open) { dialog.focus(); return; }
  const repos = h('textarea', { name: 'repos', rows: 6, value: (c.repos || []).join('\n'), placeholder: 'org/repo, one per line' });
  const widen = h('input', { type: 'checkbox', name: 'confirm_widen' });
  const status = h('p', { class: 'hint', role: 'status' });
  const form = h('form', { class: 'form-grid' }, h('h2', null, 'Repos for ', connectionLabel(c)),
    h('p', { class: 'hint' }, 'Narrowing the list takes effect at once. Widening it needs the checkbox below and is audited.'),
    h('label', { class: 'field' }, h('span', null, 'Repos (owner/name, one per line)'), repos),
    h('label', { class: 'check' }, widen, ' Allow widening to repos not on the current list (audited)'),
    status,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Cancel'),
      h('button', { type: 'submit', class: 'btn btn-primary' }, 'Save repos')));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const list = repos.value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
    const res = await act(form.querySelector('[type=submit]'), () => api('POST', `/api/connections/${enc(c.id)}`, { repos: list, confirm_widen: widen.checked }), 'Repos updated');
    if (!res?.connection) return;
    const i = connState.list.findIndex((x) => x.id === c.id);
    if (i >= 0) connState.list[i] = res.connection;
    dialog.close();
    const box = $('#connections-list');
    if (box) delete box.dataset.sig;
    renderConnectionsPage();
    pollSoon();
  });
  dialog.replaceChildren(form);
  dialog.showModal();
}

export function openConnectDialog(workspaceId = null) {
  let dialog = $('#connection-connect');
  if (!dialog) { dialog = h('dialog', { id: 'connection-connect', 'aria-label': 'Connect GitHub' }); document.body.appendChild(dialog); }
  if (dialog.open) { dialog.focus(); return; }
  const ws = workspaceId ?? activeWorkspaceId();
  const wsNameText = ws != null ? wsName((desk().workspaces || []).find((w) => w.id === ws)?.path || '') : 'all projects';
  const redirectUri = `${location.origin}/`;
  // Tabs: App first, OAuth second.
  const tabApp = h('button', { type: 'button', role: 'tab', class: 'btn btn-sm', 'aria-selected': 'true' }, 'GitHub App');
  const tabOAuth = h('button', { type: 'button', role: 'tab', class: 'btn btn-sm', 'aria-selected': 'false' }, 'OAuth');
  const body = h('div', null);
  const switchTab = (which) => {
    tabApp.setAttribute('aria-selected', String(which === 'app'));
    tabOAuth.setAttribute('aria-selected', String(which === 'oauth'));
    body.replaceChildren(which === 'app' ? appForm() : oauthForm());
  };
  tabApp.addEventListener('click', () => switchTab('app'));
  tabOAuth.addEventListener('click', () => switchTab('oauth'));
  const appForm = () => {
    const login = h('input', { name: 'account_login', autocomplete: 'off', spellcheck: 'false', placeholder: 'octo-org', required: true });
    const accountId = h('input', { name: 'account_id', type: 'number', min: 1, autocomplete: 'off', placeholder: 'Optional numeric id' });
    const appId = h('input', { name: 'app_id', autocomplete: 'off', spellcheck: 'false', placeholder: '123456', required: true });
    const installId = h('input', { name: 'installation_id', type: 'number', min: 1, autocomplete: 'off', placeholder: '7654321', required: true });
    const key = h('textarea', { name: 'private_key', rows: 6, required: true, placeholder: '-----BEGIN RSA PRIVATE KEY----- …', autocomplete: 'off', spellcheck: 'false' });
    const repos = h('textarea', { name: 'repos', rows: 3, placeholder: 'org/repo, one per line', spellcheck: 'false' });
    const webhook = h('input', { name: 'webhook_secret', type: 'password', autocomplete: 'new-password', placeholder: 'Optional: the secret GitHub signs webhooks with' });
    const status = h('p', { class: 'hint', role: 'status' });
    const form = h('form', { class: 'form-grid' },
      h('p', { class: 'hint' }, 'One GitHub App per account, shared by the agents you grant it to. The private key is sent once and never shown again.'),
      h('label', { class: 'field' }, h('span', null, 'GitHub account / organisation'), login),
      h('label', { class: 'field' }, h('span', null, 'Account id (optional)'), accountId),
      h('div', { class: 'field-row' },
        h('label', { class: 'field' }, h('span', null, 'App ID'), appId),
        h('label', { class: 'field' }, h('span', null, 'Installation ID'), installId)),
      h('label', { class: 'field' }, h('span', null, 'App private key (PEM)'), key),
      h('label', { class: 'field' }, h('span', null, 'Repos it may touch (owner/name, one per line)'), repos),
      h('label', { class: 'field' }, h('span', null, 'Webhook secret (optional)'), webhook),
      status,
      h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Cancel'),
        h('button', { type: 'submit', class: 'btn btn-primary' }, 'Connect App')));
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const payload = {
        kind: 'github', auth_kind: 'github_app',
        account_login: login.value.trim(),
        app_id: appId.value.trim(),
        installation_id: Number(installId.value),
        private_key: key.value,
        repos: repos.value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean),
      };
      if (accountId.value.trim()) payload.account_id = Number(accountId.value);
      if (webhook.value) payload.webhook_secret = webhook.value;
      if (ws != null) payload.workspace_id = ws; else payload.workspace = ls.get(K.workspace, '') || activeProject();
      const res = await act(form.querySelector('[type=submit]'), () => api('POST', '/api/connections', payload),
        (r) => (r.verified ? `Connected to GitHub as ${r.connection?.account_login || ''}.` : `Connection saved, but verification failed: ${r.connection?.last_error || 'check the App key and installation'}`));
      if (!res?.connection) return;
      dialog.close();
      toast(res.verified ? 'GitHub App connected.' : 'Connection saved; verification failed — check the App key.', res.verified ? undefined : 'error');
      await refreshConnections();
    });
    return form;
  };
  const oauthForm = () => {
    const clientId = h('input', { name: 'client_id', autocomplete: 'off', spellcheck: 'false', placeholder: 'Ov23…', required: true });
    const clientSecret = h('input', { name: 'client_secret', type: 'password', autocomplete: 'new-password', placeholder: 'Optional: needed to exchange the code' });
    const publicOnly = h('input', { type: 'checkbox', name: 'public_only' });
    const status = h('p', { class: 'hint', role: 'status' });
    const form = h('form', { class: 'form-grid' },
      h('p', { class: 'hint' }, 'Authorise with a GitHub OAuth App. OAuth connections belong to one project; pick a project before authorising if none is active. In the OAuth App, enable “Expire user authorization tokens” so GitHub issues a refresh token — only the refresh token is stored, and the access token is dropped after verifying your account. Scopes are minimal: repo (or public_repo) + read:user — never admin:* or delete_repo.'),
      h('p', { class: 'hint' }, 'Register this exact redirect URL in the OAuth App: ', h('code', null, redirectUri)),
      h('label', { class: 'field' }, h('span', null, 'OAuth App client ID'), clientId),
      h('label', { class: 'field' }, h('span', null, 'Client secret (optional, stored for the code exchange)'), clientSecret),
      h('label', { class: 'check' }, publicOnly, ' Public repositories only (public_repo instead of repo)'),
      status,
      h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Cancel'),
        h('button', { type: 'submit', class: 'btn btn-primary' }, 'Authorise in GitHub')));
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      if (ws == null && !activeProject()) { status.textContent = 'Pick a project first: OAuth connections belong to one project.'; return; }
      const payload = { workspace_id: ws ?? workspaceIdForPath(activeProject()), client_id: clientId.value.trim(), redirect_uri: redirectUri };
      if (publicOnly.checked) payload.public_only = true;
      if (clientSecret.value) payload.client_secret = clientSecret.value;
      let res;
      try {
        res = await api('POST', '/api/connections/oauth/start', payload);
      } catch (err) {
        status.textContent = err.message || 'Could not start authorisation.';
        return;
      }
      if (!res.oauth_url) { status.textContent = 'GitHub did not return an authorisation URL.'; return; }
      dialog.close();
      location.href = res.oauth_url;
    });
    return form;
  };
  dialog.replaceChildren(
    h('div', { class: 'page-head' }, h('h2', null, 'Connect GitHub'), h('p', { class: 'hint' }, `For ${wsNameText}.`)),
    h('div', { class: 'tabs tabs-line', role: 'tablist', 'aria-label': 'Connection kind' }, tabApp, tabOAuth),
    body);
  switchTab('app');
  dialog.showModal();
}

// A checkbox fieldset of the active connections in a workspace, for
// forms that pick connections (agent grants, schedule/trigger picks).
// Returns { root, value() }.
export function connectionCheckboxField({ workspaceId, selected = [], label = 'GitHub connections' } = {}) {
  const chosen = new Set(selected);
  const root = h('fieldset', { class: 'field' }, h('legend', null, label),
    h('p', { class: 'hint' }, 'Loading connections…'));
  const paint = async () => {
    const list = (await loadConnections(workspaceId)).filter((c) => c.status === 'active');
    if (!list.length) {
      root.replaceChildren(h('legend', null, label), h('p', { class: 'hint' }, 'No active GitHub connections in this project. ', h('a', { href: '#/connections' }, 'Connect one'), '.'));
      return;
    }
    root.replaceChildren(h('legend', null, label),
      h('p', { class: 'hint' }, 'Shared bot identity: agents act as the connection’s GitHub account and attribute work to their run and task.'),
      ...list.map((c) => {
        const box = h('input', { type: 'checkbox', value: c.id, checked: chosen.has(c.id) });
        box.addEventListener('change', () => { if (box.checked) chosen.add(c.id); else chosen.delete(c.id); });
        return h('label', { class: 'check' }, box, ` ${connectionLabel(c)} · ${kindBadge(c)}`, c.repos?.length ? ` (${plural(c.repos.length, 'repo')})` : '');
      }));
  };
  void paint();
  return {
    root,
    value: () => [...chosen],
    // Re-check after the current grants load (agent form).
    setSelected(ids) {
      chosen.clear();
      for (const id of ids || []) chosen.add(id);
      void paint();
    },
  };
}

// A single-connection select (with an explicit "none" option) for a
// role in the workflow start dialog.
export function connectionSelectField({ workspaceId, selected = '', label = 'GitHub connection', required = false } = {}) {
  const sel = h('select', { name: 'connection' }, h('option', { value: '' }, required ? 'Pick a connection' : 'No connection'));
  const root = h('label', { class: 'field' }, h('span', null, label), sel,
    h('p', { class: 'hint' }, 'Loading connections…'));
  void loadConnections(workspaceId).then((list) => {
    const active = list.filter((c) => c.status === 'active');
    sel.replaceChildren(
      h('option', { value: '' }, required ? 'Pick a connection' : 'No connection'),
      ...active.map((c) => h('option', { value: c.id, selected: c.id === selected }, `${connectionLabel(c)} · ${kindBadge(c)}`)));
    root.querySelector('.hint')?.remove();
    if (!active.length) root.appendChild(h('p', { class: 'hint' }, 'No active connections in this project. ', h('a', { href: '#/connections' }, 'Connect one'), '.'));
  });
  return { root, value: () => sel.value || null, el: sel };
}

// Grant trust for one workflow revision: the exact revision, the
// connections the run will bind, and whether its scripts are
// approved. Returns the grant or throws (409 when the revision moved).
export async function grantTrustForRevision(workflowId, revision, workspaceId, connectionIds, scriptTrust) {
  return api('POST', `/api/workflows/${enc(workflowId)}/trust-grant`, {
    workspace_id: workspaceId, revision, connection_ids: connectionIds, script_trust: scriptTrust,
  });
}

export async function loadTrustGrant(workflowId, revision, workspaceId) {
  if (workspaceId == null) return null;
  try {
    const data = await api('GET', `/api/workflows/${enc(workflowId)}/trust-grant?workspace_id=${workspaceId}&revision=${revision}`);
    return data.grant || null;
  } catch {
    return null;
  }
}

// Rebind one role of a run onto a connection (and optionally another
// agent). Used from the run page when a run is blocked on its GitHub
// connection.
export function openBindConnectionDialog(run, role, onDone) {
  const binding = (run.bindings || []).find((b) => b.role === role);
  const wsId = run.workspace_id ?? workspaceIdForPath(run.workspace);
  let dialog = $('#run-bind-connection');
  if (!dialog) { dialog = h('dialog', { id: 'run-bind-connection', 'aria-label': 'Bind a connection' }); document.body.appendChild(dialog); }
  if (dialog.open) { dialog.focus(); return; }
  const agents = (desk().agents || []).filter((a) => !a.archived && !a.builtin);
  const agentSel = h('select', { name: 'agent' },
    h('option', { value: binding?.agent_id || '' }, binding?.agent_id ? (agentById(binding.agent_id)?.name || binding.agent_id) : 'Keep current agent'),
    ...agents.filter((a) => a.id !== binding?.agent_id).map((a) => h('option', { value: a.id }, a.name || a.id)));
  const conn = connectionSelectField({ workspaceId: wsId, selected: binding?.connection_id || '', label: 'GitHub connection', required: true });
  const status = h('p', { class: 'hint', role: 'status' });
  const form = h('form', { class: 'form-grid' }, h('h2', null, `Bind a connection · role ${role}`),
    h('p', { class: 'hint' }, 'The run resumes from the blocked step with this binding. Completed steps keep the binding they ran under.'),
    h('label', { class: 'field' }, h('span', null, 'Agent'), agentSel),
    conn.root, status,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Cancel'),
      h('button', { type: 'submit', class: 'btn btn-primary' }, 'Bind and resume')));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const connectionId = conn.value();
    if (!connectionId) { status.textContent = 'Pick a connection.'; return; }
    const res = await act(form.querySelector('[type=submit]'), () => api('POST', `/api/workflow-runs/${enc(run.id)}/bindings`,
      { role, agent_id: agentSel.value || undefined, connection_id: connectionId }), 'Connection bound; the run resumes.');
    if (!res) return;
    dialog.close();
    if (onDone) onDone();
    pollSoon();
  });
  dialog.replaceChildren(form);
  dialog.showModal();
}

export function connectionSummary(id) {
  const c = connectionById(id);
  if (!c) return id;
  return `${connectionLabel(c)} · ${kindBadge(c)}`;
}
