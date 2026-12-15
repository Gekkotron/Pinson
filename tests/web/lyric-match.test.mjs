// Run with: node --test tests/web/
// Every lyric here is made up for the tests.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { bestLyricMatch, lyricLines, lyricQuery } from '../../web/js/lyric-match.js';

const song = { title: 'Paper Lanterns', artists: 'The Quiet Harbour' };
const lines = [
  'Walking down the river road',
  'Counting all the yellow boats',
  '',
  'Oh the lanterns float away',
  'Into the morning grey',
  'Été brûlant sur la côte',
];

const bold = (m) => m.runs.filter((r) => r.bold).map((r) => r.text);

test('a remembered line finds that line, matched words in bold', () => {
  const m = bestLyricMatch('counting all the yellow boats', lines, song);
  assert.equal(m.text, 'Counting all the yellow boats');
  assert.deepEqual(bold(m), ['Counting', 'all', 'the', 'yellow', 'boats']);
  assert.equal(m.runs.map((r) => r.text).join(''), m.text);
});

test('case, accents and punctuation are ignored', () => {
  const m = bestLyricMatch('ETE brulant, sur la cote!', lines, song);
  assert.equal(m.text, 'Été brûlant sur la côte');
  assert.deepEqual(bold(m), ['Été', 'brûlant', 'sur', 'la', 'côte']);
});

test('one typo is allowed in words of 5 letters or more', () => {
  const m = bestLyricMatch('countng all the yelow boats', lines, song);
  assert.equal(m.text, 'Counting all the yellow boats');
  assert.deepEqual(bold(m), ['Counting', 'all', 'the', 'yellow', 'boats']);
});

test('short words must match exactly', () => {
  // "al" and "tha" are not "all" and "the"; the long words still match with a typo: 3 of 5
  const m = bestLyricMatch('countng al tha yelow boats', lines, song);
  assert.deepEqual(bold(m), ['Counting', 'yellow', 'boats']);
  // "bots" has 4 letters, so it is not "boats": 2 of 5
  assert.equal(bestLyricMatch('countng al tha yelow bots', lines, song), null);
});

test('a line that spans two lyric lines shows both', () => {
  const m = bestLyricMatch('float away into the morning', lines, song);
  assert.equal(m.text, 'Oh the lanterns float away / Into the morning grey');
  assert.deepEqual(bold(m), ['float', 'away', 'Into', 'the', 'morning']);
});

test('one line is preferred over two when it matches as much', () => {
  const m = bestLyricMatch('the lanterns float', lines, song);
  assert.equal(m.text, 'Oh the lanterns float away');
});

test('an empty line breaks a pair', () => {
  // "boats" ends line 2, "oh" starts line 4, with a blank line between them: no 6-word pair
  assert.equal(bestLyricMatch('all the yellow boats oh lanterns', lines, song).text, 'Counting all the yellow boats');
});

test('fewer than 3 matching words shows nothing', () => {
  assert.equal(bestLyricMatch('river song blue sky', lines, song), null);
});

test('matching words must be at least 60% of the query', () => {
  // 3 of 6 words match: 50%
  assert.equal(bestLyricMatch('yellow boats counting purple cats dancing', lines, song), null);
  // 3 of 5: 60%
  assert.ok(bestLyricMatch('yellow boats counting purple cats', lines, song));
});

test('a title or artist search is not a lyric search', () => {
  const titled = { title: 'Counting All The Yellow Boats', artists: 'The Quiet Harbour' };
  assert.equal(bestLyricMatch('counting all the yellow boats', lines, titled), null);
  assert.equal(bestLyricMatch('the quiet harbour lanterns', ['the quiet harbour lanterns glow'], song), null);
});

test('queries under 3 words never match', () => {
  assert.equal(bestLyricMatch('yellow boats', lines, song), null);
  assert.equal(lyricQuery('yellow boats'), false);
  assert.equal(lyricQuery("  d'la joie ici "), true);
  assert.equal(lyricQuery('a b c'), true);
});

test('a word that folds to nothing is no word', () => {
  // "❤️" is U+2764 (a symbol) then U+FE0F (a mark): the mark alone folds to "".
  assert.equal(lyricQuery('❤️❤️❤️'), false);
  assert.equal(lyricQuery('love you ❤️'), false);
  assert.equal(bestLyricMatch('yellow ❤️ ❤️ ❤️', ['❤️ ❤️ ❤️ boats'], song), null);
});

test('hangul syllables stay whole', () => {
  // Two syllables get no typo, so 사랑 (love) is not 사람 (person).
  assert.ok(bestLyricMatch('우리 사람 이야기', ['우리 사람 이야기'], song));
  assert.equal(bestLyricMatch('우리 사랑 이야기', ['우리 사람 이야기'], song), null);
  // Lyrics stored as conjoining jamo (NFD) still match.
  assert.ok(bestLyricMatch('우리 사랑 이야기', [`우리 ${'사랑'.normalize('NFD')} 이야기`], song));
});

test('no lyrics, blank query: nothing', () => {
  assert.equal(bestLyricMatch('counting all the yellow boats', [], song), null);
  assert.equal(bestLyricMatch('   ', lines, song), null);
});

test('lyricLines takes synced lines, else plain text, never an instrumental', () => {
  assert.deepEqual(lyricLines({ synced: true, lines: [{ timeMs: 0, text: 'a b' }, { timeMs: 9, text: 'c' }] }), ['a b', 'c']);
  assert.deepEqual(lyricLines({ synced: false, lines: [], plain: 'one\r\ntwo\n' }), ['one', 'two', '']);
  assert.deepEqual(lyricLines({ instrumental: true, synced: false, lines: [], plain: null }), []);
  assert.deepEqual(lyricLines(null), []);
});
