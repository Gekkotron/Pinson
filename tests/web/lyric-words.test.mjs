// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { lineWords, wordAt, MAX_MS_PER_LETTER } from '../../web/js/lyric-words.js';

const texts = (words) => words.map((w) => w.text);
const times = (words) => words.map((w) => w.timeMs);

test('word stamps from the server are used as they are', () => {
  const line = { timeMs: 1000, text: 'Hey you', words: [{ timeMs: 1000, text: 'Hey ' }, { timeMs: 1600, text: 'you' }] };
  assert.deepEqual(lineWords(line, 5000), [{ timeMs: 1000, text: 'Hey ' }, { timeMs: 1600, text: 'you' }]);
});

test('without word stamps, the words share the time up to the next line by length', () => {
  // "ab " and "abcd": weights 3 and 5 (letters + 1), over 800 ms.
  const words = lineWords({ timeMs: 10_000, text: 'ab abcd' }, 10_800);
  assert.deepEqual(texts(words), ['ab ', 'abcd']);
  assert.deepEqual(times(words), [10_000, 10_300]);
});

test('the words joined are the trimmed line, spaces kept at the end of each word', () => {
  const words = lineWords({ timeMs: 0, text: '  One   more time ' }, 3000);
  assert.deepEqual(texts(words), ['One   ', 'more ', 'time']);
  assert.equal(texts(words).join(''), 'One   more time');
});

test('a long pause before the next line does not stretch the words', () => {
  // 2 words of 4 letters (weights 5 + 5): capped at 10 letters' worth, not the 60 s to the next line.
  const words = lineWords({ timeMs: 0, text: 'abcd efgh' }, 60_000);
  assert.deepEqual(times(words), [0, 5 * MAX_MS_PER_LETTER]);
});

test('the last line (no next line) uses the cap', () => {
  const words = lineWords({ timeMs: 1000, text: 'ab cd' }, undefined);
  assert.deepEqual(times(words), [1000, 1000 + 3 * MAX_MS_PER_LETTER]);
});

test('Chinese and Japanese text is timed per character', () => {
  const words = lineWords({ timeMs: 0, text: '我爱你' }, 300);
  assert.deepEqual(texts(words), ['我', '爱', '你']);
  assert.deepEqual(times(words), [0, 100, 200]);
});

test('an empty line has no words', () => {
  assert.deepEqual(lineWords({ timeMs: 0, text: '   ' }, 1000), []);
});

test('wordAt: the last word started at the position, -1 before the first', () => {
  const words = [{ timeMs: 100, text: 'a ' }, { timeMs: 200, text: 'b ' }, { timeMs: 300, text: 'c' }];
  assert.equal(wordAt(words, 50), -1);
  assert.equal(wordAt(words, 100), 0);
  assert.equal(wordAt(words, 299), 1);
  assert.equal(wordAt(words, 10_000), 2);
  assert.equal(wordAt([], 10), -1);
});
