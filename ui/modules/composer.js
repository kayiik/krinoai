import {
  $, MOCK, act, addonList, agentList, api, auth, cap, desk, enc, getDraft,
  h, icon, isAssistantSession, isSignedIn, permLabel, pollSoon, projectList, setDraft, setSig, sigOf, store, toast, deliveryText,
  TOOL_LABEL as HARNESSES, runtimeTiers, toolLabel, resolveModelSpec, selectMessageDraftScope, assistantName, assistantSessionId, render, route, serverNow, ui,
  legacyMessageDraftCount, readLegacyMessageDrafts, scopedDraftKey, scopedDraftName, validDraftReference,
} from './core.js';

const states = new WeakMap();
const queueStates = new Map();
const sends = new Map();
const inboxDrafts = new Set();
const withdrawnCopies = new Map();
const unsavedInbox = new Map();
const draftWarning = 'This draft could not be saved on this device. Copy it before closing this page.';
const sendPrefix = 'krino.pending-message.';
let connectionPrefix = '';
const badSlots = new Set();
const current = (p) => p.generation === auth.generation && sends.get(p.id) === p && p.key.startsWith(connectionPrefix) && !!connectionPrefix;

export const hasPendingSend = (id) => [...sends.values()].some((p) => !p.copyOnly && p.sessionId === id);

function showSend(p, message, action, handle) {
  p.notice ||= h('div', { class: 'toast', role: 'status' });
  p.notice.replaceChildren(h('span', { class: 'toast-msg' }, message),
    ...(action ? [h('button', { type: 'button', class: 'btn btn-sm', onclick: handle }, action)] : []));
  $('#pending-sends').appendChild(p.notice);
  window.dispatchEvent(new Event('pending-message-change'));
}

function retireNotice(p) {
  clearTimeout(p.timer);
  p.release?.();
  sends.delete(p.id);
  p.notice?.remove();
  window.dispatchEvent(new Event('pending-message-change'));
}

function forgetSend(p) {
  localStorage.removeItem(p.key);
  retireNotice(p);
}

async function putBackUnconfirmed(p) {
  try {
    await restoreSend(p, p.sessionId, true);
  } catch (err) {
    if (!current(p)) return false;
    showRecovery(p, `Could not save the message for editing: ${err.message}`, true);
    p.release?.();
    return false;
  }
  if (!current(p)) return false;
  retireNotice(p);
  toast('The original may already have arrived. Sending the same text retries it; changing the text sends a new message.');
  return true;
}

const storageId = (p) => p.attempt ? `${p.id}:${p.attempt}` : p.id;
export const inboxDraftKey = (sessionId, inbox) => `inbox-msg:${JSON.stringify([sessionId, inbox.key, inbox.name])}`;
const draftKey = (p, id = p.sessionId) => p.inbox ? inboxDraftKey(id, p.inbox) : id ? `msg:${id}` : 'ask';
const messageInputs = () => document.querySelectorAll('#ask-input, #sv-msg, [data-message-draft]');

function readSlot(key, prefix = connectionPrefix) {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return null;
    const p = JSON.parse(raw);
    if (!p || typeof p.id !== 'string' || !p.id || key !== prefix + storageId(p) ||
        typeof p.text !== 'string' || typeof p.raw !== 'string' || !Array.isArray(p.refs) || !p.refs.every(r => validDraftReference(p.raw, r)) ||
        !(p.sessionId === null || typeof p.sessionId === 'string')) throw new Error();
    const journal = p.restoring;
    if (journal != null && (typeof journal.key !== 'string' || typeof journal.raw !== 'string' ||
        !Array.isArray(journal.refs) || !journal.refs.every(r => validDraftReference(journal.raw, r)) ||
        (journal.editedRefs != null && !Array.isArray(journal.editedRefs)))) throw new Error();
    return p;
  } catch {
    if (!badSlots.has(key)) toast('One saved message could not be read. Its record was kept; check its conversation before sending again.', 'error');
    badSlots.add(key);
    return undefined;
  }
}

function* savedMessages(sessionId) {
  if (!connectionPrefix) return;
  for (const key of Object.keys(localStorage).filter((k) => k.startsWith(connectionPrefix))) {
    const record = readSlot(key);
    if (record && (sessionId === undefined || record.sessionId === sessionId)) yield record;
  }
}

// Once parked, an attempt's storage slot never becomes pending again. A retry
// keeps its wire ID but gets a fresh slot, so a late confirmation cannot erase it.
function retireDrafts(sessionId, slots) {
  for (const slot of slots || []) {
    const key = connectionPrefix + slot;
    const current = readSlot(key);
    if (current?.inDraft && current.sessionId === sessionId && slot === storageId(current)) localStorage.removeItem(key);
  }
}

function unreadableInbox(key) {
  if (!badSlots.has(key)) toast('An Inbox draft could not be read. Its saved record was kept.', 'error');
  badSlots.add(key);
}

const validInboxDraft = d => d && typeof d.raw === 'string' && typeof d.version === 'string' && d.version &&
  (d.order === undefined || (Number.isSafeInteger(d.order) && d.order >= 0)) &&
  Array.isArray(d.refs) && d.refs.every(r => validDraftReference(d.raw, r));
const editOrigin = name => /^(inbox-msg:.*\]):edit:[\da-f-]+$/s.exec(name)?.[1];
const editPrefix = key => scopedDraftKey(`${key}:edit:`);
const inboxOrder = draft => draft?.order ?? draft?.baseOrder ?? 0;

function nextInboxOrder(displayed, canonical) {
  const order = Math.max(displayed, inboxOrder(canonical)) + 1;
  if (!Number.isSafeInteger(order)) throw new Error('Inbox draft revision limit reached.');
  return order;
}

function* inboxEditSlots(key, version) {
  const prefix = editPrefix(key);
  const numbered = [], pending = new Map();
  for (const slot of Object.keys(localStorage).filter(k => k.startsWith(prefix))) {
    const edit = getDraft(scopedDraftName(slot));
    if (!edit && localStorage.getItem(slot) === null) continue; // Already applied by another tab.
    if (!validInboxDraft(edit) || prefix + edit.version !== slot) {
      unreadableInbox(slot);
    } else if (edit.order !== undefined) numbered.push(edit);
    else if (Number.isSafeInteger(edit.baseOrder) && edit.baseOrder >= 0 &&
        (edit.previous === null || typeof edit.previous === 'string')) pending.set(edit.version, edit);
    else unreadableInbox(slot);
  }
  yield* numbered.sort((a, b) => a.order - b.order);
  // A reload can find several keystrokes still waiting for the lock. Replay parents before children.
  for (const head of version ? [pending.get(version)] : pending.values()) {
    const chain = [];
    for (let edit = head; edit && pending.delete(edit.version); edit = pending.get(edit.previous)) chain.push(edit);
    yield* chain.reverse();
  }
}

function inboxRevision(key, replaceSlot, version) {
  if (!connectionPrefix) return null;
  let latest = getDraft(key);
  if (latest != null && !validInboxDraft(latest)) { unreadableInbox(key); latest = null; }
  for (const edit of inboxEditSlots(key, version)) {
    if (edit.order !== undefined) {
      if (!latest || edit.order > inboxOrder(latest)) latest = edit;
    } else if (latest?.version !== edit.version) {
      latest = replaceSlot ? { raw: edit.raw, refs: edit.refs, version: edit.version,
        order: nextInboxOrder(edit.baseOrder, latest) } : edit;
    }
    replaceSlot?.(edit, latest);
  }
  return latest;
}

function readMessageDraft(key) {
  if (key.startsWith('inbox-msg:')) {
    return unsavedInbox.get(key) || inboxRevision(key) || { raw: '', refs: [] };
  }
  const draft = storedTextDraft(key);
  for (const p of savedMessages()) {
    if (p.restoring?.key === key) {
      const applied = appliedTextDraft(p, draft);
      if (applied) return p.restoring.refsApplied ? applied : { ...applied, restoringSlot: connectionPrefix + storageId(p) };
    }
  }
  return draft;
}

function storedTextDraft(key) {
  return { raw: getDraft(key) || '', refs: getDraft(refsDraftKey(key)) || [] };
}

async function withInboxDraft(key, action, version) {
  if (!connectionPrefix || !navigator.locks) throw new Error('Inbox draft locking is unavailable.');
  const generation = auth.generation, origin = scopedDraftKey(key);
  return navigator.locks.request(origin, () => {
    if (generation !== auth.generation || origin !== scopedDraftKey(key)) return;
    let replaced = false;
    const latest = inboxRevision(key, (edit, draft) => {
      setDraft(key, draft); // Even a cleared field has an order its next edit must exceed.
      localStorage.removeItem(editPrefix(key) + edit.version);
      replaced = true;
    }, version);
    if (replaced && !unsavedInbox.has(key)) {
      const visible = version ? readMessageDraft(key) : latest;
      if (visible.raw) inboxDrafts.add(key); else inboxDrafts.delete(key);
      paintDraft(key, visible);
    }
    return action?.(latest);
  });
}

function reconcileInboxEdit(key, version) {
  const generation = auth.generation;
  void withInboxDraft(key, null, version).catch(() => {
    if (generation === auth.generation) toast('An Inbox edit is saved but could not be applied. Check the draft before sending.', 'error');
  });
}

function saveInboxDraft(key, draft) {
  setDraft(key, draft);
  unsavedInbox.delete(key);
  if (draft) inboxDrafts.add(key); else inboxDrafts.delete(key);
}

function paintDraft(key, draft) {
  for (const ta of messageInputs()) {
    const state = states.get(ta);
    if (state?.key !== key) continue;
    state.displayedOrder = Math.max(state.displayedOrder ?? 0, inboxOrder(draft));
    if (draft.version && state.version === draft.version) continue;
    state.value = ta.value = draft.raw;
    state.refs = structuredClone(draft.refs);
    state.version = draft.version;
    state.restoringSlot = draft.restoringSlot;
    renderChips(state);
    closePicker(state);
    state.error.textContent = '';
    state.error.hidden = true;
  }
}

function reopenOrigin(p) {
  if (p.inbox) ui.formOpen.set(p.inbox.key, p.inbox.name);
  else if (p.inline) ui.msgOpen.add(p.sessionId);
  else return;
  render();
}

function mergedDraft(p, later) {
  // Inbox keeps the submitted version editable until delivery.
  if (p.inbox && later.raw.startsWith(p.raw) && p.refs.every(r =>
    later.refs.some(s => s.start === r.start && s.end === r.end && keyOf(s) === keyOf(r)))) return later;
  const offset = p.raw.length + 1;
  return { raw: later.raw ? `${p.raw}\n${later.raw}` : p.raw,
    refs: [...p.refs, ...later.refs.map(r => ({ ...r, start: r.start + offset, end: r.end + offset }))] };
}

function appliedTextDraft(p, later) {
  const before = p.restoring;
  const base = mergedDraft(p, before);
  // Equality also recognizes older journals and a crash just before the text checkpoint.
  if (!before.textApplied && later.raw !== base.raw) return null;
  if (before.refsApplied) return later;
  if (before.editedRefs) return { raw: later.raw, refs: before.editedRefs.filter(r => validDraftReference(later.raw, r)) };
  if (sigOf(later.refs) !== sigOf(before.refs)) return later;
  // The text is already in the box but the durable chip offsets still describe the preimage.
  return { raw: later.raw, refs: referencesAfterEdit(base.raw, later.raw, base.refs) };
}

function restoreSend(p, sessionId = p.sessionId, park = false) {
  if (p.inbox) return withInboxDraft(draftKey(p), latest => restoreDraft(p, sessionId, park, latest));
  restoreDraft(p, sessionId, park);
}

function restoreDraft(p, sessionId, park, latest) {
  const record = readSlot(p.key);
  if (!record || record.inDraft) throw new Error('The saved message changed. Check its conversation.');
  const target = sessionId ?? p.restoreTarget ?? record.restoring?.sessionId;
  if (p.sessionId === null && !target) throw new Error('No confirmed conversation for this saved message.');
  const key = draftKey(p, target);
  const checkpoint = () => localStorage.setItem(p.key, JSON.stringify(record));
  let draft;
  if (park) record.parking = true;
  if (p.inbox) {
    if (park) checkpoint();
    const later = unsavedInbox.get(key) || latest || { raw: '', refs: [] };
    const { raw, refs } = mergedDraft(p, later);
    draft = { raw, refs, version: crypto.randomUUID(), order: nextInboxOrder(inboxOrder(later), latest) };
    saveInboxDraft(key, draft);
  } else {
    const later = storedTextDraft(key);
    draft = record.restoring?.key === key && appliedTextDraft(record, later);
    if (!draft) {
      record.restoring = { key, sessionId: target, ...later, textApplied: false, refsApplied: false };
      checkpoint();
      draft = mergedDraft(p, later);
      setDraft(key, draft.raw);
    }
    if (!record.restoring.textApplied) {
      record.restoring.textApplied = true;
      checkpoint();
    }
    if (!record.restoring.refsApplied) {
      try {
        setDraft(refsDraftKey(key), draft.refs.length ? draft.refs : null);
        record.restoring.refsApplied = true;
        checkpoint();
      } catch (err) {
        paintDraft(key, { ...draft, restoringSlot: p.key });
        throw err;
      }
    }
  }
  if (park) {
    delete record.restoring;
    delete record.parking;
    localStorage.setItem(p.key, JSON.stringify({ ...record, inDraft: true }));
  }
  paintDraft(key, draft);
  reopenOrigin(p);
}

async function confirmInboxSend(p, res) {
  const key = draftKey(p);
  if (p.inbox.name === 'reply') {
    const card = p.inbox.card;
    const live = card ? (desk().needs_you || []).find((n) => n.kind === 'attention'
      && n.session_id === card.session_id
      && n.attention_generation === card.attention_generation
      && n.message === card.message
      && n.url === card.url) : null;
    if (live) ui.done.set(`replied:${p.inbox.key}`, deliveryText(res, 'Reply sent'));
    else ui.done.delete(`replied:${p.inbox.key}`);
  }
  showSend(p, deliveryText(res, 'Message sent'));
  render();
  try {
    await withInboxDraft(key, () => {
      if (!current(p) || getDraft(key)?.version !== p.inbox.version) return;
      const edit = unsavedInbox.get(key);
      if (edit && edit.version !== p.inbox.version) {
        setDraft(key, null); // Do not clear the newer in-page edit.
        return;
      }
      saveInboxDraft(key, null);
      paintDraft(key, { raw: '', refs: [] });
      if (ui.formOpen.get(p.inbox.key) === p.inbox.name) ui.formOpen.delete(p.inbox.key);
    });
  } catch {
    if (current(p)) toast('Message sent, but its Inbox draft could not be cleared.', 'error');
  }
  if (current(p)) render();
}

function copyActions(draft, id, valid, discard) {
  const text = withReferences(draft.raw, draft.refs);
  const status = h('span', { role: 'status' });
  const copy = h('button', { type: 'button', class: 'btn btn-sm', onclick: async () => {
    if (!valid()) return;
    try { await navigator.clipboard.writeText(text); status.textContent = 'Text copied.'; }
    catch { status.textContent = 'Could not copy. Select the saved text and copy it manually.'; }
  } }, 'Copy text');
  return [copy, h('textarea', { readonly: true, 'aria-label': 'Saved message and references', value: text }),
    id ? h('a', { class: 'btn btn-sm', href: `#/session/${enc(id)}` }, 'Open conversation') : null, status,
    h('button', { type: 'button', class: 'btn btn-sm', onclick: () => { if (valid()) discard(); } }, 'Discard saved copy')].filter(Boolean);
}

function showCompetingSend(p, id) {
  p.copyOnly = true;
  showSend(p, id ? sendConversationExists() : 'Delivery could not be confirmed. Check the conversation before using this saved copy.');
  p.notice.append(...copyActions(p, id, () => current(p), () => forgetSend(p)));
}

function keepFirstHomeCopy(p, id) {
  showCompetingSend(p, id);
  try {
    const record = readSlot(p.key);
    if (!record) throw new Error('Missing saved send');
    localStorage.setItem(p.key, JSON.stringify({ ...record, copyOnly: true, currentSessionId: id }));
  } catch { toast('Could not save the recovery notice. Keep this page open or copy the text now.', 'error'); }
  pollSoon();
}

// A withdrawn request must not take its later, unsent edit out of reach.
export function showWithdrawnInboxDrafts(liveNeeds) {
  const keep = new Set();
  for (const key of inboxDrafts) {
    let origin;
    try { origin = JSON.parse(key.slice('inbox-msg:'.length)); } catch { /* Report the unreadable entry below. */ }
    if (!Array.isArray(origin) || origin.length !== 3 || !origin.every(s => typeof s === 'string')) {
      unreadableInbox(key);
      continue;
    }
    const [sessionId, card] = origin;
    if (liveNeeds.get(card) === sessionId || [...sends.values()].some(p => p.inbox && draftKey(p) === key)) continue;
    const draft = readMessageDraft(key);
    if (!draft.raw) continue;
    keep.add(key);
    if (withdrawnCopies.get(key)?.version === draft.version) continue;
    withdrawnCopies.get(key)?.notice.remove();
    const generation = auth.generation;
    const valid = () => generation === auth.generation && readMessageDraft(key).version === draft.version;
    const notice = h('div', { class: 'toast', role: 'status' },
      h('span', { class: 'toast-msg' }, 'This Inbox form is no longer available. Check the conversation before sending. ',
        unsavedInbox.has(key) ? 'Copy the draft before closing this page.' : 'Its draft is saved here.'),
      copyActions(draft, sessionId, valid, () => withInboxDraft(key, () => {
        if (!valid()) return;
        if (getDraft(key)?.version === draft.version) saveInboxDraft(key, null);
        else unsavedInbox.delete(key);
        render();
      }).catch(() => toast('Could not discard the saved Inbox draft.', 'error'))));
    withdrawnCopies.set(key, { notice, version: draft.version });
    $('#pending-sends').append(notice);
  }
  for (const [key, { notice }] of withdrawnCopies) {
    if (!keep.has(key)) { notice.remove(); withdrawnCopies.delete(key); }
  }
}

async function requestSendReceipt(p, operation) {
  if (operation === 'stage') {
    const body = { text: p.text, request_id: p.id, undo: true };
    if (p.assistant) body.session_id = p.sessionId;
    return api('POST', p.assistant ? '/api/assistant/message' : `/api/sessions/${enc(p.sessionId)}/message`, body);
  }
  const path = `/api/message-intents/${enc(p.id)}`;
  if (operation !== 'cancel') return api('GET', path);
  try { return await api('DELETE', path); }
  catch (err) {
    if (p.sessionId !== null || !p.restoreTarget || !current(p) || !(err.status === 0 || err.status >= 500)) throw err;
    showSend(p, 'Checking whether the message was cancelled…');
    return api('GET', path);
  }
}

async function postSend(p, operation = 'stage') {
  if (p.posting || !current(p)) return;
  clearTimeout(p.timer);
  p.timer = null;
  p.posting = true;
  try {
    const res = await requestSendReceipt(p, operation);
    if (!current(p)) return;
    if (res.request_id !== p.id) throw new Error('The response did not identify this message.');
    if (p.restoreTarget && res.session_id !== p.restoreTarget) throw new Error('The server response identified a different conversation. Nothing was restored.');
    if (res.status === 'pending') {
      if (p.sessionId === null && !p.restoreTarget && typeof res.session_id === 'string' && res.session_id) {
        p.restoreTarget = res.session_id;
        const record = readSlot(p.key);
        if (!record) throw new Error('The saved send could not be read.');
        try { localStorage.setItem(p.key, JSON.stringify({ ...record, restoreTarget: p.restoreTarget })); }
        catch { toast('Could not save the conversation for recovery. Keep this page open until delivery is confirmed.', 'error'); }
      }
      let left = res.remaining_ms;
      if (!Number.isFinite(left)) {
        const now = Number.isFinite(res.server_now) ? res.server_now : store.desk ? serverNow() : NaN;
        if (!Number.isFinite(res.deadline) || !Number.isFinite(now)) throw new Error('The response did not include the Undo interval.');
        left = res.deadline - now;
      }
      const until = performance.now() + left;
      const waiting = 'Waiting for send confirmation…';
      const check = () => {
        if (!current(p)) return;
        if (left > 0) showSend(p, waiting);
        void postSend(p, 'status');
      };
      p.timer = setTimeout(check, left > 0 ? left : 300);
      showSend(p, left > 0 ? `Sending shortly: ${p.raw.slice(0, 100)}` : waiting,
        left > 0 ? 'Undo' : null, () => performance.now() < until ? postSend(p, 'cancel') : check());
      return;
    }
    if (res.status === 'cancelled' || res.status === 'rejected') {
      if (p.assistant && p.sessionId === null) {
        // First Home send: only this intent's receipt identifies the conversation it created.
        if (typeof res.session_id !== 'string' || !res.session_id) throw new Error('The response did not identify this conversation.');
        p.restoreTarget = res.session_id;
        await restoreSend(p, res.session_id);
        if (current(p)) pollSoon();
      } else await restoreSend(p);
      if (!current(p)) return;
      forgetSend(p);
      if (res.status === 'rejected') toast(res.reason || 'Could not deliver the message. Your text was restored.', 'error');
      return;
    }
    if (res.status !== 'sent' || !res.delivery) throw new Error('The response did not confirm delivery.');
    if (p.inbox) await confirmInboxSend(p, res);
    if (!current(p)) return;
    retireDrafts(p.sessionId, p.replaces);
    forgetSend(p);
    toast(deliveryText(res, 'Message sent'));
    void refreshSessionQueue(p.sessionId || res.session_id);
    pollSoon();
  } catch (err) {
    if (!current(p)) return;
    if (p.sessionId === null && !p.restoreTarget) {
      keepFirstHomeCopy(p, operation === 'stage' && err.code === 'CONVERSATION_CHANGED' ? err.currentSessionId : null);
      return;
    }
    if (operation === 'stage' && ([400, 403, 404, 413].includes(err.status) || ['QUEUE_FULL', 'TASK_CLOSED', 'TASK_REASSIGNED', 'CONVERSATION_CHANGED',
      'ASSISTANT_DISABLED', 'MESSAGE_ID_CONFLICT', 'APPROVAL_REQUIRED', 'APPROVAL_CONTEXT_CHANGED', 'APPROVAL_CLOSED'].includes(err.code))) {
      try {
        if (!p.uncertain) {
          await restoreSend(p);
          if (!current(p)) return;
          forgetSend(p);
        } else if (!await putBackUnconfirmed(p)) return;
      } catch (failure) {
        if (current(p)) showRecovery(p, `Could not restore the message: ${failure.message}`);
        return;
      }
      const ta = [...messageInputs()].find(el => states.get(el)?.key === draftKey(p) && el.getClientRects().length);
      if (ta) composerError(ta, err);
      else toast(QUEUE_ERROR[err.code] || err.message, 'error');
    } else {
      showRecovery(p, err.message);
    }
  } finally { p.posting = false; if (!p.timer) p.release?.(); }
}

function showRecovery(p, reason, editing = false) {
  p.uncertain = true;
  const locked = (action) => () => navigator.locks.request(p.key, { ifAvailable: true }, async (lock) => {
    if (!lock) { toast('This message is still open in another tab.'); return; }
    if (!current(p) || p.posting) return;
    const saved = readSlot(p.key);
    if (saved === undefined) return;
    if (!saved || saved.inDraft) { retireNotice(p); return; }
    if (saved.copyOnly) { showCompetingSend(p, saved.currentSessionId); return; }
    const done = new Promise((resolve) => { p.release = resolve; });
    await (saved.parking ? putBackUnconfirmed : action)(p);
    if (p.timer) await done;
  });
  if (editing) {
    showSend(p, `${reason} Saved text: ${p.raw}`, 'Put back in the message box', locked(putBackUnconfirmed));
    return;
  }
  if (p.sessionId === null && p.restoreTarget) {
    showSend(p, `${reason} Check the original send before using its text.`, 'Check send status', locked(p => postSend(p, 'status')));
    return;
  }
  showSend(p, `${reason} Delivery is unconfirmed. Retry uses the original message ID. Saved text: ${p.raw}`, 'Retry send', locked(postSend));
  p.notice.append(h('button', { type: 'button', class: 'btn btn-sm', onclick: locked(putBackUnconfirmed) }, 'Put back in the message box'));
}

export function sendWithUndo(sessionId, text, { input, inbox, onQueued } = {}) {
  const ta = input || $(sessionId ? '#sv-msg' : '#ask-input');
  const state = states.get(ta);
  if (!connectionPrefix || !navigator.locks) { toast('Cannot save a pending send on this connection. Your text was not sent.', 'error'); return false; }
  let saved;
  const replaces = [];
  const source = draftKey({ sessionId, inbox });
  try {
    for (const r of savedMessages(sessionId)) {
      if (r.copyOnly || draftKey(r) !== source) continue;
      if (r.parking) { toast('Finish putting the saved message back before sending from this box.'); return false; }
      if (inbox && !r.inDraft) { toast('This form already has a saved message. Use its Undo or recovery action.'); return false; }
      if ((r.inDraft || r.uncertain) && r.text === text) saved ||= r;
      else if (r.inDraft) replaces.push(storageId(r));
    }
  } catch { toast('Could not read saved messages. Your draft was not sent.', 'error'); return false; }
  const p = { id: saved?.id ?? (inbox && state?.version) ?? crypto.randomUUID(), sessionId, assistant: saved?.assistant ?? (!sessionId || isAssistantSession(sessionId)),
    text, raw: ta.value || text, refs: structuredClone(state?.refs || []), uncertain: !!saved, replaces };
  if (inbox) p.inbox = { ...inbox, version: state.version };
  if (ta.dataset.msgFor === sessionId) p.inline = true;
  if (saved) p.attempt = crypto.randomUUID();
  const key = connectionPrefix + storageId(p);
  if (!saved) {
    return stageSend(p, key, onQueued);
  }
  const generation = auth.generation;
  const original = ta.value;
  const previous = connectionPrefix + storageId(saved);
  void navigator.locks.request(previous, { ifAvailable: true }, (lock) => {
    if (!lock) { toast('This message is still open in another tab.'); return; }
    if (generation !== auth.generation || !ta.isConnected || ta.value !== original || (state && state.key !== source)) return;
    const savedRecord = readSlot(previous);
    if (!savedRecord?.inDraft || savedRecord.text !== text || savedRecord.sessionId !== sessionId || savedRecord.assistant !== p.assistant) {
      if (sends.has(p.id)) { toast('This message is already pending. Use its Undo or recovery action.'); return; }
      toast('This saved message changed in another tab. Check that conversation before sending.'); return;
    }
    if (stageSend(p, key, onQueued)) localStorage.removeItem(previous);
  });
  return true;
}

function stageSend(p, key, onQueued) {
  const held = new Promise((resolve) => { p.release = resolve; });
  if (p.inbox && !p.attempt) {
    // Two tabs may submit the same retained Inbox revision. Only its lock owner stages it.
    const generation = auth.generation;
    void navigator.locks.request(key, { ifAvailable: true }, lock => {
      if (generation !== auth.generation) return;
      if (!lock || readSlot(key) !== null) { toast('This message already has an Undo or recovery action.'); return; }
      if (saveStage(p, key, onQueued)) return held;
    });
    return true;
  }
  void navigator.locks.request(key, () => held);
  return saveStage(p, key, onQueued);
}

function saveStage(p, key, onQueued) {
  try { localStorage.setItem(key, JSON.stringify(p)); }
  catch { p.release(); toast('Could not save your pending message. Your draft was not sent.', 'error'); return false; }
  p.key = key;
  p.generation = auth.generation;
  sends.set(p.id, p);
  if (!p.inbox) {
    setDraft(draftKey(p), null);
    setDraft(refsDraftKey(draftKey(p)), null);
    paintDraft(draftKey(p), { raw: '', refs: [] });
  }
  showSend(p, 'Saving message for delivery…');
  void postSend(p);
  onQueued?.();
  return true;
}
const KIND_LABEL = { agent: 'Agent', project: 'Project', workflow: 'Workflow', addon: 'Add-on' };
const QUEUE_ERROR = {
  MESSAGE_ALREADY_DELIVERED: 'This message was already delivered. The queue has been refreshed; do not send it again.',
  QUEUE_ACK_UNKNOWN: 'This older message may be your answer to something still on hold. Resolve that first, then remove it. It is still queued.',
  QUEUE_STEER_UNSAFE: 'This message has to go out the way it was first sent, so it can’t be changed. It stays queued for the agent’s next turn.',
  CONVERSATION_CHANGED: 'This conversation changed before the message was sent. Your text was put back in the message box it was sent from.',
  TASK_CLOSED: 'This mission is closed. The queued message was not changed.',
  TASK_REASSIGNED: 'This mission was reassigned. The queued message belongs to the former assignment and was not changed.',
  QUEUE_FULL: 'The conversation already has 20 current queued messages. Your text is still here; wait for a slot or manage the queue.',
};
export const QUEUE_ERROR_TEXT = QUEUE_ERROR;
export const sendConversationExists = () => `A conversation with ${assistantName()} already exists. This message was not sent. Copy the saved text and references to use them there.`;

function keyOf(ref) {
  return `${ref.kind}:${ref.id}`;
}

function refsDraftKey(key) {
  return key ? `composer-refs:${key}` : '';
}

function runtimeLabel(tool) {
  return toolLabel(tool) || HARNESSES[tool] || cap(tool || 'CLI');
}

function allCandidates() {
  const d = desk();
  const candidates = [];
  for (const agent of agentList()) {
    if (!agent.archived) candidates.push({
      kind: 'agent', id: String(agent.id), label: agent.name || String(agent.id),
      detail: agent.role || '',
    });
  }
  for (const project of projectList()) {
    candidates.push({
      kind: 'project', id: String(project.id), label: project.name || project.path,
      detail: project.path || '',
    });
  }
  for (const workflow of d.workflows || []) {
    candidates.push({
      kind: 'workflow', id: String(workflow.id), label: workflow.name || workflow.id,
      detail: workflow.revision ? `Revision ${workflow.revision}` : '',
    });
  }
  for (const addon of addonList()) {
    candidates.push({
      kind: 'addon', id: String(addon.id), label: addon.name || addon.id,
      detail: addon.kind || '',
    });
  }
  return candidates.sort((a, b) => a.label.localeCompare(b.label));
}

function mentionQuery(state) {
  const before = state.ta.value.slice(0, state.ta.selectionStart);
  const match = before.match(/(?:^|\s)@([^\s@]*)$/);
  if (!match) return null;
  const at = before.length - match[1].length - 1;
  return { start: at, end: state.ta.selectionStart, query: match[1].toLocaleLowerCase() };
}

function renderChips(state) {
  const chips = state.refs.map((ref) => {
    const remove = h('button', {
      type: 'button',
      class: 'composer-chip-remove',
      'aria-label': `Remove ${ref.label} reference`,
      onclick: () => removeReference(state, ref),
    }, icon('x', 'ico-xs'));
    return h('span', {
      class: `composer-chip composer-chip-${ref.kind}`,
      dataset: { kind: ref.kind, id: ref.id, reference: keyOf(ref) },
      title: `${KIND_LABEL[ref.kind]} ${ref.id}`,
    }, `${KIND_LABEL[ref.kind]}: ${ref.label}`, remove);
  });
  state.chips.replaceChildren(...chips);
  state.chips.hidden = !chips.length;
}

function samePrefix(a, b) {
  const limit = Math.min(a.length, b.length);
  let index = 0;
  while (index < limit && a[index] === b[index]) index++;
  return index;
}

function sameSuffix(a, b, start) {
  let suffix = 0;
  const limit = Math.min(a.length, b.length) - start;
  while (suffix < limit && a[a.length - suffix - 1] === b[b.length - suffix - 1]) suffix++;
  return suffix;
}

function referencesAfterEdit(previous, next, refs) {
  const prefix = samePrefix(previous, next);
  const suffix = sameSuffix(previous, next, prefix);
  const oldEnd = previous.length - suffix;
  const newEnd = next.length - suffix;
  const delta = newEnd - oldEnd;
  return refs.flatMap(ref => {
    const start = Number(ref.start), end = Number(ref.end);
    if (end > prefix && start < oldEnd) return [];
    const shift = start >= oldEnd ? delta : 0;
    if (next.slice(start + shift, end + shift) !== `@${ref.label}`) return [];
    return [shift ? { ...ref, start: start + shift, end: end + shift } : ref];
  });
}

function reconcileReferences(state, next) {
  const previous = state.refs;
  const previousText = state.value ?? state.ta.value;
  state.refs = referencesAfterEdit(previousText, next, previous);
  state.value = next;
  const changed = state.refs.length !== previous.length || state.refs.some((r, i) => r !== previous[i]);
  if (changed || (state.restoringSlot && previousText !== next)) persistRefs(state);
  if (changed) renderChips(state);
}

function persistRefs(state) {
  if (state.key.startsWith('inbox-msg:')) return; // Stored with this edit's text and version.
  const key = refsDraftKey(state.key);
  if (!key) return;
  const slot = state.restoringSlot;
  if (!slot) { setDraft(key, state.refs.length ? state.refs : null); return; }
  // The destination may still be unwritable. Journal this edit, including an explicit unlink.
  const generation = auth.generation, origin = state.key;
  const refs = structuredClone(state.refs);
  const failed = () => {
    if (generation === auth.generation && state.key === origin) composerError(state.ta, null, draftWarning);
  };
  if (!navigator.locks) { failed(); return; }
  void navigator.locks.request(slot, () => {
    if (generation !== auth.generation || !connectionPrefix || !slot.startsWith(connectionPrefix)) return;
    const record = readSlot(slot);
    if (record === undefined) { failed(); return; }
    if (record?.restoring?.key === origin && !record.restoring.refsApplied) {
      Object.assign(record.restoring, { textApplied: true, editedRefs: refs });
      localStorage.setItem(slot, JSON.stringify(record));
    } else {
      // Another tab finished the transfer before this edit acquired its lock.
      if (state.restoringSlot === slot) state.restoringSlot = null;
      setDraft(key, refs.length ? refs : null);
    }
  }).catch(failed);
}

function closePicker(state) {
  state.match = null;
  state.options = [];
  state.active = -1;
  state.picker.hidden = true;
  state.picker.replaceChildren();
  state.ta.setAttribute('aria-expanded', 'false');
  state.ta.removeAttribute('aria-activedescendant');
}

function renderPicker(state) {
  state.picker.replaceChildren(...state.options.map((candidate, index) => {
    const id = `${state.picker.dataset.composerPicker}-option-${index}`;
    return h('li', {
      id,
      role: 'option',
      class: index === state.active ? 'active' : '',
      'aria-selected': index === state.active ? 'true' : 'false',
      dataset: { kind: candidate.kind, id: candidate.id },
      onmousedown: (event) => event.preventDefault(),
      onclick: () => selectReference(state, candidate),
    },
    h('span', { class: 'mention-kind' }, KIND_LABEL[candidate.kind]),
    h('span', { class: 'mention-label' }, candidate.label),
    candidate.detail ? h('span', { class: 'mention-detail' }, candidate.detail) : null);
  }));
  state.picker.hidden = !state.options.length;
  state.ta.setAttribute('aria-expanded', state.options.length ? 'true' : 'false');
  if (state.active >= 0 && state.options[state.active]) {
    state.ta.setAttribute('aria-activedescendant', state.picker.children[state.active].id);
  } else state.ta.removeAttribute('aria-activedescendant');
}

function updatePicker(state) {
  const match = mentionQuery(state);
  if (!match || !desk()) { closePicker(state); return; }
  const options = allCandidates().filter((candidate) => {
    const haystack = `${candidate.label} ${candidate.id} ${candidate.detail}`.toLocaleLowerCase();
    return haystack.includes(match.query);
  }).slice(0, 10);
  state.match = match;
  state.options = options;
  state.active = options.length ? Math.min(Math.max(state.active, 0), options.length - 1) : -1;
  renderPicker(state);
}

function selectReference(state, candidate) {
  const match = state.match;
  if (!match) return;
  const ref = {
    kind: candidate.kind,
    id: String(candidate.id),
    label: candidate.label,
  };
  state.refs = state.refs.filter((existing) => keyOf(existing) !== keyOf(ref)).concat(ref);
  const token = `@${ref.label}`;
  const value = state.ta.value;
  state.ta.value = `${value.slice(0, match.start)}${token} ${value.slice(match.end)}`;
  ref.start = match.start;
  ref.end = match.start + token.length;
  state.value = state.ta.value;
  const caret = match.start + token.length + 1;
  state.ta.focus();
  state.ta.setSelectionRange(caret, caret);
  state.ta.dispatchEvent(new Event('input', { bubbles: true }));
  persistRefs(state);
  renderChips(state);
  closePicker(state);
}

function removeReference(state, ref) {
  state.refs = state.refs.filter((existing) => keyOf(existing) !== keyOf(ref));
  const start = Number(ref.start);
  const end = Number(ref.end);
  if (state.ta.value.slice(start, end) === `@${ref.label}`) {
    const removeEnd = state.ta.value[end] === ' ' ? end + 1 : end;
    state.ta.value = `${state.ta.value.slice(0, start)}${state.ta.value.slice(removeEnd)}`;
    reconcileReferences(state, state.ta.value);
  }
  state.ta.dispatchEvent(new Event('input', { bubbles: true }));
  persistRefs(state);
  renderChips(state);
  closePicker(state);
  state.ta.focus();
}

let openReview = null;
function closeLegacyReview() {
  if (!openReview) return;
  const { panel, button } = openReview;
  openReview = null;
  panel.replaceChildren();
  button.setAttribute('aria-expanded', 'false');
}

function isDraftDestination(state) {
  if (!connectionPrefix || !state.ta.getClientRects().length || state.ta.disabled || state.ta.readOnly) return false;
  const sessionId = route.view === 'assistant' ? assistantSessionId() : route.id;
  return (route.view === 'assistant' || route.view === 'session') &&
    state.key === (sessionId ? `msg:${sessionId}` : 'ask');
}

async function copyLegacyText(review, value, status) {
  const { state, key } = review;
  if (openReview !== review || review.generation !== auth.generation || key !== state.key || !isDraftDestination(state)) return;
  try {
    await navigator.clipboard.writeText(value);
    status.textContent = 'Text copied.';
  } catch {
    status.textContent = 'Could not copy to the clipboard. Select the earlier draft text and copy it manually.';
  }
}

function addLegacyReview(state) {
  const panel = h('div', { id: `${state.ta.id}-earlier-drafts` });
  const button = h('button', { type: 'button', class: 'btn btn-sm', 'aria-controls': panel.id,
    'aria-expanded': 'false', onclick: () => {
      const alreadyOpen = openReview?.panel === panel;
      closeLegacyReview();
      if (alreadyOpen || !isDraftDestination(state)) return;
      const review = { state, key: state.key, generation: auth.generation, panel, button };
      openReview = review;
      button.setAttribute('aria-expanded', 'true');
      const drafts = readLegacyMessageDrafts();
      if (drafts.length) panel.append(h('p', null,
        'Copy the text, then paste it into the conversation you choose. Select any references again there. Nothing is sent.'));
      for (const draft of drafts) {
        const status = h('p', { role: 'status' });
        panel.append(h('textarea', { readonly: true, 'aria-label': 'Earlier draft text', value: draft.value }),
          ...draft.refs.map(r => h('p', { class: 'queued-text' }, `${KIND_LABEL[r.kind]}: ${r.label} (${r.id})`)),
          h('button', { type: 'button', class: 'btn btn-sm', onclick: () => copyLegacyText(review, draft.value, status) }, 'Copy text'), status);
      }
      if (drafts.length < legacyMessageDraftCount()) panel.append(h('p', null, 'Some earlier drafts could not be read. They were kept.'));
    } }, 'Review earlier drafts');
  state.wrap.append(h('div', null, h('p', null,
    'Earlier drafts on this device may belong to a different connection. Review them only if they are yours.'), button, panel));
}

function syncKey(state, key) {
  if (state.key === key) return;
  if (openReview?.state === state) closeLegacyReview();
  state.key = key || '';
  const message = state.key.startsWith('msg:') || state.key.startsWith('inbox-msg:') || state.key === 'ask';
  const draft = message ? readMessageDraft(state.key) : null;
  if (draft) state.ta.value = draft.raw;
  state.version = draft?.version;
  state.displayedOrder = inboxOrder(draft);
  state.restoringSlot = draft?.restoringSlot;
  const saved = draft ? draft.refs : getDraft(refsDraftKey(state.key));
  state.refs = Array.isArray(saved)
    ? saved.filter((ref) => ref && KIND_LABEL[ref.kind] && String(ref.id) && String(ref.label))
    : [];
  state.value = state.ta.value;
  state.refs = state.refs.filter((ref) => {
    const start = Number(ref.start);
    const end = Number(ref.end);
    return Number.isInteger(start) && Number.isInteger(end) && state.value.slice(start, end) === `@${ref.label}`;
  });
  renderChips(state);
  closePicker(state);
  state.error.textContent = unsavedInbox.get(key)?.saveFailed ? draftWarning : '';
  state.error.hidden = !state.error.textContent;
}

function enhanceTextarea(ta, key, mount = 'before') {
  if (!ta || states.has(ta)) return states.get(ta);
  const wrap = h('div', { class: 'composer-input-wrap' });
  ta.before(wrap);
  wrap.appendChild(ta);
  const chips = h('div', {
    class: 'composer-refs',
    dataset: { composerRefs: ta.id },
    hidden: true,
    'aria-label': 'Referenced agents, projects, workflows and add-ons',
  });
  const picker = h('ul', {
    class: 'mention-picker',
    role: 'listbox',
    id: `${ta.id}-mention-list`,
    dataset: { composerPicker: ta.id },
    hidden: true,
    'aria-label': 'Reference suggestions',
  });
  const error = h('p', {
    class: 'composer-error',
    dataset: { composerError: ta.id },
    role: 'status',
    'aria-live': 'polite',
    hidden: true,
  });
  ta.setAttribute('role', 'combobox');
  ta.setAttribute('aria-autocomplete', 'list');
  ta.setAttribute('aria-controls', picker.id);
  ta.setAttribute('aria-expanded', 'false');
  if (mount === 'new') {
    wrap.append(chips, picker, error);
  } else wrap.append(chips, picker, error);
  const state = {
    ta, wrap, chips, picker, error, refs: [], key: '', match: null, options: [], active: -1,
    value: ta.value, blurTimer: 0,
  };
  states.set(ta, state);
  syncKey(state, key);
  ta.addEventListener('input', () => {
    reconcileReferences(state, ta.value);
    state.active = -1;
    updatePicker(state);
  });
  ta.addEventListener('click', () => updatePicker(state));
  ta.addEventListener('keyup', (event) => {
    if (!['ArrowUp', 'ArrowDown', 'Enter', 'Escape'].includes(event.key)) updatePicker(state);
  });
  ta.addEventListener('keydown', (event) => {
    if (!state.options.length || state.picker.hidden) return;
    if (event.key === 'ArrowDown') {
      event.preventDefault();
      state.active = (state.active + 1) % state.options.length;
      renderPicker(state);
    } else if (event.key === 'ArrowUp') {
      event.preventDefault();
      state.active = (state.active - 1 + state.options.length) % state.options.length;
      renderPicker(state);
    } else if (event.key === 'Enter' && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      event.stopImmediatePropagation();
      selectReference(state, state.options[state.active < 0 ? 0 : state.active]);
    } else if (event.key === 'Escape') {
      event.preventDefault();
      closePicker(state);
    }
  }, true);
  ta.addEventListener('focus', () => clearTimeout(state.blurTimer));
  ta.addEventListener('blur', () => {
    clearTimeout(state.blurTimer);
    state.blurTimer = setTimeout(() => {
      if (document.activeElement !== ta) closePicker(state);
    }, 0);
  });
  return state;
}

export function enhanceMessageInput(ta, key) {
  ta.id = `message-${crypto.randomUUID()}`;
  ta.dataset.messageDraft = key;
  const state = enhanceTextarea(ta, key);
  ta.addEventListener('input', () => {
    if (key.startsWith('inbox-msg:')) {
      const draft = { raw: ta.value, refs: structuredClone(state.refs), version: crypto.randomUUID(),
        previous: state.version ?? null, baseOrder: state.displayedOrder };
      state.version = draft.version;
      inboxDrafts.add(key);
      try {
        if (!connectionPrefix) throw new Error('No draft connection.');
        // Journal immediately for reload; only the origin lock holder can number or retire this edit.
        localStorage.setItem(editPrefix(key) + draft.version, JSON.stringify(draft));
        unsavedInbox.delete(key);
        if (state.error.textContent === draftWarning) { state.error.textContent = ''; state.error.hidden = true; }
        reconcileInboxEdit(key, draft.version);
      } catch {
        draft.saveFailed = true;
        unsavedInbox.set(key, draft);
        composerError(ta, null, draftWarning);
      }
    } else setDraft(key, ta.value);
  });
}

export async function connectPendingSends() {
  closeLegacyReview();
  selectMessageDraftScope('');
  for (const ta of messageInputs()) {
    ta.value = '';
    const state = states.get(ta);
    if (state) { state.value = ''; state.refs = []; state.version = undefined; state.displayedOrder = 0; renderChips(state); closePicker(state); }
  }
  for (const p of sends.values()) { clearTimeout(p.timer); p.release?.(); p.notice?.remove(); }
  sends.clear();
  for (const { notice } of withdrawnCopies.values()) notice.remove();
  withdrawnCopies.clear();
  inboxDrafts.clear();
  unsavedInbox.clear();
  // Compute the new prefix into a local first: only assign connectionPrefix
  // once the new connection is confirmed below, so an aborted or racing
  // call cannot strand a working prefix as ''.
  if (!isSignedIn()) { connectionPrefix = ''; return; }
  const generation = auth.generation, token = auth.token, cookie = auth.cookie;
  const scopeSeed = token || (cookie ? `cookie:${location.origin}` : 'mock');
  const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(scopeSeed));
  if (generation !== auth.generation || token !== auth.token || cookie !== auth.cookie) return;
  const prefix = sendPrefix + Array.from(new Uint8Array(hash), (n) => n.toString(16).padStart(2, '0')).join('') + '.';
  connectionPrefix = prefix;
  selectMessageDraftScope(prefix.slice(sendPrefix.length,-1));
  const connected = () => generation === auth.generation && token === auth.token && cookie === auth.cookie && prefix === connectionPrefix;
  let keys;
  try { keys = Object.keys(localStorage); }
  catch { connectionPrefix = ''; toast('Browser storage is unavailable. Pending messages cannot be saved or recovered.', 'error'); return; }
  for (const ta of messageInputs()) {
    const state = states.get(ta);
    const key = state?.key || (ta.id === 'ask-input' ? 'ask' : '');
    if (key) {
      ta.value = readMessageDraft(key).raw;
      if (state) { state.key = ''; syncKey(state,key); }
    }
  }
  if (keys.some((k) => k.startsWith(sendPrefix) && !k.startsWith(prefix))) toast('Saved sends exist for another connection. Open its original operator link to recover them.');
  const edits = new Set();
  for (const name of keys.map(scopedDraftName).filter(n => n.startsWith('inbox-msg:'))) {
    const origin = editOrigin(name);
    inboxDrafts.add(origin || name);
    if (origin) edits.add(origin);
  }
  for (const origin of edits) reconcileInboxEdit(origin);
  for (const key of keys.filter((k) => k.startsWith(prefix))) {
    try {
      if (!connected()) return;
      const held = await navigator.locks?.query?.().then((s) => (s.held || []).some((l) => l.name === key), () => false);
      if (!connected()) return;
      const p = readSlot(key, prefix);
      if (!p || p.inDraft || sends.has(p.id)) continue;
      p.generation = generation;
      p.key = key;
      sends.set(p.id, p);
      if (p.copyOnly) { showCompetingSend(p, p.currentSessionId); continue; }
      if (p.inbox) reopenOrigin(p);
      if (navigator.locks) {
        if (held) showSend(p,'Another tab has this message open. Its Undo or recovery action stays there.');
        void navigator.locks.request(key, async () => {
          if (!connected() || !current(p)) return;
          const record = readSlot(key,prefix);
          if (!record || record.inDraft) { retireNotice(p); return; }
          if (record.copyOnly) { showCompetingSend(p, record.currentSessionId); return; }
          if (record.restoreTarget) p.restoreTarget = record.restoreTarget;
          if (record.parking) { showRecovery(p, 'The draft was not completely restored.', true); return; }
          const done = new Promise((resolve) => { p.release = resolve; });
          await postSend(p,'status');
          await done;
        });
      } else showSend(p,'This browser cannot safely recover a saved send. Check its conversation in a browser with tab locking.');
    } catch { if (connected()) toast('A saved message could not be checked. Its delivery is unconfirmed.', 'error'); }
  }
  if (connected() && inboxDrafts.size) render();
}

export function setupComposers() {
  void connectPendingSends();
  document.addEventListener('input', ({ target }) => {
    if (target.value !== '') return;
    const key = states.get(target)?.key;
    const sessionId = target.dataset.msgFor ?? (key?.startsWith('msg:') ? key.slice(4) : key === 'ask' ? null : target.dataset.inboxSession);
    if (sessionId === undefined) return;
    const parked = [...savedMessages(sessionId)].filter((r) => r.inDraft && draftKey(r) === key);
    retireDrafts(sessionId, parked.map(storageId));
  });
  window.addEventListener('storage', (event) => {
    const storageName = scopedDraftName(event.key);
    const name = editOrigin(storageName) || storageName;
    if (name.startsWith('inbox-msg:')) {
      const draft = readMessageDraft(name);
      if (draft.raw) inboxDrafts.add(name); else inboxDrafts.delete(name);
      if (!unsavedInbox.has(name)) paintDraft(name, draft);
      render();
      return;
    }
    if (!connectionPrefix || !event.key?.startsWith(connectionPrefix)) return;
    const p = sends.get(event.key.slice(connectionPrefix.length).split(':')[0]);
    if (!p || p.key !== event.key || p.posting) return;
    const saved = readSlot(event.key);
    if (saved === null || saved?.inDraft) retireNotice(p);
  });
  const ask = enhanceTextarea($('#ask-input'), 'ask');
  const message = enhanceTextarea($('#sv-msg'), '');
  if (legacyMessageDraftCount()) {
    addLegacyReview(ask);
    addLegacyReview(message);
    window.addEventListener('hashchange', closeLegacyReview);
    window.addEventListener('pagehide', closeLegacyReview);
    // Assistant can switch from a first message to a standing conversation during a desk refresh.
    new MutationObserver(() => {
      if (openReview && !isDraftDestination(openReview.state)) closeLegacyReview();
    }).observe($('#sec-ask'), { attributes: true, attributeFilter: ['hidden'] });
  }
  enhanceTextarea($('#nw-brief'), 'new-work');
}

export function syncSessionComposer(session, agent, applyQueueSnapshot) {
  const ta = $('#sv-msg');
  const state = states.get(ta);
  if (state) syncKey(state, session?.id ? `msg:${session.id}` : '');
  if (session?.id) {
    const queue = queueState(session.id);
    queue.caption = `Waiting for ${agent}'s next step`;
    queue.applySnapshot = applyQueueSnapshot;
    if (queue.authorityPollSeq != null && store.deskPollSeq <= queue.authorityPollSeq) {
      session = { ...session, queued_messages: queue.queue };
    } else if (queue.authorityPollSeq != null) {
      queue.authorityPollSeq = null;
    }
  }
  renderSessionRuntime(session, agent);
  renderSessionQueue(session);
}

export function syncNewWorkComposer(key = 'new-work') {
  const state = states.get($('#nw-brief'));
  if (state) syncKey(state, key);
}

export function composeText(ta) {
  const state = states.get(ta);
  if (state) reconcileReferences(state, ta.value);
  return withReferences(ta.value.trim(), state?.refs || []);
}

function withReferences(text, refs) {
  const references = refs
    .map((ref) => `${ref.kind}:${ref.id} "${ref.label}"`)
    .filter((reference) => !text.includes(reference))
    .join(', ');
  if (!references) return text;
  return `${text}\n\nReferences: ${references}`;
}

export function clearComposer(ta) {
  const state = states.get(ta);
  if (!state) return;
  state.refs = [];
  persistRefs(state);
  renderChips(state);
  closePicker(state);
  state.error.textContent = '';
  state.error.hidden = true;
}

// A late response may finish a draft that is no longer mounted in the shared composer.
export function clearComposerRefs(key) {
  const refsKey = refsDraftKey(key);
  if (refsKey) setDraft(refsKey, null);
}

export function composerError(ta, err, override) {
  const state = states.get(ta);
  if (!state) return;
  const message = override || QUEUE_ERROR[err?.code] || err?.message || 'Delivery could not be confirmed. Check the conversation before sending again.';
  state.error.textContent = message;
  state.error.hidden = false;
}

function pill(label, value, cls = '') {
  return h('span', {
    class: `runtime-pill ${cls}`.trim(),
    title: label,
  }, value);
}

// A configured name is enough for direct connections. Never echo URLs or command lines.
function cliName(path, fallback) {
  if (!path || /:\/\/|\s/.test(path)) return fallback;
  const file = path.split(/[\\/]/).pop();
  return /^[\w.+-]+$/.test(file) ? file : fallback;
}

export function runtimeDestination(runtime, tool) {
  const { name, driver, config = {} } = runtime || {};
  if (driver === 'opencode-server') return [name, 'OpenCode Server (dispatch-only)'];
  if (driver === 'relay') {
    const cli = config.cli ? cliName(config.cli, 'Relay CLI') : 'No CLI configured';
    const machine = (desk().machine_choices || []).find((m) => m.id === config.machine_id);
    const target = machine ? `${machine.name} (${machine.id})` : config.machine_id || name;
    const dispatch = runtime.capabilities?.dispatch_only ?? config.worker_tools === false;
    return [target, dispatch ? `${cli} (dispatch-only)` : cli];
  }
  if (driver === 'custom-acp') return ['Krino host', cliName(config.executable, 'Custom ACP')];
  if (['agency', 'copilot', 'opencode-acp'].includes(driver)) {
    const harness = HARNESSES[driver];
    return ['Krino host', runtime.builtin || name === harness ? name : `${name} · ${harness}`];
  }
  return ['Unknown machine', runtimeLabel(tool)];
}

// The composer pill names the agent and permission; its popover shows the runtime and model actually configured.
// The runtime cannot change for this conversation, so a change applies to future work.
export function renderSessionRuntime(session, agent = '') {
  const form = $('#sv-composer');
  if (!form) return;
  const trigger = $('#sv-pill', form);
  const box = $('[data-runtime-pills]', form);
  if (!session) { trigger.hidden = true; box.replaceChildren(); return; }
  trigger.hidden = false;
  const permission = permLabel(session.permissions || 'guarded');
  const agentName = agent || session.agent_name || runtimeLabel(session.tool);
  const model = session.model ? resolveModelSpec(session.model, '', '', runtimeTiers(session.tool)).text : 'default model';
  const label = `${agentName} · ${permission}`;
  if (trigger.textContent !== `${label} ▾`) trigger.textContent = `${label} ▾`;
  trigger.title = `${runtimeLabel(session.tool)} · ${model} · ${permission}`;
  const row = (name, value) => h('div', { class: 'composer-pop-row' }, h('span', { class: 'muted' }, name), h('span', null, value));
  box.replaceChildren(
    row('Agent', agentName),
    row('CLI', runtimeLabel(session.tool)),
    row('Model', model),
    row('Permission', permission),
    h('p', { class: 'hint' }, 'Changes apply to future work. This conversation keeps its runtime.'),
    h('button', { type: 'button', class: 'btn btn-sm', onclick: () => $('#btn-new')?.click() }, 'Change for future work…'));
}

export function renderNewWorkRuntime({ runtime, tool, model, permissions, permissionLabel = permLabel(permissions) }, box = $('#new-form [data-runtime-pills]')) {
  const [machine, cli] = runtimeDestination(runtime, tool);
  const label = model.model || (model.ok ? 'CLI default' : 'Check model');
  if (!setSig(box, sigOf(machine, cli, label, permissionLabel))) return;
  box.replaceChildren(
    h('div', null, h('strong', { title: 'CLI' }, cli), ' · ', h('span', { title: 'Machine' }, machine)),
    h('div', { class: 'hint' }, label, ' · ', h('span', { title: 'Requested permissions' }, permissionLabel)));
}

function queueState(sessionId) {
  if (!queueStates.has(sessionId)) queueStates.set(sessionId, {
    editing: null, drafts: new Map(), conflicts: new Map(), queue: [], sig: '', applySnapshot: null,
    authorityPollSeq: null, readSeq: 0,
  });
  return queueStates.get(sessionId);
}

function queueTray() {
  const form = $('#sv-composer');
  let tray = $('#sv-queued');
  if (!form) return null;
  if (!tray) {
    tray = h('section', {
      id: 'sv-queued',
      class: 'queued-tray',
      'aria-labelledby': 'sv-queued-heading',
      hidden: true,
    });
    form.before(tray);
  }
  return tray;
}

async function refreshQueue(sessionId, state) {
  const seq = ++state.readSeq;
  state.authorityPollSeq = store.deskPollSeq;
  try {
    const detail = await api('GET', `/api/sessions/${enc(sessionId)}`);
    if (seq !== state.readSeq) return;
    const queue = detail.session?.queued_messages || [];
    state.queue = queue;
    state.applySnapshot?.(detail.session || { id: sessionId, queued_messages: queue });
    if ($('#sv-queued')?.dataset.sessionId === sessionId) {
      renderSessionQueue({ id: sessionId, queued_messages: queue }, true);
    }
  } catch (err) {
    if (seq !== state.readSeq) return;
    const id = state.editing;
    if (id) state.conflicts.set(id, err.message || 'The queue could not be refreshed. Your pending write was not replayed.');
    if ($('#sv-queued')?.dataset.sessionId === sessionId) {
      renderSessionQueue({ id: sessionId, queued_messages: state.queue }, true);
    }
  } finally {
    pollSoon();
  }
}

export async function refreshSessionQueue(sessionId) {
  if (!sessionId) return;
  await refreshQueue(sessionId, queueState(sessionId));
}

function queueMessage(sessionId, state, item) {
  const busy = state.drafts.has(String(item.id));
  const error = state.conflicts.has(String(item.id))
    ? h('p', { class: 'queue-conflict', role: 'status' }, state.conflicts.get(String(item.id)))
    : null;
  const actions = [
    h('button', { type: 'button', class: 'btn btn-ghost btn-xs', dataset: { queueAction: 'steer' } }, 'Send next'),
    h('button', { type: 'button', class: 'btn btn-ghost btn-xs', dataset: { queueAction: 'interrupt' } }, 'Interrupt and send'),
    h('button', { type: 'button', class: 'btn btn-ghost btn-xs', dataset: { queueAction: 'edit' } }, 'Edit'),
    h('button', { type: 'button', class: 'btn btn-ghost btn-xs btn-danger', dataset: { queueAction: 'remove' } }, icon('trash', 'ico-xs'), 'Remove'),
  ];
  let editor = null;
  if (busy) {
    const value = state.drafts.get(String(item.id)) ?? item.text ?? '';
    editor = h('textarea', { rows: 2, 'aria-label': 'Edit queued message', value });
    editor.addEventListener('input', () => state.drafts.set(String(item.id), editor.value));
    actions.splice(0, actions.length,
      h('button', { type: 'button', class: 'btn btn-primary btn-xs', dataset: { queueAction: 'save' } }, 'Save edit'),
      h('button', { type: 'button', class: 'btn btn-ghost btn-xs', dataset: { queueAction: 'cancel' } }, 'Cancel'));
  }
  const box = h('article', { class: 'queued-message', dataset: { queueId: item.id } },
    h('p', { class: 'queued-text' }, item.text || ''),
    editor,
    h('div', { class: 'queued-actions' }, actions),
    error);
  box.addEventListener('click', (event) => {
    const button = event.target.closest('button[data-queue-action]');
    if (!button || button.disabled) return;
    void queueAction(sessionId, state, item, button, button.dataset.queueAction);
  });
  return box;
}

async function queueAction(sessionId, state, item, button, action) {
  if (action === 'edit') {
    state.editing = String(item.id);
    state.drafts.set(String(item.id), item.text || '');
    state.conflicts.delete(String(item.id));
    renderSessionQueue({ id: sessionId, queued_messages: state.queue }, true);
    return;
  }
  if (action === 'cancel') {
    state.drafts.delete(String(item.id));
    if (state.editing === String(item.id)) state.editing = null;
    state.conflicts.delete(String(item.id));
    renderSessionQueue({ id: sessionId, queued_messages: state.queue }, true);
    return;
  }
  const endpoint = action === 'save' ? 'edit' : action === 'remove' ? 'remove' : 'steer';
  const body = action === 'save'
    ? { id: item.id, text: state.drafts.get(String(item.id))?.trim() || '' }
    : action === 'steer'
      ? { id: item.id, interrupt: false }
      : action === 'interrupt'
        ? { id: item.id, interrupt: true }
        : { id: item.id };
  if (action === 'save' && !body.text) {
    state.conflicts.set(String(item.id), 'Enter message text before saving this queued edit.');
    renderSessionQueue({ id: sessionId, queued_messages: state.queue }, true);
    return;
  }
  state.conflicts.delete(String(item.id));
  const result = await act(
    button,
    () => api('POST', `/api/sessions/${enc(sessionId)}/queue/${endpoint}`, body),
    action === 'interrupt' ? (r) => r.interrupted === true ? 'Stopping the turn and steering this message next' :
      r.interrupted === false ? 'Message promoted; no matching turn was interrupted' : 'Message promoted; interrupt status unavailable' :
      action === 'steer' ? 'Message moved to the front of the queue' :
        action === 'edit' || action === 'save' ? 'Queued message updated' : 'Queued message removed',
    (err) => {
      state.conflicts.set(String(item.id), QUEUE_ERROR[err.code] || err.message || 'The queue action did not complete.');
    },
  );
  if (result) {
    state.drafts.delete(String(item.id));
    if (state.editing === String(item.id)) state.editing = null;
    state.conflicts.delete(String(item.id));
  }
  await refreshQueue(sessionId, state);
}

export function renderSessionQueue(session, force = false) {
  const tray = queueTray();
  if (!tray || !session?.id) return;
  const state = queueState(session.id);
  const queue = Array.isArray(session.queued_messages) ? session.queued_messages : [];
  state.queue = queue;
  const ids = new Set(queue.map((item) => String(item.id)));
  const orphanIds = [...state.drafts.keys()].filter((id) => !ids.has(id));
  const sig = sigOf(queue, state.caption, state.editing, [...state.conflicts], [...state.drafts]);
  if (!force && state.sig === sig && tray.dataset.sessionId === session.id) return;
  state.sig = sig;
  tray.dataset.sessionId = session.id;
  tray.hidden = !queue.length && !orphanIds.length;
  tray.replaceChildren(
    h('div', { class: 'queued-head' },
      h('div', null, icon('clock', 'ico-sm'), h('h2', { id: 'sv-queued-heading' }, state.caption)),
      h('span', { class: 'queued-count' }, String(queue.length))),
    ...queue.map((item) => queueMessage(session.id, state, item)),
    ...orphanIds.map((id) => queueOrphan(session.id, state, id)),
  );
}

function queueOrphan(sessionId, state, itemId) {
  const editor = h('textarea', {
    rows: 2,
    'aria-label': 'Recover unsaved queued message text',
    value: state.drafts.get(itemId) || '',
  });
  editor.addEventListener('input', () => state.drafts.set(itemId, editor.value));
  const actions = h('div', { class: 'queued-actions' },
    h('button', {
      type: 'button', class: 'btn btn-ghost btn-xs',
      onclick: () => {
        const composer = $('#sv-msg');
        if (!composer) return;
        composer.value = composer.value
          ? `${composer.value}\n${editor.value}`
          : editor.value;
        composer.dispatchEvent(new Event('input', { bubbles: true }));
        composer.focus();
      },
    }, 'Copy to composer'),
    h('button', {
      type: 'button', class: 'btn btn-ghost btn-xs btn-danger',
      onclick: () => {
        state.drafts.delete(itemId);
        if (state.editing === itemId) state.editing = null;
        state.conflicts.delete(itemId);
        renderSessionQueue({ id: sessionId, queued_messages: state.queue }, true);
      },
    }, 'Discard draft'));
  return h('article', {
    class: 'queued-message queued-orphan',
    dataset: { queueDraft: itemId },
  },
  h('p', { class: 'queue-conflict', role: 'status' },
    state.conflicts.get(itemId) || 'This old queue item changed or left the tray. Its unsaved text is preserved here.'),
  h('p', { class: 'queued-text' }, 'The old queue item changed or left the tray; this draft is not attached to a new key.'),
  editor,
  actions);
}
