// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { EQ_CHOICES, eqLabel, withLevel } from '../../web/js/equaliser.js';

test('the rows offer -6 to +6 dB in 3 dB steps, flat in the middle', () => {
  assert.deepEqual(EQ_CHOICES, [-6, -3, 0, 3, 6]);
});

test('labels carry a sign, with a real minus', () => {
  assert.deepEqual(EQ_CHOICES.map(eqLabel), ['−6', '−3', '0', '+3', '+6']);
});

test('changing one band keeps the other', () => {
  const eq = { bass: 3, treble: -3 };
  assert.deepEqual(withLevel(eq, 'bass', -6), { bass: -6, treble: -3 });
  assert.deepEqual(withLevel(eq, 'treble', 6), { bass: 3, treble: 6 });
  assert.deepEqual(eq, { bass: 3, treble: -3 }, 'the state is not changed in place');
});
