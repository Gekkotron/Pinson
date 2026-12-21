// Word-by-word timing of a synced lyric line, for the karaoke highlight of the line being sung.
// LRCLIB rarely has word stamps (`words` in /api/lyrics): most lines only have a start time, so the
// words get estimated times, the line's time shared out by word length.

/** The most a letter is given when a line's words are timed by estimate, in ms (a slow ballad). */
export const MAX_MS_PER_LETTER = 250;

// Chinese and Japanese are written without spaces: each character is timed on its own.
const SPLIT_CHARS = /([\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}]\s*)/u;

/**
 * The words of `line` ({timeMs, text, words?}) with their start times: [{timeMs, text}]. Each word
 * keeps the spaces after it, so the words joined are the trimmed line. Without word stamps, the time
 * from the line's start to `nextMs` (the next line's start, or undefined for the last line) is shared
 * out by letter count (+1 per word for the gap), and never more than MAX_MS_PER_LETTER a share: a long
 * pause after the line does not slow its words down.
 */
export function lineWords(line, nextMs) {
  if (line.words && line.words.length) return line.words.map((w) => ({ timeMs: w.timeMs, text: w.text }));
  const tokens = [];
  for (const token of line.text.trim().match(/\S+\s*/g) || []) {
    for (const part of token.split(SPLIT_CHARS)) if (part) tokens.push(part);
  }
  if (!tokens.length) return [];
  const weights = tokens.map((t) => [...t.trimEnd()].length + 1);
  const total = weights.reduce((a, b) => a + b, 0);
  const room = nextMs > line.timeMs ? nextMs - line.timeMs : Infinity;
  const span = Math.min(room, total * MAX_MS_PER_LETTER);
  let before = 0;
  return tokens.map((text, i) => {
    const timeMs = line.timeMs + Math.round((span * before) / total);
    before += weights[i];
    return { timeMs, text };
  });
}

/** Index of the last word of `words` started at `pos` (ms), or -1 before the first. */
export function wordAt(words, pos) {
  let idx = -1;
  for (let i = 0; i < words.length && words[i].timeMs <= pos; i++) idx = i;
  return idx;
}
