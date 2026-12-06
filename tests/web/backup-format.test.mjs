// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { restoreSummary } from '../../web/js/backup-format.js';

test('lists what was added, singular and plural', () => {
  assert.equal(restoreSummary({ favorites: 3, playlists: 1, plays: 120 }), 'Added 3 favorites, 1 playlist and 120 plays.');
  assert.equal(restoreSummary({ favorites: 1, playlists: 2, plays: 1 }), 'Added 1 favorite, 2 playlists and 1 play.');
});

test('leaves out what had nothing new', () => {
  assert.equal(restoreSummary({ favorites: 0, playlists: 1, plays: 0 }), 'Added 1 playlist.');
  assert.equal(restoreSummary({ favorites: 4, playlists: 0, plays: 9 }), 'Added 4 favorites and 9 plays.');
});

test('says when the backup held nothing new', () => {
  assert.equal(restoreSummary({ favorites: 0, playlists: 0, plays: 0 }), 'Nothing new: everything in this backup is already here.');
  assert.equal(restoreSummary({}), 'Nothing new: everything in this backup is already here.');
});
