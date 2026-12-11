// Back and forward for the metarecord-detail panel: the records it has shown,
// walked as a browser walks its pages — the panel's history of `history:prev
// self` and `history:next self` (doc "metarecord-detail panel").
//
// The panel does not own its selection — `selected_metarecord` is a workspace
// variable any panel may move (a ref click here, a row in metarecord-list, a
// script). So the history is fed from the one place that sees every move, the
// panel's `selected_metarecord` listener, and `back()` / `forward()` move the
// same variable again. That round trip comes back through the listener, which
// is why the step they produce must not itself be recorded as a new visit —
// otherwise back would drop everything ahead, and bounce between the last two
// records forever.

/** The identity a selection carries (`{uuid, repo}`), or null for none.
 *  @typedef {{uuid: string, repo: string}|null} Selection */

/** @param {Selection} a @param {Selection} b */
function same(a, b) {
  if (a === null || b === null) return a === b;
  return a.uuid === b.uuid && a.repo === b.repo;
}

/**
 * @param {{limit?: number}} [options] how many records to keep (oldest dropped)
 */
export function createNavHistory({ limit = 50 } = {}) {
  /** @type {{uuid: string, repo: string}[]} the records shown, oldest first */
  let entries = [];
  // Where the panel stands in `entries`.
  let index = -1;
  // False while nothing is selected (a deleted record): back then returns to
  // the record left, which is `entries[index]` itself.
  let onEntry = false;
  /** @type {number|null} the index a `back()` / `forward()` is moving to,
   *  until the `record()` its own move triggers. */
  let pending = null;

  /** @param {number} at @returns {Selection} */
  function moveTo(at) {
    pending = at;
    return entries[at] ?? null;
  }

  return {
    /** Records a move of the selection from `previous` to `next`.
     *  @param {Selection} previous @param {Selection} next */
    record(previous, next) {
      if (pending !== null) {
        index = pending;
        onEntry = true;
        pending = null;
        return;
      }
      if (same(previous, next)) return; // a re-selection, not a move
      // The record shown before the first move recorded (the panel's first).
      if (index === -1 && previous !== null) {
        entries = [previous];
        index = 0;
        onEntry = true;
      }
      if (next === null) {
        onEntry = false; // a cleared selection is no place to come back to
        return;
      }
      entries = [...entries.slice(0, index + 1), next].slice(-limit);
      index = entries.length - 1;
      onEntry = true;
    },

    /** The record to go back to, or null when there is none. The caller is
     *  expected to actually move the selection there.
     *  @returns {Selection} */
    back() {
      if (!onEntry && index >= 0) return moveTo(index);
      if (index <= 0) return null;
      return moveTo(index - 1);
    },

    /** The record to go forward to, once gone back, or null.
     *  @returns {Selection} */
    forward() {
      if (!onEntry || index >= entries.length - 1) return null;
      return moveTo(index + 1);
    },

    /** The newest record, once gone back, or null.
     *  @returns {Selection} */
    last() {
      if (entries.length === 0 || (onEntry && index >= entries.length - 1)) return null;
      return moveTo(entries.length - 1);
    },

    /** Forget a `back()` / `forward()` whose move never happened (the panel
     *  refused the selection change), so the next real move is recorded. */
    cancel() {
      pending = null;
    },

    canGoBack: () => (!onEntry && index >= 0) || index > 0,
    canGoForward: () => onEntry && index < entries.length - 1,
  };
}
