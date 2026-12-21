// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { scrollReveal, REVEAL_CLASS } from '../../web/js/scroll-reveal.js';

/** A stand-in for an element: just enough classList. */
function fakeEl() {
  const set = new Set();
  return {
    classList: {
      add: (c) => set.add(c),
      remove: (c) => set.delete(c),
      contains: (c) => set.has(c),
    },
  };
}

/** A hand-driven clock for setTimeout / clearTimeout. */
function fakeClock() {
  let now = 0;
  let next = 1;
  const timers = new Map();
  return {
    setTimeout: (fn, ms) => {
      const id = next++;
      timers.set(id, { at: now + ms, fn });
      return id;
    },
    clearTimeout: (id) => timers.delete(id),
    advance(ms) {
      now += ms;
      for (const [id, t] of [...timers]) {
        if (t.at <= now) {
          timers.delete(id);
          t.fn();
        }
      }
    },
    pending: () => timers.size,
  };
}

test('the scrollbar is hidden until the user scrolls', () => {
  const el = fakeEl();
  scrollReveal(el, { restMs: 4000, clock: fakeClock() });
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
});

test('user input shows the scrollbar, and it hides again after the rest', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.show();
  assert.equal(el.classList.contains(REVEAL_CLASS), true);
  clock.advance(3999);
  assert.equal(el.classList.contains(REVEAL_CLASS), true);
  clock.advance(1);
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
});

test('more user input keeps it shown: the rest counts from the last input', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.show();
  clock.advance(3000);
  r.show();
  clock.advance(3000);
  assert.equal(el.classList.contains(REVEAL_CLASS), true);
  assert.equal(clock.pending(), 1, 'one timer at a time');
  clock.advance(1000);
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
});

test('hide() removes it at once (the view is about to scroll itself)', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.show();
  r.hide();
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
  assert.equal(clock.pending(), 0);
  r.hide(); // already hidden: harmless
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
});

test('stop() clears the timer and the class', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.show();
  r.stop();
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
  assert.equal(clock.pending(), 0);
});

test('a scroll keeps a shown scrollbar shown: dragging the thumb past the rest does not hide it', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.show(); // the mouse over the pane, then it grabs the thumb: no more input events, only scrolls
  for (let t = 0; t < 10; t++) {
    clock.advance(1000);
    assert.equal(r.scrolled(), true, 'a scroll while shown is the user: the view pauses its follow');
  }
  assert.equal(el.classList.contains(REVEAL_CLASS), true);
  assert.equal(clock.pending(), 1, 'one timer at a time');
  clock.advance(4000);
  assert.equal(el.classList.contains(REVEAL_CLASS), false, 'hides at the rest after the last scroll');
});

test('a scroll never reveals a hidden scrollbar: the view scrolling itself stays bar-free', () => {
  const el = fakeEl();
  const clock = fakeClock();
  const r = scrollReveal(el, { restMs: 4000, clock });
  r.scrolled();
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
  r.show();
  r.hide(); // the view is about to scroll itself; its smooth scroll then sends scroll events
  assert.equal(r.scrolled(), false, 'not the user: the follow is not paused');
  r.scrolled();
  assert.equal(el.classList.contains(REVEAL_CLASS), false);
  assert.equal(clock.pending(), 0);
});
