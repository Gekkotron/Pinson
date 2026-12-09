// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildWatcher, formatVersion } from '../../web/js/build-check.js';

test('the first build seen is the one the page loaded with', () => {
  const changed = buildWatcher();
  assert.equal(changed({ id: 'abc1234.0f0f0f0f' }), false);
  assert.equal(changed({ id: 'abc1234.0f0f0f0f' }), false); // plain reconnect, same server
});

test('a reconnect to another build says so, every time', () => {
  const changed = buildWatcher();
  changed({ id: 'abc1234.0f0f0f0f' });
  assert.equal(changed({ id: 'def5678.0f0f0f0f' }), true);
  assert.equal(changed({ id: 'def5678.0f0f0f0f' }), true); // still not the page's build
  assert.equal(changed({ id: 'abc1234.0f0f0f0f' }), false); // rolled back to it
});

test('a dev build whose web files changed counts as another build', () => {
  const changed = buildWatcher();
  changed({ id: 'dev.11111111' });
  assert.equal(changed({ id: 'dev.22222222' }), true);
});

test('an older server without a build never triggers', () => {
  const changed = buildWatcher();
  assert.equal(changed(undefined), false);
  assert.equal(changed(null), false);
  assert.equal(changed({}), false);
  assert.equal(changed({ id: 'abc1234.0f0f0f0f' }), false); // first real one is the baseline
  assert.equal(changed(undefined), false);
});

test('version line', () => {
  assert.equal(formatVersion({ version: '0.1.0', sha: 'abc1234' }), '0.1.0 (abc1234)');
  assert.equal(formatVersion({ version: '0.1.0', sha: 'dev' }), '0.1.0 (dev)');
  assert.equal(formatVersion({ version: '0.1.0' }), '0.1.0'); // older server
  assert.equal(formatVersion({}), '');
});
