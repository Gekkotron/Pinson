// Search (`#/search?q=…`): one query box; songs, artists, albums and playlists are fetched in parallel.
// Laptop shows the three sections; on a phone chips switch which one is shown (CSS only).
// With the box empty the page lists recent searches (shared by every device); a search is
// remembered once it is used: Enter, a suggestion, a recent search, or a tap on a result.
// A search of 3+ words may be a lyric line: the top songs then show the line it matched, and
// "From your songs" (above the results) lists the played and favorite songs whose stored lyrics
// have it; that one comes from Pinson's own database, so it shows even when YouTube Music is down.

import {
  clearSearchHistory,
  forgetSearch,
  lyrics,
  queuePlay,
  rememberSearch,
  search,
  searchHistory,
  searchLyrics,
  searchSuggestions,
} from '../api.js';
import { artistTile } from './artist.js';
import { icon } from '../icons.js';
import { cover, emptyState, h, iconButton, pillButton, songMenu, songRow, toast } from '../ui.js';
import { searchErrorInfo } from '../search-error.js';
import { addRecent, removeRecent, sameSearch, tidyQuery } from '../recent-searches.js';
import { bestLyricMatch, lyricLines, lyricQuery } from '../lyric-match.js';

const KINDS = [
  ['songs', 'Songs'],
  ['artists', 'Artists'],
  ['albums', 'Albums'],
  ['playlists', 'Playlists'],
];
const DEBOUNCE_MS = 300;
const SUGGEST_MS = 150;
const LYRIC_SONGS = 3; // how many top songs look for the lyric line a search matched
const LYRIC_WAIT_MS = 400; // results stay this long before their lyrics are asked for

let lastKind = 'songs'; // the phone chip, remembered while the app stays open

/** A search result card for an album or a YouTube playlist. */
function collectionTile(c) {
  const href = (c.kind === 'album' ? '#/album/' : '#/ytplaylist/') + encodeURIComponent(c.id);
  return h(
    'a',
    { class: 'tile', href },
    h('div', { class: 'tile-art' }, cover(c.artworkUrl)),
    h('div', { class: 'tile-title', text: c.title }),
    c.subtitle && h('div', { class: 'tile-sub', text: c.subtitle }),
  );
}

function songResults(songs) {
  return h(
    'div',
    { class: 'song-list' },
    songs.map((song) =>
      songRow(song, {
        onPlay: () => queuePlay([song]).catch((err) => toast(err.message)),
        menu: () => songMenu(song),
      }),
    ),
  );
}

/** One section's failed search: icon, plain title and sentence, Retry, and the raw reason folded away. */
function searchError(err, kind, retry) {
  const info = searchErrorInfo(err, kind);
  return h(
    'div',
    { class: 'search-error', role: 'alert' },
    h('div', { class: 'search-error-icon' }, icon(info.icon, { size: 28 })),
    h('h3', { class: 'search-error-title', text: info.title }),
    h('p', { class: 'search-error-text', text: info.text }),
    pillButton('refresh', 'Try again', retry),
    info.detail
      ? h('details', { class: 'search-error-detail' }, h('summary', { text: 'Details' }), h('code', { text: info.detail }))
      : null,
  );
}

const artistResults = (items) => h('div', { class: 'tile-grid' }, items.map(artistTile));
const collectionResults = (items) => h('div', { class: 'tile-grid' }, items.map(collectionTile));

export function renderSearch(el, { query }) {
  let kind = lastKind;
  let seq = 0; // a newer search makes older answers stale
  let timer = 0;
  let shown = null; // the query currently on screen (null after a failure, so Enter retries)
  let onScreen = ''; // the query whose results are on screen, kept after a failure
  let sugSeq = 0; // a newer suggestion fetch (or a close) makes older answers stale
  let sugTimer = 0;
  let sugAbort = null;
  let items = [];
  let active = -1; // the highlighted suggestion, -1 for none
  let recent = []; // recent searches, newest first
  let recentLoaded = false; // until the list answers, the empty page shows neither it nor the intro
  let recentAbort = null;
  let remembered = ''; // the last search saved from this page, so using several results saves it once
  let saving = Promise.resolve(); // the last write; a reload of the list waits for it
  let lyricTimer = 0;
  let lyricAbort = null; // the lyrics fetches of the search on screen
  let ownAbort = null; // the "From your songs" fetch of the search on screen

  const input = h('input', {
    class: 'search-input',
    type: 'search',
    placeholder: 'Search songs, artists, albums, playlists, lyrics',
    'aria-label': 'Search YouTube Music',
    autocomplete: 'off',
    autocapitalize: 'off',
    spellcheck: 'false',
    enterkeyhint: 'search',
    value: query.q || '',
    role: 'combobox',
    'aria-autocomplete': 'list',
    'aria-controls': 'search-suggestions',
    'aria-expanded': 'false',
  });
  const box = h('label', { class: 'search-box' }, icon('search', { size: 22 }), input);
  const list = h('ul', { class: 'suggest-list', id: 'search-suggestions', role: 'listbox', 'aria-label': 'Suggestions', hidden: true });
  const combo = h('div', { class: 'search-combo' }, box, list);

  const chips = h(
    'div',
    { class: 'chips', role: 'tablist', 'aria-label': 'Result type' },
    KINDS.map(([k, label]) =>
      h('button', {
        type: 'button',
        class: 'chip',
        role: 'tab',
        text: label,
        dataset: { kind: k },
        onclick: () => setKind(k),
      }),
    ),
  );

  const sections = Object.fromEntries(
    KINDS.map(([k, label]) => [
      k,
      h('section', { class: 'search-section', dataset: { kind: k } }, h('h2', { class: 'section-label', text: label }), h('div', { class: 'search-body' })),
    ]),
  );

  // Songs of the library whose stored lyrics match, above the YouTube results: before the
  // "Songs" heading, so that heading stays on top of the list it names. Inside the Songs section,
  // so the phone's Songs chip shows both.
  const ownHits = h('div', { class: 'lyric-hits', hidden: true });
  sections.songs.prepend(ownHits);
  const results = h('div', { class: 'search-results' }, Object.values(sections));
  const recentList = h('ul', { class: 'recent-list', 'aria-label': 'Recent searches' });
  const recentBox = h(
    'section',
    { class: 'recent-searches', hidden: true },
    h(
      'div',
      { class: 'recent-head' },
      h('h2', { class: 'section-label', text: 'Recent searches' }),
      h('button', { type: 'button', class: 'recent-clear', text: 'Clear', onclick: () => clearRecent() }),
    ),
    recentList,
  );
  const page = h('div', { class: 'page page-search' }, combo, chips, results, recentBox);
  el.append(page);

  function setKind(k) {
    kind = lastKind = k;
    page.dataset.kind = k;
    for (const c of chips.children) {
      c.classList.toggle('active', c.dataset.kind === k);
      c.setAttribute('aria-selected', String(c.dataset.kind === k));
    }
  }
  setKind(kind);

  const setBody = (k, node) => sections[k].querySelector('.search-body').replaceChildren(node);
  const intro = emptyState(
    'search',
    'Search YouTube Music',
    'Find songs, artists, albums and playlists, or a song from a line of its lyrics, then play them on the home speakers.',
  );

  function run(q) {
    q = q.trim();
    if (q === shown) return;
    shown = onScreen = q;
    const mine = ++seq;
    stopLyrics();
    stopOwn();
    // Keep the address in step so a reload or Back lands on the same search (no re-render).
    history.replaceState(history.state, '', q ? '#/search?q=' + encodeURIComponent(q) : '#/search');
    results.hidden = !q;
    showIdle();
    if (!q) {
      remembered = ''; // a new search of the same text counts again
      return loadRecent();
    }
    for (const [k] of KINDS) load(k, q, mine);
    if (lyricQuery(q)) showOwnSongs(q, mine);
  }

  // The empty page: recent searches, or the intro when there are none.
  function showIdle() {
    const idle = !onScreen;
    recentBox.hidden = !idle || !recent.length;
    intro.hidden = !idle || !recentLoaded || recent.length > 0;
  }

  function loadRecent() {
    if (recentAbort) recentAbort.abort();
    const ctl = (recentAbort = new AbortController());
    saving
      .then(() => searchHistory(ctl.signal))
      .then(
        (list) => {
          if (ctl.signal.aborted) return;
          recent = list || [];
          recentLoaded = true;
          renderRecent();
        },
        () => {
          if (ctl.signal.aborted) return;
          recentLoaded = true;
          showIdle();
        },
      );
  }

  function renderRecent() {
    const focused = [...recentList.children].findIndex((li) => li.contains(document.activeElement));
    recentList.replaceChildren(...recent.map(recentRow));
    showIdle();
    // Removing a row with the keyboard keeps focus in the list, on the row that took its place.
    const next = recentList.children[Math.min(focused, recentList.children.length - 1)];
    if (focused >= 0 && next) next.querySelector('.recent-remove').focus({ preventScroll: true });
  }

  function recentRow(r) {
    return h(
      'li',
      { class: 'recent-row' },
      h(
        'button',
        { type: 'button', class: 'recent-open', onclick: () => openRecent(r.query) },
        icon('history', { size: 20 }),
        h('span', { class: 'recent-text', text: r.query }),
      ),
      iconButton('close', `Remove “${r.query}” from recent searches`, () => forget(r.query), {
        cls: 'recent-remove',
        size: 20,
      }),
    );
  }

  function openRecent(q) {
    input.value = q;
    closeList();
    clearTimeout(timer);
    run(q);
    remember(q);
  }

  function remember(q) {
    q = tidyQuery(q);
    if (!q || sameSearch(q, remembered)) return;
    remembered = q;
    recent = addRecent(recent, q, new Date().toISOString());
    renderRecent();
    saving = saving.then(() => rememberSearch(q)).catch(() => {}); // a lost entry is not worth a message
  }

  function forget(q) {
    recent = removeRecent(recent, q);
    if (sameSearch(q, remembered)) remembered = '';
    renderRecent();
    saving = saving
      .then(() => forgetSearch(q))
      .catch((err) => {
        if (err.status === 404) return; // already gone, maybe from another device
        toast(err.message);
        loadRecent();
      });
  }

  function clearRecent() {
    recent = [];
    remembered = '';
    renderRecent();
    saving = saving.then(clearSearchHistory).catch((err) => {
      toast(err.message);
      loadRecent();
    });
  }

  // One section; Try again reloads only that one, unless a newer search has replaced the page.
  function load(k, q, mine) {
    setBody(k, h('div', { class: 'search-status', text: 'Searching…', role: 'status' }));
    search(q, k).then(
      (items) => {
        if (mine !== seq) return;
        if (!items.length) return setBody(k, h('div', { class: 'search-status', text: `No ${k} found for “${q}”.` }));
        const body = k === 'songs' ? songResults(items) : k === 'artists' ? artistResults(items) : collectionResults(items);
        setBody(k, body);
        if (k === 'songs' && lyricQuery(q)) showLyricLines(body, items, q, mine);
      },
      (err) => {
        if (mine !== seq) return;
        shown = null; // so pressing Enter again retries
        setBody(k, searchError(err, k, () => mine === seq && load(k, q, mine)));
      },
    );
  }

  function stopOwn() {
    if (ownAbort) ownAbort.abort();
    ownAbort = null;
    ownHits.hidden = true;
    ownHits.replaceChildren();
  }

  // "From your songs": the library songs whose stored lyrics have the line, with the line shown.
  // No answer, no match or an error shows nothing: it only adds to the YouTube results.
  function showOwnSongs(q, mine) {
    const ctl = (ownAbort = new AbortController());
    searchLyrics(q, ctl.signal).then(
      (found) => {
        if (mine !== seq || ctl.signal.aborted || !found || !found.length) return;
        ownHits.replaceChildren(
          h('h2', { class: 'lyric-hits-label', text: 'From your songs' }),
          h(
            'div',
            { class: 'song-list' },
            found.map((hit) => {
              const row = songRow(hit.song, {
                onPlay: () => queuePlay([hit.song]).catch((err) => toast(err.message)),
                menu: () => songMenu(hit.song),
              });
              row.querySelector('.song-text').append(
                h(
                  'div',
                  { class: 'song-lyric', title: hit.line },
                  hit.runs.map((r) => h(r.bold ? 'b' : 'span', { text: r.text })),
                ),
              );
              return row;
            }),
          ),
        );
        ownHits.hidden = false;
      },
      () => {},
    );
  }

  function stopLyrics() {
    clearTimeout(lyricTimer);
    if (lyricAbort) lyricAbort.abort();
    lyricAbort = null;
  }

  // Under each of the top songs, the lyric line the search matched. Lyrics come after the results
  // (never holding them up), a newer search drops them, and a song with none shows nothing.
  function showLyricLines(listEl, songs, q, mine) {
    stopLyrics();
    const ctl = (lyricAbort = new AbortController());
    lyricTimer = setTimeout(() => {
      songs.slice(0, LYRIC_SONGS).forEach((song, i) => {
        const row = listEl.children[i];
        lyrics(song, ctl.signal).then(
          (found) => {
            if (mine !== seq || ctl.signal.aborted) return;
            const match = bestLyricMatch(q, lyricLines(found), song);
            if (!match) return;
            row.querySelector('.song-text').append(
              h(
                'div',
                { class: 'song-lyric', title: match.text },
                match.runs.map((r) => h(r.bold ? 'b' : 'span', { text: r.text })),
              ),
            );
          },
          () => {}, // no lyrics, or LRCLIB is down: just no line
        );
      });
    }, LYRIC_WAIT_MS);
  }

  function setActive(i) {
    active = i;
    for (const [n, row] of [...list.children].entries()) {
      row.classList.toggle('active', n === i);
      row.setAttribute('aria-selected', String(n === i));
    }
    if (i >= 0) {
      input.setAttribute('aria-activedescendant', 'suggest-' + i);
      list.children[i].scrollIntoView({ block: 'nearest' });
    } else input.removeAttribute('aria-activedescendant');
  }

  function closeList() {
    sugSeq++;
    clearTimeout(sugTimer);
    if (sugAbort) sugAbort.abort();
    list.hidden = true;
    input.setAttribute('aria-expanded', 'false');
    setActive(-1);
  }

  function pick(text) {
    input.value = text;
    closeList();
    clearTimeout(timer);
    run(text);
    remember(text);
    input.blur();
  }

  // The arrow puts the text in the box for editing: no search, the list refreshes for it.
  function fill(text) {
    input.value = text;
    clearTimeout(timer);
    setActive(-1);
    input.focus();
    fetchSuggestions(text.trim());
  }

  function suggestRow(item, i) {
    return h(
      'li',
      { class: 'suggest-row', role: 'option', id: 'suggest-' + i, 'aria-selected': 'false', onclick: () => pick(item.text) },
      icon('search', { size: 20 }),
      h('span', { class: 'suggest-text' }, item.runs.map((r) => h(r.bold ? 'b' : 'span', { text: r.text }))),
      h(
        'button',
        {
          type: 'button',
          class: 'icon-btn suggest-fill',
          tabindex: '-1',
          'aria-label': `Fill in “${item.text}”`,
          onclick: (e) => {
            e.stopPropagation();
            fill(item.text);
          },
        },
        icon('north-west'),
      ),
    );
  }

  function fetchSuggestions(q) {
    clearTimeout(sugTimer);
    if (sugAbort) sugAbort.abort();
    sugAbort = new AbortController();
    const mine = ++sugSeq;
    searchSuggestions(q, sugAbort.signal).then(
      (found) => {
        if (mine !== sugSeq || input.value.trim() !== q) return;
        if (!found || !found.length) return closeList();
        items = found;
        list.replaceChildren(...items.map(suggestRow));
        setActive(-1);
        list.hidden = false;
        input.setAttribute('aria-expanded', 'true');
      },
      () => {
        if (mine === sugSeq) closeList(); // an abort means a newer fetch or a close took over
      },
    );
  }

  page.append(intro);
  input.addEventListener('input', () => {
    clearTimeout(timer);
    setActive(-1); // Enter now searches what was typed, not an old highlight
    timer = setTimeout(() => run(input.value), DEBOUNCE_MS);
    const q = input.value.trim();
    if (!q) return closeList();
    clearTimeout(sugTimer);
    sugTimer = setTimeout(() => fetchSuggestions(q), SUGGEST_MS);
  });
  input.addEventListener('keydown', (e) => {
    const open = !list.hidden;
    if (open && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
      e.preventDefault();
      const step = e.key === 'ArrowDown' ? 1 : -1;
      setActive(((active + 1 + step + items.length + 1) % (items.length + 1)) - 1);
    } else if (e.key === 'Escape') {
      if (open) e.preventDefault(); // keeps the text; with no list the key behaves as before
      closeList(); // also cancels a suggestion fetch that is still pending
    } else if (e.key === 'Enter') {
      if (open && active >= 0) {
        e.preventDefault();
        return pick(items[active].text);
      }
      closeList();
      clearTimeout(timer);
      run(input.value);
      remember(input.value);
      input.blur();
    }
  });
  // Using a result (play, ⋯, ♥, open a tile) saves the search; capture, as row buttons stop the click.
  results.addEventListener(
    'click',
    (e) => {
      if (onScreen && e.target.closest('.song-row, .tile')) remember(onScreen);
    },
    true,
  );
  list.addEventListener('mousedown', (e) => e.preventDefault()); // keep focus (and the phone keyboard) in the input
  combo.addEventListener('focusout', (e) => {
    if (e.relatedTarget && !combo.contains(e.relatedTarget)) closeList(); // Tab out; a dismissed phone keyboard keeps the list
  });
  const onOutside = (e) => {
    if (!combo.contains(e.target)) closeList();
  };
  document.addEventListener('pointerdown', onOutside);

  results.hidden = true;
  intro.hidden = true;
  const start = (query.q || '').trim();
  run(start); // with no query: the recent searches
  if (!start && window.matchMedia('(hover: hover)').matches) input.focus({ preventScroll: true });
  return () => {
    clearTimeout(timer);
    seq++;
    stopLyrics();
    stopOwn();
    if (recentAbort) recentAbort.abort();
    document.removeEventListener('pointerdown', onOutside);
    closeList();
  };
}
