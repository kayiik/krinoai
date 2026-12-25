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
};
