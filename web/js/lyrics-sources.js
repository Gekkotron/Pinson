// The list of lyrics sources (`GET /api/lyrics/sources`): the changes the Sources sheet makes to it.
// A list is `{preferWordByWord, sources: [{id, name, enabled, needsLogin, configured, timing}]}`; each
// change answers a new one.

import { ApiError } from './api.js';

const TIMING = { word: 'Up to word-by-word', line: 'Line-synced', plain: 'Text only' };

/** What a source can give at best, in words. */
export const timingLabel = (timing) => TIMING[timing] || '';

/** `list` with the source `id` moved `by` places (-1: up, 1: down), kept inside the list. */
export function moveSource(list, id, by) {
  const from = list.sources.findIndex((s) => s.id === id);
  if (from < 0) return list;
  const sources = [...list.sources];
  const [moved] = sources.splice(from, 1);
  sources.splice(Math.max(0, Math.min(sources.length, from + by)), 0, moved);
  return { ...list, sources };
}

/** `list` with the source `id` switched on or off. One that isn't set up stays off. */
export function switchSource(list, id, enabled) {
  return { ...list, sources: list.sources.map((s) => (s.id === id ? { ...s, enabled: enabled && s.configured } : s)) };
}

/** The body of `PUT /api/lyrics/sources` that saves `list`. */
export function sourcesUpdate(list) {
  return {
    preferWordByWord: list.preferWordByWord,
    order: list.sources.map((s) => s.id),
    enabled: list.sources.filter((s) => s.enabled).map((s) => s.id),
  };
}

/**
 * Saves lists one at a time with `put(list)`: while one is on its way only the newest waits, so quick
 * taps can't arrive out of order. `onSaved()` runs once the newest is saved, `onError(err)` when it
 * failed (an older one failing doesn't matter: the newest replaces it).
 */
export function listSaver(put, { onSaved, onError }) {
  let waiting = null;
  let busy = false;
  return async (list) => {
    waiting = list;
    if (busy) return;
    busy = true;
    let failure = null;
    while (waiting) {
      const next = waiting;
      waiting = null;
      failure = null;
      try {
        await put(next);
      } catch (err) {
        failure = err;
      }
    }
    busy = false;
    if (failure) onError(failure);
    else onSaved();
  };
}

/**
 * `open` run one at a time: a call while the last one hasn't finished (its sheet still loading or
 * open) does nothing, so a double tap can't stack two sheets. `open` answers once its sheet is closed.
 */
export function oneAtATime(open) {
  let busy = false;
  return async (...args) => {
    if (busy) return;
    busy = true;
    try {
      await open(...args);
    } finally {
      busy = false;
    }
  };
}

/** How long the Sources sheet waits for its list before it gives up and says so. */
export const LOAD_TIMEOUT_MS = 8000;

/**
 * `load(signal)` with a signal that aborts after `ms`: a request that stalls (the server gone
 * without a quick connection error) fails instead of keeping the Sources pill busy until the
 * browser gives up on it. It also fails when the timeout cut the body short (send() answers null
 * then) and when the answer is not a list object, so a caller never paints from a null list.
 * A plain AbortController, not AbortSignal.timeout, which older phone browsers lack.
 */
export async function timedLoad(load, ms = LOAD_TIMEOUT_MS) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), ms);
  try {
    const data = await load(ctl.signal);
    if (ctl.signal.aborted) throw new ApiError(0, 'Server unreachable');
    if (!data || typeof data !== 'object' || !Array.isArray(data.sources)) throw new ApiError(0, 'Unexpected answer from the server');
    return data;
  } finally {
    clearTimeout(timer);
  }
}
