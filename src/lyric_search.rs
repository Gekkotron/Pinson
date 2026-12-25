//! Search by lyrics inside the songs Pinson already knows.
//!
//! Songs played or favorited get their lyrics fetched in the background ([`spawn_sweeper`])
//! and stored (`song_lyrics`, one row per video id). [`StoredLyrics::search`] then looks for the
//! lines a query matches without asking YouTube Music or LRCLIB anything, so it works offline.
//!
//! A query is a few remembered words, not an exact line, so a line matches when most of the
//! query's words are in it (any order, case and accents ignored, and one typo in a word of 5 or
//! more letters, as `lyric-match.js`: a shorter word has too many neighbours, "lune" and "une",
//! "bent" and "vent", to guess which one was meant), and
//! apostrophes only separate words: "d'la" is the words "d" and "la", and the query word "dla"
//! still finds "d'la" (an elided one-letter word joins the word after it). Words are cut and
//! folded as in `lyric-match.js`: a word is letters, digits and combining marks (any
//! General_Category=Mark, wherever it sits), and folding drops every mark after NFD, so "e"
//! then U+0301, Hebrew points and Arabic harakat count for nothing. Folding recomposes (NFC)
//! afterwards, so Hangul syllables stay whole, and a word left empty (a lone mark, as the
//! U+FE0F of "❤️") is no word.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::Serialize;
use tokio::task::JoinHandle;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::db::Db;
use crate::fuzzy::fold;
use crate::lyrics::{Lyrics, LyricsQuery, LyricsService};
use crate::song::Song;

/// Words a query needs before it can be a lyric line (shorter ones are just searches).
pub const MIN_WORDS: usize = 3;
/// The share of the query's words a line must have.
const MIN_SHARE: f64 = 0.6;
/// Letters a query word needs before one typo is allowed (`TYPO_FROM` in lyric-match.js).
const TYPO_FROM: usize = 5;
/// Query words kept at most (about two lyric lines): a longer query is cut there, which bounds
/// the work one search does on every stored line.
pub const MAX_QUERY_WORDS: usize = 20;
/// Songs a search lists at most.
pub const MAX_HITS: usize = 10;
/// Between two neighbouring lyric lines shown together.
const PAIR: &str = " / ";
/// A song with no lyrics found is asked again after this long.
const RETRY_EMPTY_SECS: i64 = 7 * 24 * 3600;
/// A song whose fetch failed (lyrics service unreachable) waits this long for another try.
const RETRY_FAILED: Duration = Duration::from_secs(3600);
/// Songs fetched per sweep.
const BATCH: usize = 20;
/// Pause between two fetches, to go easy on LRCLIB.
const FETCH_PAUSE: Duration = Duration::from_millis(1500);
/// After start, before the first sweep.
const FIRST_SWEEP: Duration = Duration::from_secs(20);
/// Between sweeps when a sweep found nothing left to do, and when it filled its batch.
pub const IDLE_EVERY: Duration = Duration::from_secs(300);
const BUSY_EVERY: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- matching

/// One word of a text: where it sits in the text, and its folded letters.
#[derive(Debug, Clone)]
struct Word {
    start: usize,
    end: usize,
    chars: Vec<char>,
}

fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut from: Option<usize> = None;
    let mut push = |start: usize, end: usize| {
        // Marks count for nothing, like the precomposed accents fold() drops. NFC then puts
        // back together what NFD split without a mark: Hangul syllables, so a Korean word is
        // counted (typo budget, elision) in syllables, not jamo.
        let folded: String = fold(&text[start..end])
            .nfd()
            .filter(|c| !is_combining_mark(*c))
            .nfc()
            .collect();
        // Only marks ("❤️" is a symbol then U+FE0F): no letter to match, so no word.
        if folded.is_empty() {
            return;
        }
        out.push(Word {
            start,
            end,
            chars: folded.chars().collect(),
        });
    };
    for (i, c) in text.char_indices() {
        let in_word = c.is_alphanumeric() || is_combining_mark(c);
        match (in_word, from) {
            (true, None) => from = Some(i),
            (false, Some(start)) => {
                push(start, i);
                from = None;
            }
            _ => {}
        }
    }
    if let Some(start) = from {
        push(start, text.len());
    }
    out
}

/// What a line's word can be compared to: a word, or an elided one-letter word and the word
/// after it ("j'ai" as "jai"), covering words `first..=last`.
struct Unit {
    first: usize,
    last: usize,
    chars: Vec<char>,
}

fn units(line: &[Word]) -> Vec<Unit> {
    let mut out: Vec<Unit> = line
        .iter()
        .enumerate()
        .map(|(i, w)| Unit {
            first: i,
            last: i,
            chars: w.chars.clone(),
        })
        .collect();
    for (i, pair) in line.windows(2).enumerate() {
        if pair[0].chars.len() == 1 {
            let mut chars = pair[0].chars.clone();
            chars.extend(&pair[1].chars);
            out.push(Unit {
                first: i,
                last: i + 1,
                chars,
            });
        }
    }
    out
}

/// The fewest typos (insertions, deletions, replacements, swaps of neighbours) that turn `a` into `b`.
fn distance(a: &[char], b: &[char]) -> usize {
    let w = b.len() + 1;
    let mut d = vec![0usize; (a.len() + 1) * w];
    for i in 0..=a.len() {
        d[i * w] = i;
    }
    for (j, cell) in d[..w].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[(i - 1) * w + j] + 1)
                .min(d[i * w + j - 1] + 1)
                .min(d[(i - 1) * w + j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[(i - 2) * w + j - 2] + 1);
            }
            d[i * w + j] = best;
        }
    }
    d[a.len() * w + b.len()]
}

/// The typos between query word `q` and lyric word `w`, or `None` when it is not that word.
fn typos(q: &Word, w: &[char]) -> Option<usize> {
    if q.chars == w {
        return Some(0);
    }
    if q.chars.len() < TYPO_FROM || q.chars.len().abs_diff(w.len()) > 1 {
        return None;
    }
    (distance(&q.chars, w) == 1).then_some(1)
}

/// How a line answers a query.
struct Alignment {
    /// Lyric words the query's words matched.
    taken: Vec<usize>,
    /// Query words matched.
    matched: usize,
    typos: usize,
}

/// Each query word, in order, takes the first unused matching unit after the last one taken,
/// else any unused one.
fn align(query: &[Word], line: &[Word]) -> Alignment {
    let units = units(line);
    let mut used = vec![false; line.len()];
    let (mut matched, mut total_typos, mut from) = (0, 0, 0);
    for q in query {
        let mut pick: Option<(usize, usize)> = None; // (unit, typos)
        for pass in 0..2 {
            pick = units.iter().enumerate().find_map(|(i, u)| {
                let free = (u.first..=u.last).all(|k| !used[k]);
                let ahead = pass == 1 || u.first >= from;
                if !free || !ahead {
                    return None;
                }
                typos(q, &u.chars).map(|t| (i, t))
            });
            if pick.is_some() {
                break;
            }
        }
        if let Some((i, t)) = pick {
            let u = &units[i];
            (u.first..=u.last).for_each(|k| used[k] = true);
            from = u.last + 1;
            matched += 1;
            total_typos += t;
        }
    }
    Alignment {
        taken: (0..line.len()).filter(|k| used[*k]).collect(),
        matched,
        typos: total_typos,
    }
}

/// A piece of the matched line; the words the query matched are bold.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Run {
    pub text: String,
    pub bold: bool,
}

/// The lyric line (or two neighbouring lines joined by " / ") that best matches a query.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LineMatch {
    pub text: String,
    pub runs: Vec<Run>,
    #[serde(skip)]
    matched: usize,
    #[serde(skip)]
    typos: usize,
}

/// A prepared lyric query.
pub struct LyricQuery {
    words: Vec<Word>,
    need: usize,
}

impl LyricQuery {
    /// `None` when the text has fewer than [`MIN_WORDS`] words. Keeps the first
    /// [`MAX_QUERY_WORDS`] words.
    pub fn new(text: &str) -> Option<LyricQuery> {
        let mut words = words(text);
        words.truncate(MAX_QUERY_WORDS);
        if words.len() < MIN_WORDS {
            return None;
        }
        let need = MIN_WORDS.max((words.len() as f64 * MIN_SHARE - 1e-9).ceil() as usize);
        Some(LyricQuery { words, need })
    }

    /// Whether every query word is a word of the song's title or artists: the search was the
    /// song's name, and its lyrics have nothing to add.
    fn names(&self, title: &str, artists: &str) -> bool {
        let named = words(&format!("{title} {artists}"));
        self.words
            .iter()
            .all(|q| named.iter().any(|n| typos(q, &n.chars).is_some()))
    }

    /// The best line of `text` (one lyric line per line), if one matches well enough. Most
    /// words win, then fewest typos, then one line over two, then the earlier.
    pub fn best_line(&self, text: &str) -> Option<LineMatch> {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let mut best: Option<(LineMatch, bool)> = None;
        let mut consider = |shown: String, pair: bool| {
            let line = words(&shown);
            // Each matched query word takes at least one lyric word.
            if line.len() < self.need {
                return;
            }
            let al = align(&self.words, &line);
            if al.matched < self.need {
                return;
            }
            let better = best.as_ref().is_none_or(|(b, b_pair)| {
                (al.matched, std::cmp::Reverse(al.typos), !pair)
                    > (b.matched, std::cmp::Reverse(b.typos), !*b_pair)
            });
            if better {
                best = Some((
                    LineMatch {
                        runs: runs(&shown, &line, &al.taken),
                        text: shown,
                        matched: al.matched,
                        typos: al.typos,
                    },
                    pair,
                ));
            }
        };
        for (i, line) in lines.iter().enumerate() {
            consider((*line).to_owned(), false);
            if let Some(next) = lines.get(i + 1) {
                consider(format!("{line}{PAIR}{next}"), true);
            }
        }
        best.map(|(m, _)| m)
    }
}

fn runs(text: &str, line: &[Word], taken: &[usize]) -> Vec<Run> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut push = |s: &str, bold: bool| {
        if !s.is_empty() {
            out.push(Run {
                text: s.to_owned(),
                bold,
            });
        }
    };
    for &k in taken {
        push(&text[at..line[k].start], false);
        push(&text[line[k].start..line[k].end], true);
        at = line[k].end;
    }
    push(&text[at..], false);
    out
}

// ----------------------------------------------------------------- storage

/// A song of the library and the line of its lyrics a search matched.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LyricHit {
    pub song: Song,
    pub line: String,
    pub runs: Vec<Run>,
}

/// The lyrics of the library's songs, in the shared database.
#[derive(Clone)]
pub struct StoredLyrics {
    db: Db,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The lines of `lyrics` as stored: text only, one per line, blank lines left out; empty for an
/// instrumental song.
pub fn stored_text(lyrics: &Lyrics) -> String {
    if lyrics.instrumental {
        return String::new();
    }
    let lines: Vec<&str> = if lyrics.synced && !lyrics.lines.is_empty() {
        lyrics.lines.iter().map(|l| l.text.as_str()).collect()
    } else {
        lyrics.plain.as_deref().unwrap_or("").lines().collect()
    };
    lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

impl StoredLyrics {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Keeps `text` (see [`stored_text`]; empty when the song has none) for a song.
    pub fn save(&self, video_id: &str, text: &str, now: i64) -> anyhow::Result<()> {
        self.db.with(|c| {
            c.execute(
                "INSERT INTO song_lyrics (video_id, text, fetched_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(video_id) DO UPDATE SET text = excluded.text, fetched_at = excluded.fetched_at",
                (video_id, text, now),
            )
            .map(|_| ())
        })
    }

    /// How many songs have lyrics stored (not counting the empty rows).
    pub fn count(&self) -> anyhow::Result<usize> {
        self.db
            .with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM song_lyrics WHERE text <> ''",
                    [],
                    |r| r.get::<_, i64>(0),
                )
            })
            .map(|n| n as usize)
    }

    /// Songs played or favorited that have no lyrics yet (newest first): never asked, or found
    /// empty over a week ago (`now`).
    pub fn pending(&self, limit: usize, now: i64) -> anyhow::Result<Vec<LyricsQuery>> {
        self.db.with(|c| {
            c.prepare(
                "SELECT s.video_id, s.title, s.artists, s.album, s.duration_secs FROM songs s
                 WHERE s.video_id IS NOT NULL
                   AND (EXISTS (SELECT 1 FROM history h WHERE h.song_id = s.id)
                        OR EXISTS (SELECT 1 FROM playlist_songs ps
                                   JOIN playlists p ON p.id = ps.playlist_id
                                   WHERE ps.song_id = s.id AND p.kind = 'favorites'))
                   AND NOT EXISTS (SELECT 1 FROM song_lyrics l WHERE l.video_id = s.video_id
                                   AND (l.text <> '' OR l.fetched_at > ?1))
                 ORDER BY s.id DESC LIMIT ?2",
            )?
            .query_map((now - RETRY_EMPTY_SECS, limit as i64), |r| {
                Ok(LyricsQuery {
                    video_id: r.get(0)?,
                    title: r.get(1)?,
                    artists: r.get(2)?,
                    album: r.get(3)?,
                    duration_secs: r.get(4)?,
                })
            })?
            .collect()
        })
    }

    /// The songs whose stored lyrics have a line `query` matches, best first. Blocking: the
    /// matching runs after the database lock is released, but it still reads every lyric.
    pub fn search(&self, query: &str) -> anyhow::Result<Vec<LyricHit>> {
        let Some(query) = LyricQuery::new(query) else {
            return Ok(Vec::new());
        };
        let rows: Vec<(Song, String)> = self.db.with(|c| {
            c.prepare(
                "SELECT s.video_id, s.title, s.artists, s.album, s.duration_secs, s.artwork_url, l.text
                 FROM song_lyrics l JOIN songs s ON s.video_id = l.video_id WHERE l.text <> ''",
            )?
            .query_map([], |r| {
                Ok((
                    Song {
                        video_id: r.get(0)?,
                        title: r.get(1)?,
                        artists: r.get(2)?,
                        album: r.get(3)?,
                        duration_secs: r.get(4)?,
                        artwork_url: r.get(5)?,
                    },
                    r.get(6)?,
                ))
            })?
            .collect()
        })?;
        let mut hits: Vec<(LineMatch, Song)> = rows
            .into_iter()
            .filter(|(song, _)| !query.names(&song.title, &song.artists))
            .filter_map(|(song, text)| query.best_line(&text).map(|m| (m, song)))
            .collect();
        hits.sort_by(|(a, _), (b, _)| b.matched.cmp(&a.matched).then(a.typos.cmp(&b.typos)));
        hits.truncate(MAX_HITS);
        Ok(hits
            .into_iter()
            .map(|(m, song)| LyricHit {
                song,
                line: m.text,
                runs: m.runs,
            })
            .collect())
    }
}

// ------------------------------------------------------------ background fetch

/// Where lyrics come from (the lyrics service; a fake in tests).
#[async_trait]
pub trait LyricFetcher: Send + Sync {
    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>>;
}

#[async_trait]
impl LyricFetcher for LyricsService {
    /// Only the text is stored, so the first source with any will do. Leaves the lyrics view's
    /// cache as it is: the sweeper would push out the song on screen.
    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        self.any_text(q).await
    }
}

/// Fetches and stores the lyrics of up to [`BATCH`] songs that have none, `pause` apart.
/// A song whose fetch fails is left for a later sweep (and skipped for an hour, so it can't
/// starve the others). Returns how many songs it tried.
pub async fn sweep(
    store: &StoredLyrics,
    fetcher: &dyn LyricFetcher,
    failed: &mut HashMap<String, Instant>,
    pause: Duration,
) -> anyhow::Result<usize> {
    failed.retain(|_, at| at.elapsed() < RETRY_FAILED);
    let pending: Vec<LyricsQuery> = store
        .pending(BATCH + failed.len(), unix_now())?
        .into_iter()
        .filter(|q| !failed.contains_key(&q.video_id))
        .take(BATCH)
        .collect();
    for (i, q) in pending.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(pause).await;
        }
        match fetcher.fetch(q).await {
            Ok(found) => {
                let text = found.as_ref().map(stored_text).unwrap_or_default();
                store.save(&q.video_id, &text, unix_now())?;
            }
            Err(e) => {
                tracing::debug!("lyrics of {} not fetched: {e:#}", q.video_id);
                failed.insert(q.video_id.clone(), Instant::now());
            }
        }
    }
    Ok(pending.len())
}

/// Keeps the lyrics of played and favorite songs stored. Runs until aborted.
pub fn spawn_sweeper(db: Db, lyrics: Arc<LyricsService>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let store = StoredLyrics::new(db);
        let mut failed = HashMap::new();
        let mut wait = FIRST_SWEEP;
        loop {
            tokio::time::sleep(wait).await;
            wait = match sweep(&store, lyrics.as_ref(), &mut failed, FETCH_PAUSE).await {
                Ok(n) if n >= BATCH => BUSY_EVERY,
                Ok(_) => IDLE_EVERY,
                Err(e) => {
                    tracing::warn!("storing song lyrics: {e:#}");
                    IDLE_EVERY
                }
            };
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::favorites::Favorites;
    use crate::history::History;
    use crate::lyrics::{LRCLIB, LyricLine};

    // Made-up lines only: never real lyrics.
    const HARBOUR: &str = "Silver kites above the harbour\nWe were counting paper boats\nLanterns drifting down the river\nTell me where the morning goes";

    fn song(id: &str, title: &str, artists: &str) -> Song {
        Song {
            video_id: id.into(),
            title: title.into(),
            artists: artists.into(),
            album: None,
            duration_secs: Some(200),
            artwork_url: None,
        }
    }

    fn hit_line(text: &str, query: &str) -> Option<String> {
        LyricQuery::new(query)?.best_line(text).map(|m| m.text)
    }

    #[test]
    fn two_words_are_not_a_lyric_search() {
        assert!(LyricQuery::new("paper boats").is_none());
        assert!(LyricQuery::new("  ").is_none());
        assert!(LyricQuery::new("counting paper boats").is_some());
    }

    #[test]
    fn finds_the_line_even_with_typos_accents_and_case() {
        assert_eq!(
            hit_line(HARBOUR, "we were counting paper boats").as_deref(),
            Some("We were counting paper boats")
        );
        assert_eq!(
            hit_line(HARBOUR, "COUNTIN PAPER BOATS").as_deref(),
            Some("We were counting paper boats"),
            "a letter missing"
        );
        assert_eq!(
            hit_line(HARBOUR, "silvér kites abvoe the harbour").as_deref(),
            Some("Silver kites above the harbour"),
            "accent and a swap"
        );
    }

    #[test]
    fn a_misremembered_line_still_matches_on_most_words() {
        // 3 of its 4 words are in the line
        assert_eq!(
            hit_line(HARBOUR, "lanterns floating down river").as_deref(),
            Some("Lanterns drifting down the river")
        );
        // 2 of 4 is not enough
        assert_eq!(hit_line(HARBOUR, "lanterns floating over water"), None);
    }

    #[test]
    fn short_words_must_be_exact() {
        assert_eq!(hit_line("the cat sat on it", "the cot sat"), None);
        assert!(hit_line("the cat sat on it", "the cat sat").is_some());
    }

    #[test]
    fn a_four_letter_word_is_never_matched_by_a_typo() {
        // An artist and a title searched: "lune" is not "une", "bent" is not "vent" or "sent",
        // and "amel" is not "a mal". Each line used to reach 3 of 5 words through these.
        let query = "amel bent viser la lune";
        assert_eq!(hit_line("Sous la lune un peu de vent", query), None);
        assert_eq!(
            hit_line("Elle a mal quand la nuit tombe sur une ville", query),
            None
        );
        assert_eq!(hit_line("Dans la zone on sent une odeur", query), None);
        assert_eq!(
            hit_line("Ce soir on va viser la lune", query).as_deref(),
            Some("Ce soir on va viser la lune")
        );
    }

    #[test]
    fn a_long_word_has_one_typo_at_most() {
        // 5+ letters: one typo, as lyric-match.js. "lanterms" and "drifitng" are one away,
        // "lnatrens" two (two swaps), so it no longer counts and 2 of 3 words is too few.
        assert!(hit_line(HARBOUR, "lanterms drifitng down").is_some());
        assert_eq!(hit_line(HARBOUR, "lnatrens drifitng down"), None);
    }

    #[test]
    fn an_elision_can_be_left_out_or_typed_apart() {
        let text = "Qu'on danse sous la pluie\nJ'ai gardé la clé";
        assert_eq!(
            hit_line(text, "jai garde la cle").as_deref(),
            Some("J'ai gardé la clé"),
            "the apostrophe left out"
        );
        assert_eq!(
            hit_line(text, "j'ai gardé la clé").as_deref(),
            Some("J'ai gardé la clé")
        );
        assert_eq!(
            hit_line(text, "quon danse sous pluie").as_deref(),
            Some("Qu'on danse sous la pluie")
        );
    }

    #[test]
    fn decomposed_accents_stay_inside_their_word() {
        // Stored in NFD: each accent is a separate combining mark (U+0301) after its letter.
        let text = "Nous avons de\u{301}cide\u{301} de partir";
        let m = LyricQuery::new("nous avons decide")
            .unwrap()
            .best_line(text)
            .expect("the precomposed query finds the decomposed word");
        assert!(
            m.runs
                .iter()
                .any(|r| r.bold && r.text == "de\u{301}cide\u{301}"),
            "the whole word is bold: {:?}",
            m.runs
        );
    }

    fn folded(text: &str) -> Vec<String> {
        words(text)
            .into_iter()
            .map(|w| w.chars.into_iter().collect())
            .collect()
    }

    #[test]
    fn every_combining_mark_stays_inside_its_word() {
        // Cyrillic titlo (U+0483, Mn) and hundred thousands sign (U+0488, Me): outside the
        // Latin combining blocks, and neither alphanumeric.
        assert_eq!(folded("сл\u{483}во ми\u{488}ръ"), ["слво", "миръ"]);
        // A mark with no letter before it starts a word (and is bold with it), as in
        // lyric-match.js.
        let w = words("a \u{301}bc");
        assert_eq!(
            (w[1].start, w[1].chars.iter().collect::<String>().as_str()),
            (2, "bc")
        );
    }

    #[test]
    fn hebrew_points_and_arabic_harakat_are_ignored_like_accents() {
        // Pointed (vowel marks) vs unpointed spellings of the same made-up line.
        assert_eq!(folded("שָׁלוֹם"), ["שלום"]);
        assert_eq!(folded("كَتَبَ"), ["كتب"]);
        let text = "שָׁלוֹם עַל הַגַּג הַלַּיְלָה\nكَتَبَ الوَلَدُ رِسَالَةً طَوِيلَةً";
        assert_eq!(
            hit_line(text, "שלום על הגג").as_deref(),
            Some("שָׁלוֹם עַל הַגַּג הַלַּיְלָה")
        );
        assert_eq!(
            hit_line(text, "كتب الولد رسالة").as_deref(),
            Some("كَتَبَ الوَلَدُ رِسَالَةً طَوِيلَةً")
        );
    }

    #[test]
    fn a_word_that_folds_to_nothing_is_no_word() {
        // "❤️" is U+2764 (a symbol) then U+FE0F (a mark): the mark alone folds to "".
        assert_eq!(folded("i \u{2764}\u{fe0f} you"), ["i", "you"]);
        assert!(LyricQuery::new("\u{2764}\u{fe0f}\u{2764}\u{fe0f}\u{2764}\u{fe0f}").is_none());
        assert!(LyricQuery::new("love you \u{2764}\u{fe0f}").is_none());
        let q = LyricQuery::new("paper boats \u{2764}\u{fe0f} float").unwrap();
        assert_eq!(q.words.len(), 3);
    }

    #[test]
    fn hangul_syllables_stay_whole() {
        // Stored in NFD, 사랑 is five conjoining jamo: it folds back to two syllables.
        assert_eq!(folded("\u{1109}\u{1161}\u{1105}\u{1161}\u{11bc}"), ["사랑"]);
        // Two syllables get no typo, so 사랑 (love) is not 사람 (person).
        let text = "우리 사람 이야기";
        assert_eq!(hit_line(text, "우리 사람 이야기").as_deref(), Some(text));
        assert_eq!(hit_line(text, "우리 사랑 이야기"), None);
    }

    #[test]
    fn a_very_long_query_keeps_only_its_first_words() {
        let long = format!("counting paper boats {}", "lantern ".repeat(300));
        let q = LyricQuery::new(&long).unwrap();
        assert_eq!(q.words.len(), MAX_QUERY_WORDS);
        assert_eq!(q.words[0].chars.iter().collect::<String>(), "counting");
        assert_eq!(q.need, 12, "60% of the words kept");
    }

    #[test]
    fn a_line_shorter_than_the_need_is_not_a_hit() {
        // 5 query words need 3; "paper boats" alone has only 2 words.
        assert_eq!(
            hit_line("paper boats", "paper boats drifting far away"),
            None
        );
        assert_eq!(
            hit_line("paper boats drifting", "paper boats drifting far away").as_deref(),
            Some("paper boats drifting")
        );
    }

    #[test]
    fn words_in_any_order_and_the_matched_ones_are_bold() {
        let m = LyricQuery::new("boats paper counting")
            .unwrap()
            .best_line(HARBOUR)
            .unwrap();
        assert_eq!(m.text, "We were counting paper boats");
        assert_eq!(
            m.runs,
            vec![
                Run {
                    text: "We were ".into(),
                    bold: false
                },
                Run {
                    text: "counting".into(),
                    bold: true
                },
                Run {
                    text: " ".into(),
                    bold: false
                },
                Run {
                    text: "paper".into(),
                    bold: true
                },
                Run {
                    text: " ".into(),
                    bold: false
                },
                Run {
                    text: "boats".into(),
                    bold: true
                },
            ]
        );
    }

    #[test]
    fn two_neighbouring_lines_can_answer_together() {
        let m = LyricQuery::new("paper boats lanterns drifting")
            .unwrap()
            .best_line(HARBOUR)
            .unwrap();
        assert_eq!(
            m.text,
            "We were counting paper boats / Lanterns drifting down the river"
        );
    }

    #[test]
    fn one_line_beats_two_on_a_tie() {
        assert_eq!(
            hit_line("blue horses run\nblue horses run again", "blue horses run").as_deref(),
            Some("blue horses run")
        );
    }

    #[test]
    fn a_query_that_names_the_song_is_not_a_lyric_hit() {
        let q = LyricQuery::new("paper boats harbour").unwrap();
        assert!(q.names("Paper Boats", "Harbour Lights"));
        assert!(!q.names("Another Song", "Someone"));
    }

    #[test]
    fn stored_text_keeps_only_the_words() {
        let synced = Lyrics {
            video_id: "v".into(),
            source: LRCLIB,
            synced: true,
            lines: vec![
                LyricLine {
                    time_ms: 1,
                    text: "one".into(),
                    words: Vec::new(),
                },
                LyricLine {
                    time_ms: 2,
                    text: "  ".into(),
                    words: Vec::new(),
                },
                LyricLine {
                    time_ms: 3,
                    text: " two ".into(),
                    words: Vec::new(),
                },
            ],
            plain: Some("ignored".into()),
            instrumental: false,
        };
        assert_eq!(stored_text(&synced), "one\ntwo");
        let plain = Lyrics {
            synced: false,
            lines: vec![],
            plain: Some("a\n\nb\r\nc".into()),
            ..synced.clone()
        };
        assert_eq!(stored_text(&plain), "a\nb\nc");
        let instrumental = Lyrics {
            instrumental: true,
            ..plain
        };
        assert_eq!(stored_text(&instrumental), "");
    }

    fn library() -> (Db, StoredLyrics) {
        let db = Db::in_memory();
        (db.clone(), StoredLyrics::new(db))
    }

    #[test]
    fn search_lists_the_matching_songs_best_first() {
        let (db, store) = library();
        let history = History::new(db);
        for s in [
            song("aaaaaaaaaaa", "Harbour Kites", "The Lamps"),
            song("bbbbbbbbbbb", "Night Ferry", "Reeds"),
            song("ccccccccccc", "Quiet Hours", "Moss"),
        ] {
            history.record(&s).unwrap();
        }
        store.save("aaaaaaaaaaa", HARBOUR, 1).unwrap();
        store
            .save(
                "bbbbbbbbbbb",
                "Counting paper boatz tonight\nHold the lantern high",
                1,
            )
            .unwrap();
        store.save("ccccccccccc", "", 1).unwrap();

        let hits = store.search("counting paper boats").unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].song.video_id, "aaaaaaaaaaa",
            "no typo beats one typo"
        );
        assert_eq!(hits[0].line, "We were counting paper boats");
        assert!(hits[0].runs.iter().any(|r| r.bold && r.text == "paper"));
    }

    #[test]
    fn search_skips_songs_named_by_the_query_and_short_queries() {
        let (db, store) = library();
        History::new(db)
            .record(&song("aaaaaaaaaaa", "Counting Paper Boats", "Reeds"))
            .unwrap();
        store.save("aaaaaaaaaaa", HARBOUR, 1).unwrap();
        assert!(store.search("counting paper boats").unwrap().is_empty());
        assert!(store.search("paper boats").unwrap().is_empty());
    }

    #[test]
    fn pending_are_played_or_favorite_songs_without_lyrics() {
        let (db, store) = library();
        let history = History::new(db.clone());
        let favorites = Favorites::open(db.clone()).unwrap();
        history.record(&song("aaaaaaaaaaa", "Played", "A")).unwrap();
        history
            .record(&song("bbbbbbbbbbb", "Played too", "A"))
            .unwrap();
        favorites.add(song("ccccccccccc", "Loved", "B")).unwrap();
        // known to the library, but neither played nor favorite
        db.with(|c| {
            let tx = c.transaction()?;
            crate::db::register_song(&tx, &song("ddddddddddd", "Only in a playlist", "C"))?;
            tx.commit()
        })
        .unwrap();

        let ids = |now| -> Vec<String> {
            store
                .pending(50, now)
                .unwrap()
                .into_iter()
                .map(|q| q.video_id)
                .collect()
        };
        assert_eq!(ids(100), ["ccccccccccc", "bbbbbbbbbbb", "aaaaaaaaaaa"]);

        store.save("bbbbbbbbbbb", HARBOUR, 100).unwrap();
        store.save("aaaaaaaaaaa", "", 100).unwrap(); // looked, found none
        assert_eq!(ids(100), ["ccccccccccc"]);
        // an empty answer is asked again after a week; a stored one never
        assert_eq!(
            ids(100 + RETRY_EMPTY_SECS + 1),
            ["ccccccccccc", "aaaaaaaaaaa"]
        );
        assert_eq!(store.count().unwrap(), 1);
    }

    #[derive(Default)]
    struct FakeFetcher {
        fail: Mutex<Vec<String>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LyricFetcher for FakeFetcher {
        async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.lock().unwrap().contains(&q.video_id) {
                anyhow::bail!("service down");
            }
            if q.title == "Silent" {
                return Ok(None);
            }
            Ok(Some(Lyrics {
                video_id: q.video_id.clone(),
                source: LRCLIB,
                synced: false,
                lines: vec![],
                plain: Some(HARBOUR.into()),
                instrumental: false,
            }))
        }
    }

    #[tokio::test]
    async fn a_sweep_stores_lyrics_and_remembers_songs_without() {
        let (db, store) = library();
        let history = History::new(db);
        history
            .record(&song("aaaaaaaaaaa", "Harbour", "A"))
            .unwrap();
        history.record(&song("bbbbbbbbbbb", "Silent", "B")).unwrap();
        let fetcher = FakeFetcher::default();
        let mut failed = HashMap::new();

        let tried = sweep(&store, &fetcher, &mut failed, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(tried, 2);
        assert_eq!(store.count().unwrap(), 1);
        assert_eq!(store.search("counting paper boats").unwrap().len(), 1);

        // nothing left to ask: no more calls
        let tried = sweep(&store, &fetcher, &mut failed, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(tried, 0);
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failed_fetch_is_not_stored_and_not_retried_at_once() {
        let (db, store) = library();
        History::new(db)
            .record(&song("aaaaaaaaaaa", "Harbour", "A"))
            .unwrap();
        let fetcher = FakeFetcher::default();
        fetcher.fail.lock().unwrap().push("aaaaaaaaaaa".into());
        let mut failed = HashMap::new();

        assert_eq!(
            sweep(&store, &fetcher, &mut failed, Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store.pending(10, unix_now()).unwrap().len(),
            1,
            "still pending"
        );
        // the next sweep leaves it for later, so it can't starve other songs
        assert_eq!(
            sweep(&store, &fetcher, &mut failed, Duration::ZERO)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    }
}
