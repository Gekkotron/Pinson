// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { databaseLines, formatUptime, isNewer, relativeTime, storageRows } from '../../web/js/health-format.js';

const now = Date.parse('2026-11-23T12:00:00Z');
const ago = (secs) => new Date(now - secs * 1000).toISOString();

test('relative time buckets', () => {
  assert.equal(relativeTime(ago(5), now), 'just now');
  assert.equal(relativeTime(ago(59), now), 'just now');
  assert.equal(relativeTime(ago(180), now), '3 min ago');
  assert.equal(relativeTime(ago(2 * 3600 + 60), now), '2 h ago');
  assert.equal(relativeTime(ago(86400), now), '1 day ago');
  assert.equal(relativeTime(ago(3 * 86400), now), '3 days ago');
  assert.equal(relativeTime(ago(-30), now), 'just now'); // clock skew: future times clamp
  assert.equal(relativeTime('nope', now), '');
});

test('uptime format', () => {
  assert.equal(formatUptime(10), 'under a minute');
  assert.equal(formatUptime(300), '5 min');
  assert.equal(formatUptime(2 * 3600 + 5 * 60), '2 h 5 min');
  assert.equal(formatUptime(3600), '1 h 0 min');
  assert.equal(formatUptime(3 * 86400 + 4 * 3600), '3 d 4 h');
  assert.equal(formatUptime(undefined), 'under a minute');
});

test('version compare matches the server rule', () => {
  assert.equal(isNewer('2026.10.26.1', '2026.10.26'), true);
  assert.equal(isNewer('2026.10.26', '2026.10.26.1'), false);
  assert.equal(isNewer('2026.11.2', '2026.10.26.1'), true);
  assert.equal(isNewer('2026.11.2', '2026.11.2'), false);
  assert.equal(isNewer('2026.11.10', '2026.11.9'), true); // numeric, not lexical
  assert.equal(isNewer('2026.11.2', null), false);
  assert.equal(isNewer('2026.11.2rc1', '2026.10.1'), false);
  assert.equal(isNewer('', '2026.10.1'), false);
});

const GB = 1024 ** 3;
const MB = 1024 ** 2;

test('storage rows: offline used vs max, and free disk space', () => {
  const base = { enabled: true, offlineBytes: 640 * MB, offlineLimitBytes: 20 * GB, freeBytes: 120 * GB, minFreeBytes: 2 * GB, lowDisk: false };
  assert.deepEqual(storageRows(base), [
    { label: 'Offline favorites', value: '640 MB of 20 GB' },
    { label: 'Free disk space', value: '120 GB' },
  ]);
  assert.equal(storageRows({ ...base, offlineLimitBytes: null })[0].value, '640 MB (no limit)');
  assert.equal(storageRows({ ...base, enabled: false, offlineBytes: 0 })[0].value, 'Off');
  assert.equal(storageRows({ ...base, freeBytes: null })[1].value, 'Unknown');
});

test('storage rows flag a nearly full disk', () => {
  const low = storageRows({ enabled: true, offlineBytes: 0, offlineLimitBytes: null, freeBytes: 1.5 * GB, minFreeBytes: 2 * GB, lowDisk: true });
  assert.deepEqual(low[1], {
    label: 'Free disk space',
    value: '1.5 GB',
    bad: true,
    note: 'Under 2 GB: offline downloads wait until space is freed.',
  });
  assert.deepEqual(storageRows(undefined), []);
});

test('database card lines', () => {
  assert.deepEqual(databaseLines({ problem: null, newestSnapshot: '2026-12-09', keep: 7 }), {
    ok: true,
    check: 'Passed at startup',
    snapshots: 'Newest 2026-12-09, keeps the last 7',
  });
  assert.deepEqual(databaseLines({ problem: 'Page 12: btreeInitPage() returns error code 11', newestSnapshot: null, keep: 7 }), {
    ok: false,
    check: 'Damaged: Page 12: btreeInitPage() returns error code 11',
    snapshots: 'None yet, keeps the last 7',
  });
  assert.deepEqual(databaseLines({ problem: null, newestSnapshot: '2026-12-01', keep: 0 }), {
    ok: true,
    check: 'Passed at startup',
    snapshots: 'Off (newest 2026-12-01)',
  });
  assert.equal(databaseLines({ problem: null, newestSnapshot: null, keep: 0 }).snapshots, 'Off');
  assert.equal(databaseLines({ problem: null, newestSnapshot: null, keep: 1 }).snapshots, 'None yet, keeps the last 1');
});
