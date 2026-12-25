// HTTP API client (docs/api.md). Every helper resolves to the parsed JSON body, or `null`
// for a 204, and rejects with an ApiError carrying the server's `error` text.

import { store } from './store.js';

export class ApiError extends Error {
  constructor(status, message) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

export function get(path, signal) {
  return send('GET', path, undefined, signal);
}

export async function send(method, path, body, signal) {
  const opts = { method };
  if (signal) opts.signal = signal;
  if (body !== undefined) {
    opts.headers = { 'Content-Type': 'application/json' };
    opts.body = JSON.stringify(body);
  }
  let res;
  try {
    res = await fetch(path, opts);
  } catch (_) {
    throw new ApiError(0, 'Server unreachable');
  }
  if (res.status === 204) return null;
  const data = await res.json().catch(() => null);
  if (!res.ok) throw new ApiError(res.status, (data && data.error) || `Request failed (${res.status})`);
  return data;
}

const enc = encodeURIComponent;

/** Autocomplete rows for a half-typed search: `[{ text, runs: [{ text, bold }] }]`. Pass a signal to cancel. */
export const searchSuggestions = (q, signal) => get('/api/search/suggestions?q=' + enc(q), signal);

// ---------- recent searches ----------
/** `[{ query, searchedAt }]`, newest first; shared by every device. */
export const searchHistory = (signal) => get('/api/search/history', signal);
/** Remembers a search the user acted on; the same text again moves it to the top. */
export const rememberSearch = (query) => send('POST', '/api/search/history', { query });
export const forgetSearch = (query) => send('DELETE', `/api/search/history/${enc(query)}`);
export const clearSearchHistory = () => send('DELETE', '/api/search/history');

// ---------- queue ----------
// The server takes 1-500 songs per queue call; longer lists are cut here, in one place.
const MAX_QUEUE_SONGS = 500;

/**
 * Plays the list from `startIndex` (the songs before it are dropped). A list longer than 500 plays its
 * 500 songs from `startIndex`; with `shuffle`, a random 500 of the whole list.
 */
export function queuePlay(songs, { startIndex = 0, shuffle = false } = {}) {
  let list;
  if (shuffle) {
    list = songs.slice();
    if (list.length > MAX_QUEUE_SONGS) {
      for (let i = list.length - 1; i > 0; i--) {
        const j = Math.floor(Math.random() * (i + 1));
        [list[i], list[j]] = [list[j], list[i]];
      }
      list.length = MAX_QUEUE_SONGS;
    }
  } else list = songs.slice(startIndex, startIndex + MAX_QUEUE_SONGS);
  return send('POST', '/api/queue/play', { songs: list, startIndex: 0, shuffle });
}
/** `at`: "next" (after the current song, Play-next rules) or "end". At most the first 500 songs are sent. */
export const queueAdd = (songs, at = 'end') =>
  send('POST', '/api/queue/add', { songs: songs.slice(0, MAX_QUEUE_SONGS), at });
export const playNext = (song) => send('POST', '/api/queue/next', song);
export const queueRemove = (entryId) => send('DELETE', `/api/queue/${enc(entryId)}`);
/** Moves an upcoming entry to just after upcoming entry `after` (`null`: to the top). */
export const queueMove = (entryId, after) => send('POST', `/api/queue/${enc(entryId)}/move`, { after });

/** Crossfade length in seconds: 0, 3, 6 or 12. */
export const setCrossfade = (seconds) => send('PUT', '/api/crossfade', { seconds });
/** Bass and treble levels, whole dB from -6 to 6: `{bass, treble}`. */
export const setEqualiser = (levels) => send('PUT', '/api/equaliser', levels);
/** Repeat mode: "off", "all" (loop the queue) or "one" (loop the current song). */
export const setRepeat = (mode) => send('PUT', '/api/repeat', { mode });
// ---------- autoplay ----------
export const setAutoplay = (enabled) => send('PUT', '/api/autoplay', { enabled });
/** Plays one of `state.autoplay.songs` now; a 409 means it is no longer suggested. */
export const playSuggestion = (videoId) => send('POST', '/api/autoplay/play', { videoId });

// ---------- player ----------
// skip/previous name the entry the user saw, so a tap racing the song's end is a 409, not a double skip.
const onEntry = (cmd, entryId) =>
  send('POST', `/api/player/${cmd}` + (entryId != null ? `?entryId=${enc(entryId)}` : ''));
export const player = {
  pause: () => send('POST', '/api/player/pause'),
  resume: () => send('POST', '/api/player/resume'),
  skip: (entryId) => onEntry('skip', entryId),
  previous: (entryId) => onEntry('previous', entryId),
  /** Jumps to `positionMs` in the current song (reopens it: about as slow as starting a song). */
  seek: (positionMs, entryId) =>
    send(
      'POST',
      `/api/player/seek?positionMs=${Math.max(0, Math.round(positionMs))}` + (entryId != null ? `&entryId=${enc(entryId)}` : ''),
    ),
};

// ---------- favorites ----------
/** Adds or removes `song`; the local list changes at once and is rolled back on failure. */
export async function favoriteToggle(song) {
  const add = !store.isFavorite(song.videoId);
  const apply = (on) =>
    store.setFavorites(
      on ? [song, ...store.favorites] : store.favorites.filter((s) => s.videoId !== song.videoId),
    );
  apply(add);
  try {
    if (add) await send('PUT', `/api/favorites/${enc(song.videoId)}`, song);
    else await send('DELETE', `/api/favorites/${enc(song.videoId)}`);
  } catch (err) {
    if (store.isFavorite(song.videoId) === add) apply(!add);
    throw err;
  }
  return add;
}
export const favoritesShuffle = () => send('POST', '/api/favorites/shuffle');
/** Saves a new favorites order (every favorite once); shown at once, rolled back on failure. */
export async function favoritesReorder(videoIds) {
  const prev = store.favorites;
  const byId = new Map(prev.map((s) => [s.videoId, s]));
  const next = videoIds.map((id) => byId.get(id)).filter(Boolean);
  store.setFavorites(next);
  try {
    await send('PUT', '/api/favorites/order', { videoIds });
  } catch (err) {
    if (store.favorites === next) store.setFavorites(prev);
    throw err;
  }
}

// ---------- my playlists ----------
export const playlists = {
  list: () => get('/api/playlists'),
  create: (name, songs) => send('POST', '/api/playlists', songs ? { name, songs } : { name }),
  get: (id) => get(`/api/playlists/${enc(id)}`),
  rename: (id, name) => send('PATCH', `/api/playlists/${enc(id)}`, { name }),
  remove: (id) => send('DELETE', `/api/playlists/${enc(id)}`),
  addSongs: (id, songs) => send('POST', `/api/playlists/${enc(id)}/songs`, { songs }),
  removeSong: (id, videoId) => send('DELETE', `/api/playlists/${enc(id)}/songs/${enc(videoId)}`),
  reorder: (id, videoIds) => send('PUT', `/api/playlists/${enc(id)}/order`, { videoIds }),
};

// ---------- output ----------
/** `OutputView` (docs/api.md): where the music plays and what can be picked. `choice`: `{ kind, address? }`; a 400 carries the reason. */
export const output = {
  get: () => get('/api/output'),
  set: (choice) => send('PUT', '/api/output', choice),
};

// ---------- speakers (Nidoo satellites) ----------
/** `change`: {volume?: 0-100, muted?: bool}. `list` and `set` 404 when the current output has no speaker control;
 * `waiting`, `allow` and `forget` 404 when it has no speaker approval. `waiting` is `[{id, name}]`. */
export const speakers = {
  list: () => get('/api/speakers'),
  set: (id, change) => send('PUT', `/api/speakers/${enc(id)}`, change),
  waiting: () => get('/api/speakers/waiting'),
  allow: (id) => send('POST', `/api/speakers/${enc(id)}/allow`),
  forget: (id) => send('DELETE', `/api/speakers/${enc(id)}`),
};

// ---------- browser player ----------
/** `{ url }`: the Sendspin websocket this browser connects to as a speaker; 404 when the current output has no browser player. */
export const browserPlayer = () => get('/api/browser-player');

// ---------- YouTube Music catalog ----------
/** `kind`: "songs" (default), "albums", "artists" or "playlists". */
export const search = (q, kind = 'songs') => get(`/api/search?q=${enc(q)}&kind=${enc(kind)}`);
export const artist = (id) => get(`/api/artists/${enc(id)}`);
/** `{ id }` of the best artist match for a name; 404 when there is none. */
export const artistLookup = (name) => get(`/api/artists/lookup?name=${enc(name)}`);
export const album = (id) => get(`/api/albums/${enc(id)}`);
/** Home mixes: `[Collection]` (0-6), and one mix page. */
export const mixes = () => get('/api/mixes');

// ---------- history ----------
/** One page of plays, newest first: `[{ id, playedAt, song }]`. Pass the last `id` as `before` for the next page. */
export function historyPage({ q, before, limit } = {}, signal) {
  const params = new URLSearchParams();
  if (q) params.set('q', q);
  if (before != null) params.set('before', before);
  if (limit != null) params.set('limit', limit);
  const qs = params.toString();
  return get('/api/history' + (qs ? '?' + qs : ''), signal);
}
// ---------- stats ----------
/** Listening stats for `period` (week|month|year|all); `tz` is the browser's IANA zone, for the hour-of-day chart. */
export function stats({ period, tz } = {}, signal) {
  const params = new URLSearchParams();
  if (period) params.set('period', period);
  if (tz) params.set('tz', tz);
  const qs = params.toString();
  return get('/api/stats' + (qs ? '?' + qs : ''), signal);
}
// ---------- health ----------
/** Server health: `{ pinson, ytDlp, tools, output, check, problems }`. */
export const health = (signal) => get('/api/health', signal);
/** Resolves one song with yt-dlp: `{ ok, videoId, title?, error?, ms, at }`. */
export const healthCheck = () => send('POST', '/api/health/check');
/** Starts a yt-dlp update (202 with the `update` object); rejects with status 409 when one is running. */
export const updateYtDlp = () => send('POST', '/api/health/yt-dlp/update');

// ---------- backup ----------
/** Downloads as `pinson-backup-<date>.json`: favorites, playlists and play history. */
export const BACKUP_URL = '/api/backup';
/** Merges a parsed backup file into the library; resolves to `{ favorites, playlists, plays }` added. */
export const restoreBackup = (backup) => send('POST', '/api/backup/restore', backup);
/** Home "Right now": `{ slot, playlists }` for the caller's local `hour` (0-23) and `day` (YYYY-MM-DD). */
export const moments = (hour, day) => get(`/api/moments?hour=${hour}&day=${enc(day)}`);
export const mix = (id) => get('/api/mixes/' + enc(id));
/** Smart playlists: `{ lists: [CollectionSummary] }`, and one list as a Collection. */
export const smartLists = (signal) => get('/api/smart', signal);
export const smartList = (id, signal) => get('/api/smart/' + enc(id), signal);
export const ytplaylist = (id) => get(`/api/ytplaylists/${enc(id)}`);

/** Library songs whose stored lyrics match a 3+ word query: `[{ song, line, runs: [{ text, bold }] }]`. */
export const searchLyrics = (q, signal) => get(`/api/search/lyrics?q=${enc(q)}`, signal);

export function lyrics(song, signal) {
  const q = new URLSearchParams({ videoId: song.videoId, title: song.title, artists: song.artists });
  if (song.album) q.set('album', song.album);
  if (song.durationSecs) q.set('durationSecs', String(song.durationSecs));
  return get(`/api/lyrics?${q}`, signal);
}
/** Where lyrics come from: `{ preferWordByWord, sources: [{ id, name, enabled, needsLogin, configured, timing }] }`. */
export const lyricsSources = (signal) => get('/api/lyrics/sources', signal);
/** Saves `{ preferWordByWord, order: [every id], enabled: [ids] }`. */
export const setLyricsSources = (update) => send('PUT', '/api/lyrics/sources', update);


// ---------- sleep timer ----------
/** Starts (or replaces) the sleep timer: `{ minutes }` or `{ endOfSong: true }`. */
export const sleepSet = (body) => send('PUT', '/api/sleep', body);
export const sleepOff = () => send('DELETE', '/api/sleep');

// ---------- follows ----------
/** Followed artists: `{ artists: [{ id, name, artworkUrl, followedAt, newCount }] }`. */
export const follows = (signal) => get('/api/follows', signal);
export const follow = (artistId) => send('PUT', '/api/follows/' + enc(artistId));
export const unfollow = (artistId) => send('DELETE', '/api/follows/' + enc(artistId));
/** Releases first seen in the last 60 days: `{ releases: [{ id, kind, title, subtitle, artworkUrl, year, artistId, artistName, firstSeen }] }`. */
export const newReleases = (signal) => get('/api/follows/releases', signal);

// ---------- hidden ("Don't play this again") ----------
/** `{ songs: [{ videoId, title, artists, thumbnail, hiddenAt, … }], artists: [{ name, hiddenAt }] }`, newest first. */
export const hiddenList = (signal) => get('/api/hidden', signal);
/** Hides a song from automatic picks. Resolves to `{ skipped }` (true when it was playing and the player moved on). */
export const hideSong = (song) => send('POST', '/api/hidden/songs', { song });
export const hideArtist = (name) => send('POST', '/api/hidden/artists', { name });
export const unhideSong = (videoId) => send('DELETE', `/api/hidden/songs/${enc(videoId)}`);
export const unhideArtist = (name) => send('DELETE', `/api/hidden/artists/${enc(name)}`);

// ---------- offline favorites ----------
/** Offline favorites status: `{ enabled, saved, total, bytes, limitBytes, full, downloading, failed }`. */
export const offlineStatus = (signal) => get('/api/offline', signal);
/** Turns keeping favorites on the server on or off (off deletes the saved files); resolves to the new status. */
export const offlineSet = (enabled) => send('PUT', '/api/offline', { enabled: !!enabled });
