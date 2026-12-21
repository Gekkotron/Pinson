// Full-screen lyrics on Now playing: hides the cover (laptop) or the song controls (phone) so the
// lyrics take the whole width / screen. Off by default, saved per device.

const KEY = 'pinson.lyricsFull';

/** `storage` defaults to localStorage; null (or a browser that blocks it) means no storage. */
function storageOr(storage) {
  if (storage !== undefined) return storage;
  try {
    return globalThis.localStorage || null;
  } catch (_) {
    return null;
  }
}

/** True when this device last switched full-screen lyrics on. */
export function lyricsFullOn(storage) {
  const s = storageOr(storage);
  try {
    return !!s && s.getItem(KEY) === 'on';
  } catch (_) {
    return false;
  }
}

/** Saves the choice for this device (switching off removes the key). */
export function setLyricsFull(on, storage) {
  const s = storageOr(storage);
  if (!s) return;
  try {
    if (on) s.setItem(KEY, 'on');
    else s.removeItem(KEY);
  } catch (_) {
    // storage unavailable: the choice only lasts until reload
  }
}
