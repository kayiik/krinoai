// The one copy table: engineering wording in the comment, manager wording as the value.
// Every screen that produces one of these strings takes it from here.

// Status vocabulary: the only words a status pill may show.
export const STATUS = {
  needs: 'Needs you',
  working: 'Working',
  queued: 'Queued',
  blocked: 'Blocked',
  review: 'Ready for review',
  planned: 'Planned',
  failed: 'Failed',
  accepted: 'Accepted',
  cancelled: 'Cancelled',
};

export const COPY = {
  // "Turn failed" / "Exited with code 1"
  failed: 'Couldn’t finish',
  // With only an exit code on record, no cause is invented; the real error sits under Details.
  stoppedEarly: 'The agent stopped before finishing',
  // "Intended result" / "Done when"
  goal: 'Goal',
  // "Mission prompt"
  originalRequest: 'Original request',
  // "Not started" / "Ready. It has not been started."
  planned: STATUS.planned,
  details: 'Details',
  // Raw audit rows stay stored; the timeline shows an identical consecutive row once with a count.
  repeatedEvent: 'The same event was recorded more than once',
};

// Refusals from the GitHub Projects board, item link and Result field endpoints, keyed by the code the
// server returns. The screen shows the sentence; the code stays under Details. tests/dom_workbench.py
// (GitHubProjectsSetupTests) checks that every code the backend returns has an entry here.
export const REFUSAL = {
  BOARD_ACCESS_DENIED: 'This connection can’t write to that board. Ask the board owner for write access or choose another connection.',
  BOARD_NOT_MAPPED: 'This connection isn’t linked to a board yet. Choose a board for it first.',
  BOARD_REVERIFY_REQUIRED: 'The connection’s sign-in changed. Test the connection to confirm its account and board.',
  BOARD_NOT_FOUND: 'This connection can’t read that board. Check that it still exists and that the connection can see it.',
  BOARD_OUT_OF_BOUNDS: 'That board or item isn’t the one this connection is linked to. Choose it from the linked board.',
  BOARD_ITEM_NOT_FOUND: 'GitHub has no item with that id. Check the item and try again.',
  CONNECTION_ACCOUNT_MISMATCH: 'The GitHub account signed in here isn’t the one this connection was set up for. Sign in with that account or connect again.',
  CONNECTION_IDENTITY_UNBOUND: 'This connection hasn’t confirmed its GitHub account yet. Test the connection first.',
  CONNECTION_CREDENTIAL_CHANGED: 'The connection’s sign-in changed while Krino was checking it. Try again.',
  CONNECTION_NOT_GRANTED: 'This connection is suspended, so it can’t be used right now.',
  CONNECTION_REVOKED: 'This connection was revoked. Connect GitHub again to use it.',
  CONNECTION_NOT_FOUND: 'That connection no longer exists. Choose another one.',
  CONNECTION_EXISTS: 'This GitHub account is already connected in this project.',
  CONNECTION_SCOPE_DENIED: 'This connection isn’t allowed to do that. Check its permissions.',
  GITHUB_UNAVAILABLE: 'GitHub didn’t answer as expected. Try again in a moment.',
  GITHUB_UNAUTHORIZED: 'GitHub no longer accepts this connection’s sign-in. Test the connection or connect GitHub again.',
  TRACKER_BINDING_CHANGED: 'The board or connection changed after it was checked. Check it again before saving.',
  TRACKER_CLAIM_LOST: 'Another update to this item is already running. Wait for it to finish, then try again.',
  TRACKER_FIELD_CONFLICT: 'The Result field was changed on GitHub, so Krino didn’t overwrite it. Restore or clear it on GitHub, then retry.',
  TRACKER_FIELD_NOT_FOUND: 'That field isn’t on the linked board. Pick a field from the board’s list.',
  TRACKER_FIELD_NOT_TEXT: 'The Result field has to be a plain text field, not Status. Pick a different field.',
  TRACKER_ITEM_TAKEN: 'Another task already tracks that GitHub item. Choose a different item.',
  TRACKER_LINK_LOCKED: 'This task already has a GitHub update in progress, so its item can’t change.',
  TRACKER_NOTHING_TO_RETRY: 'There is no GitHub update to retry for this task.',
  TRACKER_READBACK_MISMATCH: 'GitHub saved the update, but the field doesn’t show the expected text. Check the field on GitHub, then retry.',
  TRACKER_SUPERSEDED: 'A newer result replaced this one, so this GitHub update was skipped.',
  TRACKER_WORKSPACE_MISMATCH: 'That connection belongs to a different project. Choose a connection from this project.',
  BAD_REQUEST: 'Something in the request isn’t valid. Check the id and try again.',
  NOT_FOUND: 'That item, board or connection no longer exists. Refresh the page and choose it again.',
  UNAUTHORIZED: 'Sign in again with your Krino access code to continue.',
  FORBIDDEN: 'Krino only answers requests from its own page on this computer. Open Krino from there and try again.',
};

export const REFUSAL_FALLBACK = 'Krino couldn’t complete this. Try again, or check the connection.';

// The manager's sentence for an API error. Never the raw code.
export const refusalSentence = (err) => REFUSAL[err?.code] || REFUSAL_FALLBACK;

// Settings wording shown by the CLI and advanced screens.
export const SETTINGS_COPY = {
  // "Technical details" disclosure label on settings rows
  details: 'Details',
  // When no executable was configured, the CLI is found on the PATH
  autoDetected: 'found automatically on this computer',
  // Shown before a CLI has been tested
  notTestedClick: 'Not tested yet. Click Test to verify.',
  notTestedFetch: 'Not tested yet. Click Test to fetch models.',
};

export const ITEM = {
  manage: 'Manage this item',
  openConversation: 'Open the current conversation',
  start: 'Start',
  review: 'Review and decide in the Inbox',
  menu: 'More actions',
  // "Attempt 2 (retry)" / "run 102 re-queued with note"
  attempt: (n) => `Attempt ${n}`,
  reopenedWith: (n, direction) => `Attempt ${n} · reopened with: “${direction}”`,
  reopened: (n) => `Attempt ${n} · reopened`,
  reopenedWorking: 'Reopened. Working on a new result.',
  reopenedDraft: 'Reopened. The new result is a draft until you accept it.',
  earlierOnRecord: 'The earlier accepted result stays on record',
  draftChip: 'Draft',
};
