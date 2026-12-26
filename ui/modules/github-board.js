// GitHub Projects setup in the UI: link a connection to one board, choose the board's Result field, and
// link a task to a board item. Each action calls an existing endpoint; the server decides what is allowed.
// A refusal is shown as a plain sentence (copy.js REFUSAL); the code and the server's message sit under Details.
import { $, api, confirmBtn, enc, h, toast } from './core.js';
import { refusalNotice } from './components.js';

const boardCache = new Map(); // connection id -> boards the connection can see

// Run one action with its button busy. A refusal is shown in `status`; success is toasted with `ok`.
async function attempt(btn, status, run, ok) {
  if (btn) { btn.disabled = true; btn.setAttribute('aria-busy', 'true'); }
  status.replaceChildren();
  try {
    const out = await run();
    if (ok) toast(ok, 'ok');
    return out;
  } catch (err) {
    status.replaceChildren(refusalNotice(err));
    return null;
  } finally {
    if (btn) { btn.disabled = false; btn.removeAttribute('aria-busy'); }
  }
}

// The boards a connection's account owns. A failed read is not cached, so the next open asks again.
async function loadBoards(connectionId) {
  if (boardCache.has(connectionId)) return { ...boardCache.get(connectionId) };
  try {
    const { boards = [], truncated = false } = await api('GET', `/api/connections/${enc(connectionId)}/boards`);
    boardCache.set(connectionId, { boards, truncated });
    return { boards, truncated };
  } catch (error) {
    return { error };
  }
}

function boardLabel(b) {
  return `${b.title || 'Untitled board'}${b.number != null ? ` (#${b.number})` : ''}`;
}

// Pick one of the boards the connection can see and link it. `onDone(connection)` receives the updated connection.
function boardPicker(c, status, onDone, label) {
  const select = h('select', { name: 'board', 'aria-label': 'GitHub Projects board' }, h('option', { value: '' }, 'Loading boards…'));
  const go = h('button', { type: 'button', class: 'btn btn-primary btn-sm', disabled: true, 'data-board-link': '' }, label);
  const note = h('p', { class: 'hint' }, 'Only boards this connection can see are listed.');
  void loadBoards(c.id).then(({ boards, error, truncated }) => {
    if (error) { status.replaceChildren(refusalNotice(error, 'boards')); select.replaceChildren(h('option', { value: '' }, 'No boards')); return; }
    if (!boards.length) {
      select.replaceChildren(h('option', { value: '' }, 'No boards'));
      note.textContent = 'This account has no GitHub Projects boards Krino can see. Create one on GitHub, then reload this page.';
      return;
    }
    select.replaceChildren(h('option', { value: '' }, 'Choose a board'), ...boards.map((b) => h('option', { value: b.project_id }, boardLabel(b))));
    if (truncated) note.textContent = 'Only the first 1000 boards are listed. This account has more.';
    go.disabled = false;
  });
  go.addEventListener('click', async () => {
    if (!select.value) { status.replaceChildren(h('p', { class: 'hint', role: 'status' }, 'Choose a board first.')); return; }
    const out = await attempt(go, status, () => api('POST', `/api/connections/${enc(c.id)}/board`, { project_id: select.value }), 'Board linked.');
    if (out) onDone(out.connection);
  });
  return h('div', { class: 'board-picker' }, h('label', { class: 'field' }, h('span', null, 'Board'), select), note, go);
}

// Choose the Result field from the linked board's text fields (Status and non-text fields are not offered).
function resultFieldPicker(c, status, onDone) {
  const current = c.board?.result_field?.field_id || '';
  const select = h('select', { name: 'result_field', 'aria-label': 'Result field' }, h('option', { value: '' }, 'Loading fields…'));
  const go = h('button', { type: 'button', class: 'btn btn-sm', disabled: true, 'data-result-field-save': '' }, 'Save Result field');
  const note = h('p', { class: 'hint' }, 'Krino writes each accepted result into this text field. Status cannot be used.');
  api('GET', `/api/connections/${enc(c.id)}/board/fields`).then(({ fields = [] }) => {
    const usable = fields.filter((f) => f.usable);
    if (!usable.length) {
      select.replaceChildren(h('option', { value: '' }, 'No text fields'));
      note.textContent = 'This board has no plain text field yet. Add one on GitHub, then reload this page.';
      return;
    }
    select.replaceChildren(h('option', { value: '' }, 'Choose a field'), ...usable.map((f) => h('option', { value: f.id, selected: f.id === current }, f.name)));
    go.disabled = false;
  }, (error) => status.replaceChildren(refusalNotice(error, 'fields')));
  go.addEventListener('click', async () => {
    if (!select.value) { status.replaceChildren(h('p', { class: 'hint', role: 'status' }, 'Choose a field first.')); return; }
    const out = await attempt(go, status, () => api('POST', `/api/connections/${enc(c.id)}/board/result-field`, { field_id: select.value }), 'Result field saved.');
    if (out?.result_field) onDone({ field_id: out.result_field.field_id, name: out.result_field.field_name });
  });
  return h('div', { class: 'result-field-picker' }, h('label', { class: 'field' }, h('span', null, 'Result field'), select), note, go);
}

// The board block of a connection's detail: link a board, or show the linked one with its Result field,
// a way to change the board, and an unlink. `onChange(connection?)` lets the page redraw after a change.
export function boardSection(c, { onChange }) {
  const status = h('div', { role: 'status' });
  const box = h('section', { class: 'board-setup card panel', 'data-board-setup': c.id, 'aria-label': 'GitHub Projects board' },
    h('h3', null, 'GitHub Projects board'));
  if (c.status !== 'active') {
    box.append(h('p', { class: 'hint' }, 'This connection is not active, so no board can be linked to it.'));
    return box;
  }
  const mapped = c.board;
  if (!mapped) {
    box.append(h('p', { class: 'hint' }, 'Link one board so Krino can record results and item links on it.'),
      boardPicker(c, status, (next) => onChange(next), 'Link this board'), status);
    return box;
  }
  const link = mapped.url ? h('a', { href: mapped.url, target: '_blank', rel: 'noopener noreferrer' }, mapped.title || 'Board') : (mapped.title || 'Board');
  box.append(h('p', { 'data-board-linked': '' }, 'Linked to ', h('strong', null, link), mapped.number != null ? ` (#${mapped.number})` : ''),
    mapped.reverify_required ? h('p', { class: 'hint hint-warn' }, 'Test the connection to confirm this board again.') : null,
    h('h4', null, 'Result field'),
    h('p', { class: 'hint', 'data-result-field': '' }, mapped.result_field?.name
      ? `Results are written to “${mapped.result_field.name}”.`
      : 'No Result field chosen yet.'),
    resultFieldPicker(c, status, (field) => { c.board = { ...c.board, result_field: field }; onChange(); }));
  const change = h('details', { class: 'disclosure' }, h('summary', null, 'Change board'),
    boardPicker(c, status, (next) => onChange(next), 'Link this board instead'));
  const unlink = confirmBtn({
    key: `board-unlink:${c.id}`, cls: 'btn btn-sm btn-danger', label: 'Unlink board', armedLabel: 'Confirm unlink',
    title: 'Unlinking drops the Result field and any item links on this board.',
    run: async (b) => {
      const out = await attempt(b, status, () => api('DELETE', `/api/connections/${enc(c.id)}/board`), `${mapped.title || 'Board'} unlinked.`);
      if (out) { boardCache.delete(c.id); onChange(out.connection); }
    },
  });
  box.append(change, h('div', { class: 'need-actions' }, unlink), status);
  return box;
}

// Link a task to one item on a linked board. The item is picked from the board's items or entered by its id.
export function openLinkItemDialog(task, tracker, { connections, onDone }) {
  let dialog = $('#task-github-link');
  if (!dialog) { dialog = h('dialog', { id: 'task-github-link', 'aria-label': 'Link to GitHub item' }); document.body.appendChild(dialog); }
  if (dialog.open) { dialog.focus(); return; }
  const status = h('div', { role: 'status' });
  const head = h('h2', null, 'Link to GitHub item');
  if (!connections.length) {
    dialog.replaceChildren(h('div', { class: 'page-head' }, head),
      h('p', { class: 'hint' }, 'No GitHub connection in this project has a board linked. ', h('a', { href: '#/connections' }, 'Link a board under Connections'), ' first.'),
      h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Close')));
    dialog.showModal();
    return;
  }
  const connSel = h('select', { name: 'connection', 'aria-label': 'GitHub connection' },
    h('option', { value: '' }, 'Choose a connection'),
    ...connections.map((c) => h('option', { value: c.id, selected: c.id === tracker?.connection_id }, `${c.display_name || c.account_login || c.id} · ${c.board.title || 'Board'}`)));
  const itemSel = h('select', { name: 'item', 'aria-label': 'Board item' }, h('option', { value: '' }, 'Choose a connection first'));
  const manual = h('input', { type: 'text', name: 'item_id', placeholder: 'PVTI_…', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Item id, if it is not in the list' });
  const truncatedNote = h('p', { class: 'hint', hidden: true }, 'Only the first part of this board is listed. Enter the item id for anything else.');
  const save = h('button', { type: 'submit', class: 'btn btn-primary', disabled: true, 'data-link-save': '' }, 'Link item');
  let seq = 0;
  async function loadItems() {
    const id = connSel.value;
    const mine = ++seq;
    truncatedNote.hidden = true;
    if (!id) { itemSel.replaceChildren(h('option', { value: '' }, 'Choose a connection first')); return; }
    itemSel.replaceChildren(h('option', { value: '' }, 'Loading items…'));
    try {
      const out = await api('GET', `/api/connections/${enc(id)}/board/items`);
      if (mine !== seq) return;
      const items = out.items || [];
      itemSel.replaceChildren(h('option', { value: '' }, items.length ? 'Choose an item' : 'No items on this board'),
        ...items.map((it) => h('option', { value: it.id, selected: id === tracker?.connection_id && it.id === tracker?.item_id }, it.title || it.id)));
      truncatedNote.hidden = !out.truncated;
    } catch (err) {
      if (mine === seq) { itemSel.replaceChildren(h('option', { value: '' }, 'Items could not be read')); status.replaceChildren(refusalNotice(err, 'items')); }
    }
    save.disabled = false;
  }
  connSel.addEventListener('change', loadItems);
  const form = h('form', { class: 'form-grid', 'data-task-link': task.id },
    head,
    h('p', { class: 'hint' }, `Ties “${task.title || task.code || 'this item'}” to one item on a linked board. Each board item can be tracked by one task.`),
    h('label', { class: 'field' }, h('span', null, 'Connection'), connSel),
    h('label', { class: 'field' }, h('span', null, 'Board item'), itemSel),
    truncatedNote,
    h('label', { class: 'field' }, h('span', null, 'Or enter the item id'), manual),
    status,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Cancel'), save));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const itemId = manual.value.trim() || itemSel.value;
    if (!connSel.value || !itemId) { status.replaceChildren(h('p', { class: 'hint', role: 'status' }, 'Choose a connection and an item.')); return; }
    const out = await attempt(save, status, () => api('POST', `/api/tasks/${enc(task.id)}/tracker`, { connection_id: connSel.value, item_id: itemId }),
      'Linked to the GitHub item.');
    if (!out) return;
    dialog.close();
    onDone?.(out.tracker);
  });
  dialog.replaceChildren(form);
  dialog.showModal();
  if (connSel.value) void loadItems();
}
