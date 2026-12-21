// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { lyricsFullOn, setLyricsFull } from '../../web/js/lyrics-full.js';

/** A Map-backed stand-in for localStorage. */
function memoryStorage() {
  const m = new Map();
  return {
    getItem: (k) => (m.has(k) ? m.get(k) : null),
    setItem: (k, v) => m.set(k, String(v)),
    removeItem: (k) => m.delete(k),
    keys: () => [...m.keys()],
  };
}

const broken = {
  getItem() { throw new Error('denied'); },
  setItem() { throw new Error('denied'); },
  removeItem() { throw new Error('denied'); },
};

test('full-screen lyrics are off until switched on', () => {
  assert.equal(lyricsFullOn(memoryStorage()), false);
});

test('the choice is saved per device and switching off removes the key', () => {
  const s = memoryStorage();
  setLyricsFull(true, s);
  assert.equal(lyricsFullOn(s), true);
  assert.deepEqual(s.keys(), ['pinson.lyricsFull']);
  setLyricsFull(false, s);
  assert.equal(lyricsFullOn(s), false);
  assert.deepEqual(s.keys(), []);
});

test('an unknown stored value counts as off', () => {
  const s = memoryStorage();
  s.setItem('pinson.lyricsFull', 'maybe');
  assert.equal(lyricsFullOn(s), false);
});

test('storage that throws (private mode) reads as off and saving does not throw', () => {
  assert.equal(lyricsFullOn(broken), false);
  assert.doesNotThrow(() => setLyricsFull(true, broken));
});

test('no storage at all reads as off', () => {
  assert.equal(lyricsFullOn(null), false);
  assert.doesNotThrow(() => setLyricsFull(true, null));
});
