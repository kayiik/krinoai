import { act, activeProject, allProjects, api, desk, enc, expandable, h, isAssistantSession, isLong, md, normPath, sessionById, sessionName, sessionProject, toast, ui } from './core.js';
import { needInProject } from './inbox.js';
import { ensureWorkspace, invalidateProjects, loadProjectIdentities, onProjectsChanged, projectChoices, projectIdentities, projectName } from './projects.js';
import { setProject } from './shell.js';

// Promoting a project-conversation message to an item (#89). The server owns every rule (which
// sessions are conversations, one item per message); this file only asks and then shows the answer.
// A message is named by the id of its event, and only a message that carries one gets a control.

const projectAt = (path) => allProjects().find((w) => normPath(w.path) === normPath(path)) || null;

// The item already made from this message, matched on the session and the exact message id.
export function taskFromMessage(sessionId, eventId) {
  const same = (t) => t && t.source_session_id === sessionId && String(t.source_message_id) === String(eventId);
  return (desk().tasks || []).find(same) || [...ui.taskCache.values()].find(same) || null;
}

// Opens the item in the project it actually belongs to: when the project filter names another project,
// the filter moves there first (the same scope test the Inbox uses), so the item never opens "outside" it.
export function openItem(task) {
  const own = projectAt(task.workspace);
  const scope = projectAt(activeProject());
  if (own && scope && !needInProject({ project_id: own.id }, { id: scope.id, path: scope.path }, { strict: true })) setProject(own.path);
  location.hash = `#/item/${enc(task.id)}`;
}

const itemLink = (task) => h('a', { href: `#/item/${enc(task.id)}`, 'data-promoted-item': String(task.id),
  onclick: (e) => { e.preventDefault(); openItem(task); } }, task.code || `T-${task.id}`);

// Where an assistant message can go: every project by name, from the shared project seam. A project
// with no folder yet is still listed; its private workspace is made (or reused) only when an item is made.
onProjectsChanged(() => refreshPromoteSlots());

function marker(task, created) {
  const where = projectName(task.workspace);
  return h('span', { class: 'msg-promoted', 'data-promote-state': created ? 'created' : 'existing' },
    created ? 'Made item ' : 'Already an item: ', itemLink(task), where ? ` in ${where}` : '');
}

// Which conversations can offer it: the assistant's, or a freeform session. The server decides for real.
function offered(s) {
  if (!s) return false;
  if (isAssistantSession(s.id)) return true;
  return !s.task_id && !s.parent_id && !s.schedule_id && !s.workflow && s.origin !== 'wired';
}

// A control is painted again on every render of its conversation, so it follows the desk: an item made
// elsewhere turns the button into its link, and a control drawn before the desk loaded fills in.
export function promoteControl(sessionId, eventId, getText = () => '') {
  if (eventId == null) return null;
  const slot = h('span', { class: 'msg-promote', 'data-promote': String(eventId), 'data-promote-session': sessionId });
  slot.messageText = getText;
  paint(slot);
  return slot;
}

export function refreshPromoteSlots() {
  document.querySelectorAll('[data-promote]').forEach(paint);
}

function paint(slot) {
  loadProjectIdentities();
  if (slot.dataset.made) {
    const t = slot.madeTask;
    if (t && slot.dataset.made !== projectName(t.workspace)) { slot.dataset.made = projectName(t.workspace); slot.replaceChildren(marker(t, slot.madeNew)); }
    return;
  }
  const sessionId = slot.dataset.promoteSession;
  const eventId = slot.dataset.promote;
  const s = sessionById(sessionId);
  if (!s || !offered(s)) { slot.replaceChildren(); slot.dataset.promoteState = ''; return; }
  const existing = taskFromMessage(sessionId, eventId);
  if (existing) {
    const state = `item:${existing.id}:${projectName(existing.workspace)}`;
    if (slot.dataset.promoteState !== state) { slot.dataset.promoteState = state; slot.replaceChildren(marker(existing, false)); }
    return;
  }
  const assistant = isAssistantSession(sessionId);
  const options = assistant ? projectChoices() : [];
  const own = assistant ? null : projectAt(sessionProject(s));
  // No place to put the item: say so, rather than a button that does nothing.
  const why = assistant ? (options.length ? '' : projectIdentities() ? 'Add a project first; there is nowhere to put an item yet.' : 'Loading your projects…')
    : (own ? '' : 'This conversation is not in a project, so there is nowhere to put an item.');
  const state = `${why ? `off:${why}` : 'on'}:${options.map((o) => `${o.key}=${o.name}`).join('|')}:${own?.id ?? ''}`;
  if (slot.dataset.promoteState === state) return;
  slot.dataset.promoteState = state;
  const btn = h('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-promote-btn': eventId, disabled: !!why,
    title: why || 'Draft an item from this message. Nothing runs until you start it.', onclick: () => draft(slot, s, eventId, options, own) }, 'Make an item');
  slot.replaceChildren(...[btn, why ? h('span', { class: 'hint', 'data-promote-why': '' }, why) : null].filter(Boolean));
}

const titleOf = (text) => {
  const line = String(text || '').trim().split('\n')[0].replace(/^[#>*\-\s]+/, '').trim();
  return line.length > 80 ? `${line.slice(0, 79).trimEnd()}…` : line;
};

// Making an item is a draft first (#B1): the person sees and edits the title, the brief and where it
// came from, picks the project when the message does not name one, and only then is a PLANNED item
// made (auto:false, so nothing runs). Starting is a separate, explicit act: the button here, or the
// item's own Start. A message is never dispatched by one click.
function draft(slot, s, eventId, options, own) {
  const text = String(slot.messageText?.() || '').trim();
  const dlg = h('dialog', { class: 'dialog dialog-task', 'aria-label': 'Make an item', 'data-promote-draft': String(eventId) });
  const assistant = isAssistantSession(s.id);
  const project = assistant
    ? h('select', { name: 'project', required: true, 'aria-label': 'Project for the new item' },
      h('option', { value: '' }, 'Choose a project…'), options.map((o) => h('option', { value: o.key }, o.name)))
    : null;
  const title = h('input', { name: 'title', maxlength: 200, value: titleOf(text), required: true });
  const brief = h('textarea', { name: 'brief', rows: 6, required: true }, text);
  const error = h('p', { class: 'hint', role: 'alert', 'data-promote-error': '' });
  const save = h('button', { type: 'submit', class: 'btn btn-primary', 'data-promote-save': 'planned' }, 'Save as planned item');
  const go = h('button', { type: 'button', class: 'btn', 'data-promote-save': 'start' }, 'Save and start');
  const cancel = h('button', { type: 'button', class: 'btn btn-ghost', onclick: () => dlg.close() }, 'Cancel');
  const form = h('form', { class: 'form-grid', novalidate: true },
    h('div', { class: 'dialog-head' }, h('h2', null, 'Make an item from this message')),
    h('p', { class: 'hint' }, 'It is saved as a planned item. Nothing runs until you start it. Say what you want done, in your own words: the message may be an explanation, not a request.'),
    assistant ? h('label', { class: 'field' }, h('span', null, 'Project'), project)
      : h('p', { class: 'hint' }, 'Project: ', h('strong', null, projectName(own?.path) || own?.name || 'this conversation’s project')),
    h('label', { class: 'field' }, h('span', null, 'Title'), title),
    h('label', { class: 'field' }, h('span', null, 'Objective / brief'), brief),
    h('div', { class: 'field', 'data-promote-source': '' }, h('span', null, `Source · ${sessionName(s) || 'conversation'}`),
      h('div', { class: 'hint' }, text ? expandable(md(text), `promote-source:${eventId}`, isLong(text, 6, 400)) : 'The message text could not be read.')),
    error, h('div', { class: 'form-actions' }, cancel, go, save));
  // One save at a time: both buttons are held while either runs, and the draft stays as typed when
  // anything fails, so nothing has to be written again.
  let saving = false;
  const hold = (on, except) => { saving = on; for (const b of [save, go, cancel]) if (b !== except) b.disabled = on; };
  const done = (task, created) => {
    dlg.close();
    ui.taskCache.set(String(task.id), task);
    slot.madeTask = task;
    slot.madeNew = created;
    slot.dataset.made = projectName(task.workspace);
    slot.replaceChildren(marker(task, created));
    loadProjectIdentities();
  };
  const submit = async (start, btn) => {
    if (saving) return;
    error.textContent = '';
    const wanted = { title: title.value.trim(), brief: brief.value.trim() };
    if (!wanted.title || !wanted.brief) { error.textContent = 'Give the item a title and a brief.'; return; }
    const pick = project ? options.find((o) => o.key === project.value) : null;
    if (assistant && !pick) { error.textContent = 'Choose the project this item belongs to.'; return; }
    hold(true, btn);
    try {
      const res = await act(btn, async () => {
        // A project with no folder gets its private workspace now (the same one every time).
        const ws = assistant ? await ensureWorkspace(pick) : own?.id;
        if (ws == null) throw new Error('There is no project to put this item in.');
        const out = await api('POST', `/api/projects/${enc(ws)}/messages/${enc(eventId)}/promote`, { ...wanted, auto: false });
        invalidateProjects();
        return out;
      }, start ? null : (out) => (out.created === true ? 'Planned item saved' : 'This message already had an item; nothing was changed'));
      if (!res?.task) return;
      if (!start) { done(res.task, res.created === true); return; }
      if (res.created !== true) {
        toast('This message already had an item, so nothing was started. Start it from the item if you want it to run.', 'info');
        done(res.task, false);
        return;
      }
      // The item exists as a planned draft; starting is its own request and its own outcome.
      const started = await act(btn, () => api('POST', `/api/tasks/${enc(res.task.id)}/action`, { action: 'start' }), 'Item started');
      if (started) done(started.task || res.task, true);
      else { toast('The item was saved as planned. It did not start; use Start on the item when ready.', 'info'); done(res.task, true); }
    } finally { hold(false, btn); }
  };
  form.addEventListener('submit', (e) => { e.preventDefault(); submit(false, save); });
  go.addEventListener('click', () => submit(true, go));
  dlg.addEventListener('close', () => dlg.remove());
  dlg.append(h('div', { class: 'dialog-body' }, form));
  document.body.append(dlg);
  dlg.showModal();
  title.focus();
}

// The item page's record of where it came from. It shows the text saved when the item was made, so it
// reads the same after the message is pruned or the conversation is gone, and it links only to the
// conversation (never to a turn it cannot vouch for).
export function sourceCard(t) {
  if (t.source_message_id == null) return [];
  const text = String(t.source_message_text || '').trim();
  const conversation = sessionById(t.source_session_id);
  return [h('section', { class: 'card item-source', 'data-item': 'source' },
    h('p', null, h('strong', null, 'Started from a conversation message')),
    text ? h('div', { 'data-item': 'source-text' }, expandable(md(text), `item-source:${t.id}`, isLong(text, 8, 600)))
      : h('p', { class: 'hint', 'data-item': 'source-missing' }, 'The original wording was not kept.'),
    conversation ? h('p', null, h('a', { 'data-item': 'source-conversation', href: `#/session/${enc(conversation.id)}` }, 'Open the conversation'))
      : h('p', { class: 'hint', 'data-item': 'source-gone' }, 'That conversation is no longer available.'))];
}
