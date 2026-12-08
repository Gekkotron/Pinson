// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { addRecent, removeRecent, sameSearch, tidyQuery, KEEP } from '../../web/js/recent-searches.js';

const at = '2026-12-08T10:00:00Z';
const queries = (list) => list.map((r) => r.query);

test('tidyQuery trims and folds inner spaces', () => {
  assert.equal(tidyQuery('  daft   punk \n'), 'daft punk');
  assert.equal(tidyQuery(''), '');
  assert.equal(tidyQuery(undefined), '');
});

test('sameSearch ignores case and spaces', () => {
  assert.ok(sameSearch('Daft  Punk', ' daft punk'));
  assert.ok(!sameSearch('daft punk', 'daft'));
});

test('addRecent puts the search on top and keeps the rest in order', () => {
  const list = addRecent(addRecent([], 'daft punk', at), 'abba', at);
  assert.deepEqual(list, [
    { query: 'abba', searchedAt: at },
    { query: 'daft punk', searchedAt: at },
  ]);
});

test('addRecent moves a repeated search up with its new spelling', () => {
  const list = addRecent(addRecent(addRecent([], 'daft punk', at), 'abba', at), ' Daft  Punk', at);
  assert.deepEqual(queries(list), ['Daft Punk', 'abba']);
});

test('addRecent ignores a blank search and does not change the list it was given', () => {
  const before = [{ query: 'abba', searchedAt: at }];
  assert.equal(addRecent(before, '   ', at), before);
  addRecent(before, 'queen', at);
  assert.deepEqual(queries(before), ['abba']);
});

test('addRecent keeps only the newest', () => {
  let list = [];
  for (let i = 0; i < KEEP + 2; i++) list = addRecent(list, 'q' + i, at);
  assert.equal(list.length, KEEP);
  assert.equal(list[0].query, 'q' + (KEEP + 1));
  assert.equal(list.at(-1).query, 'q2');
});

test('removeRecent drops the matching search only', () => {
  const list = addRecent(addRecent([], 'AC/DC', at), 'abba', at);
  assert.deepEqual(queries(removeRecent(list, 'ac/dc')), ['abba']);
  assert.deepEqual(queries(removeRecent(list, 'queen')), ['abba', 'AC/DC']);
});
