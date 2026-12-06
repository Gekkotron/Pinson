// Run with: node --test tests/web/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { searchErrorInfo } from '../../web/js/search-error.js';

const err = (status, message) => Object.assign(new Error(message), { status });

test('a YouTube Music failure gets a plain sentence, the raw text goes to details', () => {
  const raw =
    'search failed: Expected /contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents to contain a /musicShelfRenderer/contents';
  const info = searchErrorInfo(err(502, raw), 'songs');
  assert.equal(info.title, "Couldn't search songs");
  assert.equal(info.text, "YouTube Music sent an answer Pinson couldn't read. Try again in a moment.");
  assert.equal(info.icon, 'cloudOff');
  assert.equal(
    info.detail,
    'Expected /contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents to contain a /musicShelfRenderer/contents',
  );
  assert.ok(!info.text.includes('musicShelfRenderer'));
});

test('the title names the section', () => {
  assert.equal(searchErrorInfo(err(502, 'search failed: x'), 'albums').title, "Couldn't search albums");
  assert.equal(searchErrorInfo(err(502, 'search failed: x'), 'artists').title, "Couldn't search artists");
});

test('an unreachable server says so and has no details', () => {
  const info = searchErrorInfo(err(0, 'Server unreachable'), 'songs');
  assert.equal(info.title, "Can't reach Pinson");
  assert.equal(info.text, 'Check that this device is on the home network, then try again.');
  assert.equal(info.detail, '');
});

test('a timeout says it took too long', () => {
  const info = searchErrorInfo(err(504, 'search timed out'), 'playlists');
  assert.equal(info.text, 'YouTube Music took too long to answer. Try again in a moment.');
  assert.equal(info.detail, 'search timed out');
});

test('a rejected query shows the server reason as the sentence', () => {
  const info = searchErrorInfo(err(400, 'q must not be blank'), 'songs');
  assert.equal(info.text, 'q must not be blank');
  assert.equal(info.detail, '', 'no details that repeat the sentence');
  assert.equal(info.icon, 'search');
});

test('any other failure keeps the message in details', () => {
  const info = searchErrorInfo(err(500, 'database is locked'), 'songs');
  assert.equal(info.text, 'Something went wrong on the server. Try again in a moment.');
  assert.equal(info.detail, 'database is locked');
});

test('an error without a status or message still reads well', () => {
  const info = searchErrorInfo(new Error(''), 'songs');
  assert.equal(info.title, "Couldn't search songs");
  assert.equal(info.text, 'Something went wrong on the server. Try again in a moment.');
  assert.equal(info.detail, '');
  assert.equal(searchErrorInfo(undefined, 'songs').detail, '');
});
