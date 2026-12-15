// Search by lyrics: YouTube Music search already finds a song from a line of its lyrics. This
// finds that line in the song's lyrics so the Search page can show why the song came up.
//
// Case, accents and punctuation never count ("d'la" is the words "d" and "la"); a word of 5 or
// more letters may have one typo (a letter added, missing, changed or two swapped). A line is
// shown only when 3 or more query words match and they are at least 60% of the query, and never
// when the query is just the song's title and artists. No line beats a wrong line.

const MIN_WORDS = 3;
const MIN_SHARE = 0.6;
const TYPO_FROM = 5; // letters a query word needs before one typo is allowed
const PAIR = ' / '; // between two neighbouring lyric lines shown together

const WORD = /[\p{L}\p{M}\p{N}]+/gu;
// Marks dropped after NFD; NFC then puts Hangul syllables back together, so a Korean word is
// counted in syllables, not jamo.
const fold = (w) => w.normalize('NFD').replace(/\p{M}/gu, '').normalize('NFC').toLowerCase();

/**
 * Each word of `text` with where it sits: `{ word, start, end }`, `word` folded. A word that
 * folds to nothing (a lone mark, as the U+FE0F of "❤️") is no word.
 */
function words(text) {
  return [...text.matchAll(WORD)]
    .map((m) => ({ word: fold(m[0]), start: m.index, end: m.index + m[0].length }))
    .filter((w) => w.word);
}

/** Whether a search looks long enough to be a lyric line: 3 words or more. */
export function lyricQuery(query) {
  return words(String(query || '')).length >= MIN_WORDS;
}

/** Whether `a` and `b` are one typo apart at most (one edit, or two neighbours swapped). */
function oneTypo(a, b) {
  if (Math.abs(a.length - b.length) > 1) return false;
  let i = 0;
  while (i < a.length && i < b.length && a[i] === b[i]) i++;
  if (i === a.length || i === b.length) return true; // one extra letter at the end
  const rest = (x, y) => a.slice(x) === b.slice(y);
  if (a.length === b.length) return rest(i + 1, i + 1) || (a[i] === b[i + 1] && a[i + 1] === b[i] && rest(i + 2, i + 2));
  return a.length > b.length ? rest(i + 1, i) : rest(i, i + 1);
}

/** Whether query word `q` is lyric word `w`, allowing one typo when `q` is long enough. */
const same = (q, w) => q === w || (q.length >= TYPO_FROM && oneTypo(q, w));

/**
 * The words of `cand` the query words match: each query word, in order, takes the first unused
 * matching word after the last one taken, else any unused one. Returns their indexes.
 */
function align(query, cand) {
  const taken = new Set();
  let from = 0;
  for (const q of query) {
    let at = cand.findIndex((c, i) => i >= from && !taken.has(i) && same(q, c.word));
    if (at < 0) at = cand.findIndex((c, i) => !taken.has(i) && same(q, c.word));
    if (at < 0) continue;
    taken.add(at);
    from = at + 1;
  }
  return taken;
}

/** The text of `lyrics` (a `GET /api/lyrics` answer) line by line; none for an instrumental. */
export function lyricLines(lyrics) {
  if (!lyrics || lyrics.instrumental) return [];
  if (lyrics.synced && lyrics.lines && lyrics.lines.length) return lyrics.lines.map((l) => l.text || '');
  return lyrics.plain ? lyrics.plain.split(/\r?\n/) : [];
}

/**
 * The lyric line `query` matches best in `lines`, or two neighbouring lines joined by " / ",
 * as `{ text, runs: [{ text, bold }] }` with the matched words bold; null when none matches well
 * enough or the query only names `song` (its `title` and `artists`).
 */
export function bestLyricMatch(query, lines, song = {}) {
  const query_ = words(String(query || '')).map((w) => w.word);
  if (query_.length < MIN_WORDS || !lines || !lines.length) return null;
  const named = words(`${song.title || ''} ${song.artists || ''}`);
  if (query_.every((q) => named.some((n) => same(q, n.word)))) return null;

  const need = Math.max(MIN_WORDS, Math.ceil(query_.length * MIN_SHARE - 1e-9));
  let best = null;
  const consider = (text, pair) => {
    const cand = words(text);
    const taken = align(query_, cand);
    if (taken.size < need) return;
    // most words wins; on a tie one line beats two, then the earlier line
    const better = !best || taken.size > best.taken.size || (taken.size === best.taken.size && best.pair && !pair);
    if (better) best = { text, cand, taken, pair };
  };
  lines.forEach((line, i) => {
    if (!line.trim()) return;
    consider(line.trim(), false);
    const next = lines[i + 1];
    if (next && next.trim()) consider(line.trim() + PAIR + next.trim(), true);
  });
  if (!best) return null;

  const runs = [];
  let at = 0;
  const push = (text, bold) => text && runs.push({ text, bold });
  [...best.taken]
    .sort((a, b) => a - b)
    .forEach((i) => {
      const w = best.cand[i];
      push(best.text.slice(at, w.start), false);
      push(best.text.slice(w.start, w.end), true);
      at = w.end;
    });
  push(best.text.slice(at), false);
  return { text: best.text, runs };
}
