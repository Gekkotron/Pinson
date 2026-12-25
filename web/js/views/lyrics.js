// Lyrics pane for Now playing: fetch (and prefetch) per song, then render synced, plain, instrumental,
// "no lyrics" or error states. The synced highlight follows `store.positionMs()` from a rAF loop that
// only runs while the pane is actually visible, and lights the words of the current line as they are
// sung (karaoke; see lyric-words.js). A click on a synced line jumps the song to that line.
// The scrollbar shows only while the user scrolls, not when the pane follows the song by itself.

import * as api from '../api.js';
import { icon } from '../icons.js';
import { lineWords, wordAt } from '../lyric-words.js';
import { scrollReveal } from '../scroll-reveal.js';
import { store } from '../store.js';
import { h, pillButton, reducedMotion, seekTo } from '../ui.js';
import { openLyricsSources } from './lyrics-sources.js';

const FOLLOW_PAUSE_MS = 4000; // auto-scroll rests this long after the user scrolls or touches
const ANCHOR = 1 / 3; // the current line sits about a third from the top

// The last fetch, kept at module level so remounting Now playing for the same song doesn't refetch.
// status: "loading" | "ok" | "none" | "error"
let entry = null;
const listeners = new Set();

function startFetch(song) {
  const e = { videoId: song.videoId, status: 'loading', data: null, message: '' };
  entry = e;
  api
    .lyrics(song)
    .then((data) => {
      if (entry !== e || (data && data.videoId && data.videoId !== e.videoId)) return; // stale: drop
      e.data = data;
      e.status = 'ok';
    })
    .catch((err) => {
      if (entry !== e) return;
      if (err && err.status === 404) e.status = 'none';
      else {
        e.status = 'error';
        e.message = (err && err.message) || 'Could not load lyrics';
      }
    })
    .finally(() => {
      if (entry === e) for (const fn of [...listeners]) fn();
    });
  return e;
}

/** Starts fetching the lyrics of `song` unless they are already fetched or on their way (one slot). */
export function prefetchLyrics(song) {
  if (song && (!entry || entry.videoId !== song.videoId)) startFetch(song);
}

/** Fetches the shown song's lyrics again (the sources changed). */
function reloadLyrics() {
  entry = null;
  for (const fn of [...listeners]) fn();
}

/** Index of the last line with timeMs <= pos whose text is not empty (gaps keep the previous line), or -1. */
function currentIndex(lines, pos) {
  let lo = 0;
  let hi = lines.length - 1;
  let idx = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (lines[mid].timeMs <= pos) {
      idx = mid;
      lo = mid + 1;
    } else hi = mid - 1;
  }
  while (idx >= 0 && !lines[idx].text.trim()) idx--;
  return idx;
}

/**
 * Mounts the lyrics view into `pane`. `root` is the Now playing section (its data-tab / data-mode say
 * which pane is shown). Returns a cleanup function.
 */
export function mountLyrics(pane, root) {
  let alive = true;
  let rendered = null; // the entry currently painted
  let shownStatus = '';
  let lineEls = [];
  let lines = [];
  let words = []; // per line: its words with start times (lyric-words.js), [] for a gap
  let wordEls = []; // per line: the word spans
  let applied = -1; // line index currently highlighted
  let sung = -1; // index of the last sung word of the current line
  let rafId = 0;
  let lastUser = -Infinity;
  let needScroll = false;
  let instantScroll = false;
  let wasVisible = false;
  const reveal = scrollReveal(pane, { restMs: FOLLOW_PAUSE_MS });

  const isVisible = () =>
    alive &&
    root.isConnected &&
    document.visibilityState === 'visible' &&
    pane.getClientRects().length > 0 &&
    (root.dataset.tab === 'lyrics' || root.dataset.mode === 'lyrics');
  // The tab (laptop) and mode (phone) are separate settings; CSS decides which one applies by width,
  // and a hidden pane has no client rects, so the rects check above is the real gate.

  const message = (text, ...extra) =>
    h('div', { class: 'lyrics-msg' }, icon('lyrics', { size: 32 }), h('p', { text }), ...extra);

  // Above every state, "No lyrics" included: that is when another source is wanted.
  const sources = h('div', { class: 'lyrics-top' }, pillButton('lyrics', 'Sources', () => openLyricsSources(reloadLyrics)));
  const show = (...content) => pane.replaceChildren(sources, ...content);

  const paint = (e) => {
    rendered = e;
    shownStatus = e ? e.status : '';
    lineEls = [];
    lines = [];
    words = [];
    wordEls = [];
    applied = -1;
    sung = -1;
    needScroll = false;
    pane.scrollTop = 0;
    if (!e) return pane.replaceChildren();
    if (e.status === 'loading') {
      return show(h('div', { class: 'lyrics-loading', 'aria-label': 'Loading lyrics', role: 'status' }, h('i'), h('i'), h('i'), h('i')));
    }
    if (e.status === 'none') return show(message('No lyrics'));
    if (e.status === 'error') {
      const retry = h(
        'button',
        {
          type: 'button',
          class: 'pill',
          onclick: () => {
            const song = store.state.current && store.state.current.song;
            if (!song || song.videoId !== e.videoId) return;
            startFetch(song);
            sync();
          },
        },
        'Retry',
      );
      return show(message(e.message, retry));
    }
    const d = e.data;
    if (d.instrumental) return show(message('Instrumental'));
    if (d.synced && d.lines && d.lines.length) {
      lines = d.lines;
      const box = h('div', { class: 'lyrics-synced', onclick: lineClicked });
      words = lines.map((l, i) => (l.text.trim() ? lineWords(l, lines[i + 1] && lines[i + 1].timeMs) : []));
      wordEls = words.map((ws) => ws.map((w) => h('span', { class: 'w', text: w.text })));
      lineEls = lines.map((l, i) => h('p', { class: l.text.trim() ? 'lyric future' : 'lyric gap', 'aria-hidden': l.text.trim() ? null : 'true' }, ...wordEls[i]));
      box.append(...lineEls, h('div', { class: 'lyrics-tail', 'aria-hidden': 'true' }));
      show(box);
      instantScroll = true;
      return;
    }
    if (d.plain && d.plain.trim()) return show(h('div', { class: 'lyrics-plain', text: d.plain.trim() }));
    show(message('No lyrics'));
  };

  const sync = () => {
    if (!alive) return;
    const cur = store.state.current && store.state.current.song;
    if (!cur) {
      if (rendered) paint(null);
      return kick();
    }
    if (!entry || entry.videoId !== cur.videoId) startFetch(cur); // fetch even while the tab is closed (prefetch)
    if (rendered !== entry || shownStatus !== entry.status) paint(entry);
    kick();
  };

  const scrollToCurrent = (smooth) => {
    const el = lineEls[applied];
    if (!el) return;
    const top = pane.scrollTop + (el.getBoundingClientRect().top - pane.getBoundingClientRect().top) - pane.clientHeight * ANCHOR;
    pane.scrollTo({ top: Math.max(0, top), behavior: smooth && !reducedMotion() ? 'smooth' : 'auto' });
  };

  const scrollToTop = (smooth) => pane.scrollTo({ top: 0, behavior: smooth && !reducedMotion() ? 'smooth' : 'auto' });

  // Lights the words of the current line up to `last` (-1: none).
  const setSung = (last) => {
    const els = wordEls[applied] || [];
    for (let j = 0; j < els.length; j++) els[j].classList.toggle('sung', j <= last);
    sung = last;
  };

  const setCurrent = (idx) => {
    setSung(-1); // the line that stops being current loses its lit words
    for (let i = 0; i < lineEls.length; i++) {
      const cls = i === idx ? 'current' : i < idx ? 'past' : 'future';
      if (lineEls[i].classList.contains('gap')) continue;
      lineEls[i].className = `lyric ${cls}`;
    }
    applied = idx;
    needScroll = true;
  };

  const frame = () => {
    rafId = 0;
    if (!isVisible()) return;
    const s = store.state;
    if (lines.length && s.current && rendered && rendered.videoId === s.current.song.videoId) {
      // At the start of a song (opening, speaker latency) the position is not running yet: no current
      // line. A paused song has a real, frozen position, so it shows (and keeps) its line.
      if (s.positionRunning || s.status === 'paused') {
        const pos = store.positionMs();
        const idx = currentIndex(lines, pos);
        if (idx !== applied) setCurrent(idx);
        const last = applied >= 0 ? wordAt(words[applied], pos) : -1;
        if (last !== sung) setSung(last);
      } else {
        // Not running yet, but the position went back before the shown line: the same song restarted
        // (previous) or was queued again. Drop the stale highlight and return to the top. (Position is
        // kept while it merely waits, e.g. just after a resume, so that case changes nothing.)
        const idx = currentIndex(lines, s.positionMs || 0);
        if (idx < applied) setCurrent(idx);
      }
      if (needScroll && performance.now() - lastUser > FOLLOW_PAUSE_MS) {
        // Back before the first line (previous restarted the song): reset to the top.
        reveal.selfScrolling(); // our own scroll: no scrollbar, and its scroll events are not the user
        if (applied >= 0) scrollToCurrent(!instantScroll);
        else scrollToTop(!instantScroll);
        instantScroll = false;
        needScroll = false;
      }
    }
    rafId = requestAnimationFrame(frame);
  };

  function kick() {
    const vis = isVisible();
    if (vis && !wasVisible) {
      // Just became visible: jump to the current line without animating.
      instantScroll = true;
      needScroll = applied >= 0;
      lastUser = -Infinity;
    }
    wasVisible = vis;
    if (vis && !rafId) rafId = requestAnimationFrame(frame);
    else if (!vis && rafId) {
      cancelAnimationFrame(rafId);
      rafId = 0;
    }
  }

  // A click on a line jumps there. The view scrolls once the new position makes that line current
  // (not before: it would bounce to the old line first), without the usual rest after a touch.
  // Selecting text (a drag) is not a jump.
  function lineClicked(e) {
    const el = e.target.closest('.lyric');
    const i = lineEls.indexOf(el);
    if (i < 0 || el.classList.contains('gap')) return;
    const sel = window.getSelection && window.getSelection();
    if (sel && !sel.isCollapsed && pane.contains(sel.anchorNode)) return;
    seekTo(lines[i].timeMs);
    lastUser = -Infinity;
    needScroll = false;
  }

  const touched = () => {
    lastUser = performance.now();
    needScroll = applied >= 0;
    reveal.show();
  };
  const userEvents = ['wheel', 'touchstart', 'touchmove', 'pointerdown', 'keydown'];
  for (const ev of userEvents) pane.addEventListener(ev, touched, { passive: true });
  // A mouse moving over the lyrics shows the scrollbar too (to grab it), without pausing the follow:
  // hover() does not end the self-scroll window, so the rest of our own smooth scroll stays ours.
  const mouseMoved = (e) => {
    if (e.pointerType === 'mouse') reveal.hover();
  };
  pane.addEventListener('pointermove', mouseMoved, { passive: true });
  // Dragging the thumb sends only scrolls: they keep a shown scrollbar shown (see scroll-reveal.js),
  // and pause the follow like any input, so it does not hide the bar and pull the pane back mid-drag.
  // Only a scroll while the bar is shown counts, and never one of the view's own scrolls (it calls
  // selfScrolling() before each; scrollend or a fixed deadline closes that window, so a drag that
  // starts mid-scroll still counts once the deadline passes).
  const scrolled = () => {
    if (!reveal.scrolled()) return;
    lastUser = performance.now();
    needScroll = applied >= 0;
  };
  pane.addEventListener('scroll', scrolled, { passive: true });
  pane.addEventListener('scrollend', reveal.scrollEnded, { passive: true });
  const obs = new MutationObserver(kick);
  obs.observe(root, { attributes: true, attributeFilter: ['data-tab', 'data-mode'] });
  document.addEventListener('visibilitychange', kick);
  window.addEventListener('resize', kick);
  const off = store.on('state', sync);
  listeners.add(sync);
  sync();

  return () => {
    alive = false;
    off();
    listeners.delete(sync);
    obs.disconnect();
    document.removeEventListener('visibilitychange', kick);
    window.removeEventListener('resize', kick);
    for (const ev of userEvents) pane.removeEventListener(ev, touched);
    pane.removeEventListener('pointermove', mouseMoved);
    pane.removeEventListener('scroll', scrolled);
    pane.removeEventListener('scrollend', reveal.scrollEnded);
    reveal.stop();
    if (rafId) cancelAnimationFrame(rafId);
    rafId = 0;
  };
}
