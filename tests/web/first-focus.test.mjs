// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { firstFocusable } from '../../web/js/first-focus.js';

const control = (name, extra = {}) => ({ name, disabled: false, ...extra });

test('a sheet focuses its first control that can take the focus', () => {
  // The Sources sheet: the first row's "Move up" is always disabled.
  const controls = [control('move a up', { disabled: true }), control('move a down'), control('a on')];
  assert.equal(firstFocusable(controls).name, 'move a down');
  assert.equal(firstFocusable([control('first'), control('second')]).name, 'first');
});

test('nothing to focus when every control is disabled or there is none', () => {
  assert.equal(firstFocusable([control('off', { disabled: true })]), null);
  assert.equal(firstFocusable([]), null);
});
