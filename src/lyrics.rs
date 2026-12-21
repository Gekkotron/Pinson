//! Lyrics for a song: synced from LRCLIB, else plain from LRCLIB, else plain
//! from YouTube Music (see `docs/api.md`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;

/// Most songs whose lyrics (or lack of them) are remembered.
const CACHE_ENTRIES: usize = 200;
/// How far an LRCLIB record's length may differ from the song's.
const DURATION_TOLERANCE_SECS: f64 = 3.0;
/// Synced uploads of one cut needed before their line times are put to a vote: with fewer, one
/// sloppy upload can't be told from a good one.
const VOTE_MIN_RECORDS: usize = 3;
/// The vote's winner must sit this close (median, ms) to the other uploads to count as agreed.
const VOTE_AGREE_MS: u64 = 400;
/// …and this much closer than the record LRCLIB matched, which keeps it on anything less.
const VOTE_MARGIN_MS: u64 = 300;
/// Uploads that agree still differ by a few ms, so scores this close to the best (ms) count as a
/// tie, which goes to the upload with the most sung lines.
const VOTE_TIE_MS: u64 = 100;
/// How alike an upload's words must be to the matched record's (Dice, 0–1) to get a vote: other
/// songs from the fuzzy search, translations and romanisations stay out, and so do partial uploads.
const VOTE_MIN_TEXT_SIMILARITY: f64 = 0.6;
/// Sung lines an upload needs, as a share (percent) of the matched record's, to get a vote. An
/// upload that drops its last chorus or outro passes the text check and times like the full ones
/// on the lines it has, but serving it would end the lyrics early.
const VOTE_MIN_LINE_SHARE_PERCENT: usize = 90;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
    /// The line's words with their own start times, when the LRC has word stamps
    /// (`<mm:ss.xx>word`, "enhanced LRC"). Joined, their texts give `text`. Empty otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<LyricWord>,
}

/// One timed piece of a line: a word with its trailing space, or a syllable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricWord {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LyricsSource {
    Lrclib,
    Youtube,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lyrics {
    pub video_id: String,
    pub source: LyricsSource,
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    pub plain: Option<String>,
    pub instrumental: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsQuery {
    pub video_id: String,
    pub title: String,
    pub artists: String,
    pub album: Option<String>,
    pub duration_secs: Option<u32>,
}

/// One `[mm:ss.xx]` stamp at the start of `s`: (milliseconds, rest).
fn take_stamp(s: &str) -> Option<(u64, &str)> {
    take_stamp_in(s, '[', ']')
}

/// One `open mm:ss.xx close` stamp at the start of `s`: (milliseconds, rest).
fn take_stamp_in(s: &str, open: char, close: char) -> Option<(u64, &str)> {
    let s = s.strip_prefix(open)?;
    let (stamp, rest) = s.split_once(close)?;
    let (min, secs) = stamp.split_once(':')?;
    let (secs, frac) = match secs.split_once('.') {
        Some((s, f)) => (s, f),
        None => (secs, ""),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(min) || !digits(secs) || !(frac.is_empty() || digits(frac)) {
        return None;
    }
    // The fraction is a decimal: ".5" is 500 ms, ".345" is 345 ms.
    let millis: u64 = frac
        .chars()
        .chain("000".chars())
        .take(3)
        .collect::<String>()
        .parse()
        .ok()?;
    // Checked, so a stamp too big for the milliseconds to fit is no stamp rather than a panic.
    let total = min
        .parse::<u64>()
        .ok()?
        .checked_mul(60_000)?
        .checked_add(secs.parse::<u64>().ok()?.checked_mul(1000)?)?
        .checked_add(millis)?;
    Some((total, rest))
}

/// Parses LRC text. Lines without a valid time stamp (tags, noise) are
/// dropped; a line with several stamps yields one entry per stamp; the result
/// is sorted by time.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start();
        let mut times = Vec::new();
        while let Some((ms, after)) = take_stamp(rest) {
            times.push(ms);
            rest = after;
        }
        if times.is_empty() {
            continue;
        }
        let (line_text, base, words) = match split_words(rest, &times) {
            Some((base, words)) => (words.iter().map(|w| w.text.as_str()).collect(), base, words),
            None => (rest.trim().to_owned(), 0, Vec::new()),
        };
        lines.extend(times.into_iter().map(|time_ms| {
            LyricLine {
                time_ms,
                text: line_text.clone(),
                // A repeated line ([a][b]…) sings its words at the same offsets from each stamp.
                words: words
                    .iter()
                    .map(|w| LyricWord {
                        time_ms: w.time_ms.saturating_add(time_ms).saturating_sub(base),
                        text: w.text.clone(),
                    })
                    .collect(),
            }
        }));
    }
    lines.sort_by_key(|l| l.time_ms);
    lines
}

/// How long before its line stamp a line's first word stamp may be and still belong to it.
const EARLY_WORD_MS: u64 = 1000;

/// The timed words of a line's text after its line stamps `times`, when it has `<mm:ss.xx>` word
/// stamps (`None` otherwise), with the line stamp they are written for: the last one at or before
/// the first word stamp, or up to [`EARLY_WORD_MS`] after it (the earliest one if none is),
/// whatever order the stamps are written in.
/// Text before the first word stamp starts at that line stamp, or at the first word stamp when it
/// is earlier, so it never lights after the word that follows it. Spaces are kept at the end of each
/// word (a space written after a word stamp moves to the word before), runs of them shrink to
/// one, and the line's ends are trimmed, so the words joined are the line's clean text. A stamp
/// followed by no text (the end of the last word) adds nothing.
fn split_words(text: &str, times: &[u64]) -> Option<(u64, Vec<LyricWord>)> {
    // Each piece of text with its word stamp; `None` for the text before the first one.
    let mut pieces: Vec<(Option<u64>, &str)> = Vec::new();
    let mut at = None;
    let mut rest = text;
    let mut stamped = false;
    loop {
        // The text up to the next `<` that opens a valid stamp.
        let mut cut = None;
        let mut from = 0;
        while let Some(i) = rest[from..].find('<').map(|i| i + from) {
            if let Some((ms, after)) = take_stamp_in(&rest[i..], '<', '>') {
                cut = Some((i, ms, after));
                break;
            }
            from = i + 1;
        }
        match cut {
            Some((i, ms, after)) => {
                pieces.push((at, &rest[..i]));
                stamped = true;
                at = Some(ms);
                rest = after;
            }
            None => {
                pieces.push((at, rest));
                break;
            }
        }
    }
    if !stamped {
        return None;
    }
    let first_word = pieces.iter().find_map(|&(at, _)| at)?;
    let base = times
        .iter()
        .copied()
        .filter(|&t| t <= first_word.saturating_add(EARLY_WORD_MS))
        .max()
        .or_else(|| times.iter().copied().min())?;
    let lead = base.min(first_word);
    let mut words: Vec<LyricWord> = Vec::new();
    for (at, raw) in pieces {
        let mut piece = String::new();
        for (i, part) in raw.split(char::is_whitespace).enumerate() {
            if i > 0 && !piece.ends_with(' ') {
                piece.push(' ');
            }
            piece.push_str(part);
        }
        // A leading space ends the word before, so each word keeps the space after it.
        if piece.starts_with(' ')
            && let Some(w) = words.last_mut()
            && !w.text.ends_with(' ')
        {
            w.text.push(' ');
        }
        let piece = piece.trim_start();
        if piece.is_empty() {
            continue;
        }
        words.push(LyricWord {
            time_ms: at.unwrap_or(lead),
            text: piece.to_owned(),
        });
    }
    if let Some(w) = words.last_mut() {
        w.text.truncate(w.text.trim_end().len());
    }
    Some((base, words))
}

/// The first credited artist: the text before `", "`, `" & "`, `" feat. "` or `" x "`.
pub fn primary_artist(artists: &str) -> &str {
    let end = [", ", " & ", " feat. ", " x "]
        .iter()
        .filter_map(|sep| artists.find(sep))
        .min()
        .unwrap_or(artists.len());
    artists[..end].trim()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LrcRecord {
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

#[async_trait]
pub trait LrcLibApi: Send + Sync + 'static {
    /// The record LRCLIB matches exactly, `None` on 404.
    async fn get(&self, q: &LyricsQuery) -> anyhow::Result<Option<LrcRecord>>;
    async fn search(&self, q: &LyricsQuery) -> anyhow::Result<Vec<LrcRecord>>;
}

pub struct LrcLib {
    base_url: String,
    http: reqwest::Client,
}

impl LrcLib {
    pub fn new(base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!(
                "Music/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/Gekkotron)"
            ))
            .timeout(Duration::from_secs(8))
            .build()
            .expect("build http client");
        Self {
            base_url: base_url.into(),
            http,
        }
    }

    fn url(&self, path: &str, params: &[(&str, String)]) -> anyhow::Result<Url> {
        let mut url = Url::parse(&format!("{}{path}", self.base_url.trim_end_matches('/')))?;
        url.query_pairs_mut()
            .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())));
        Ok(url)
    }
}

#[async_trait]
impl LrcLibApi for LrcLib {
    async fn get(&self, q: &LyricsQuery) -> anyhow::Result<Option<LrcRecord>> {
        let mut params = vec![
            ("track_name", q.title.clone()),
            ("artist_name", primary_artist(&q.artists).to_owned()),
        ];
        if let Some(album) = &q.album {
            params.push(("album_name", album.clone()));
        }
        if let Some(d) = q.duration_secs {
            params.push(("duration", d.to_string()));
        }
        let res = self.http.get(self.url("/api/get", &params)?).send().await?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let res = res.error_for_status()?;
        Ok(Some(serde_json::from_slice(&res.bytes().await?)?))
    }

    async fn search(&self, q: &LyricsQuery) -> anyhow::Result<Vec<LrcRecord>> {
        let params = [
            ("track_name", q.title.clone()),
            ("artist_name", primary_artist(&q.artists).to_owned()),
        ];
        let res = self
            .http
            .get(self.url("/api/search", &params)?)
            .send()
            .await?
            .error_for_status()?;
        Ok(serde_json::from_slice(&res.bytes().await?)?)
    }
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, Option<Lyrics>>,
    order: VecDeque<String>,
}

pub struct LyricsService {
    lrclib: Arc<dyn LrcLibApi>,
    catalog: Arc<dyn Catalog>,
    cache: Mutex<Cache>,
}

/// What a record can show: instrumental, synced lines, or plain text.
fn lyrics_from_record(video_id: &str, rec: &LrcRecord) -> Option<Lyrics> {
    let base = |synced, lines, plain, instrumental| Lyrics {
        video_id: video_id.to_owned(),
        source: LyricsSource::Lrclib,
        synced,
        lines,
        plain,
        instrumental,
    };
    let plain = rec.plain_lyrics.clone().filter(|p| !p.trim().is_empty());
    if rec.instrumental {
        return Some(base(false, Vec::new(), None, true));
    }
    if let Some(synced) = &rec.synced_lyrics {
        let lines = parse_lrc(synced);
        if !lines.is_empty() {
            return Some(base(true, lines, plain, false));
        }
    }
    plain.map(|p| base(false, Vec::new(), Some(p), false))
}

fn duration_matches(rec: &LrcRecord, song_secs: Option<u32>) -> bool {
    match (song_secs, rec.duration) {
        (Some(song), Some(rec)) => (rec - f64::from(song)).abs() <= DURATION_TOLERANCE_SECS,
        _ => true,
    }
}

/// The start times of the lines that have words (blank lines are spacing, which uploads differ on).
fn sung_times(lines: &[LyricLine]) -> Vec<u64> {
    lines
        .iter()
        .filter(|l| !l.text.trim().is_empty())
        .map(|l| l.time_ms)
        .collect()
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v.get(v.len() / 2).copied().unwrap_or(u64::MAX)
}

/// How far `a`'s lines sit from `b`'s: the median, over `a`'s lines, of the distance to the
/// nearest line of `b` (sorted). Nearest-line matching copes with uploads that split lines
/// differently.
fn timing_distance(a: &[u64], b: &[u64]) -> u64 {
    median(
        a.iter()
            .filter_map(|&t| {
                let i = b.partition_point(|&x| x < t);
                let after = b.get(i).map(|&x| x - t);
                let before = i.checked_sub(1).map(|j| t - b[j]);
                after.into_iter().chain(before).min()
            })
            .collect(),
    )
}

/// The lower median: with an even count, the smaller of the middle two.
fn lower_median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v.get(v.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or(u64::MAX)
}

/// Which of `times` to serve: 0 (the matched record) unless another agrees with at least half of
/// the others within [`VOTE_AGREE_MS`] and beats the matched record by [`VOTE_MARGIN_MS`]. Each
/// pair is measured both ways, so an upload that stops before half the song sits far from the
/// full ones. One that stops later times like them on the lines it has, and can even score a few
/// ms better from jitter, so among those within [`VOTE_TIE_MS`] of the best the upload with the
/// most sung lines wins.
fn agreed_index(times: &[Vec<u64>]) -> usize {
    let scores: Vec<u64> = (0..times.len())
        .map(|i| {
            lower_median(
                (0..times.len())
                    .filter(|&j| j != i)
                    .map(|j| {
                        timing_distance(&times[i], &times[j])
                            .max(timing_distance(&times[j], &times[i]))
                    })
                    .collect(),
            )
        })
        .collect();
    let agreed = |i: &usize| {
        *i != 0
            && scores[*i] <= VOTE_AGREE_MS
            && scores[0] >= scores[*i].saturating_add(VOTE_MARGIN_MS)
    };
    let Some(best) = (0..times.len()).filter(agreed).map(|i| scores[i]).min() else {
        return 0;
    };
    (0..times.len())
        .filter(|i| agreed(i) && scores[*i] <= best + VOTE_TIE_MS)
        .min_by_key(|&i| (std::cmp::Reverse(times[i].len()), scores[i]))
        .unwrap_or(0)
}

/// The lyric's words, lowercased, with how often each is sung.
fn word_counts(lines: &[LyricLine]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for l in lines {
        for w in l.text.split(|c: char| !c.is_alphanumeric()) {
            if !w.is_empty() {
                *counts.entry(w.to_lowercase()).or_insert(0) += 1;
            }
        }
    }
    counts
}

/// How alike two lyrics' words are: shared words (counted with repeats) over all words, 0 to 1.
fn text_similarity(a: &HashMap<String, usize>, b: &HashMap<String, usize>) -> f64 {
    let total: usize = a.values().sum::<usize>() + b.values().sum::<usize>();
    if total == 0 {
        return 0.0;
    }
    let shared: usize = a
        .iter()
        .map(|(w, &n)| n.min(b.get(w).copied().unwrap_or(0)))
        .sum();
    2.0 * shared as f64 / total as f64
}

/// `found` (synced), or the synced upload of the same lyrics and cut in `records` whose line
/// times agree with the other uploads clearly better than `found`'s. LRCLIB's best text match can
/// be a sloppy upload whose lines are a second or two late; the uploads that agree with each other
/// are the ones that follow the song.
fn agreed_timing(found: Lyrics, records: &[LrcRecord], song_secs: Option<u32>) -> Lyrics {
    let found_words = word_counts(&found.lines);
    let found_sung = sung_times(&found.lines).len();
    let mut times = vec![sung_times(&found.lines)];
    let mut candidates = vec![found];
    for rec in records.iter().filter(|r| duration_matches(r, song_secs)) {
        if let Some(l) = lyrics_from_record(&candidates[0].video_id, rec)
            && l.synced
            && let sung = sung_times(&l.lines)
            // The same timing is the same opinion, even re-uploaded with a typo fixed.
            && !times.contains(&sung)
            && sung.len() * 100 >= found_sung * VOTE_MIN_LINE_SHARE_PERCENT
            && text_similarity(&found_words, &word_counts(&l.lines)) >= VOTE_MIN_TEXT_SIMILARITY
        {
            times.push(sung);
            candidates.push(l);
        }
    }
    if candidates.len() < VOTE_MIN_RECORDS {
        return candidates.swap_remove(0);
    }
    candidates.swap_remove(agreed_index(&times))
}

impl LyricsService {
    pub fn new(lrclib: Arc<dyn LrcLibApi>, catalog: Arc<dyn Catalog>) -> Self {
        Self {
            lrclib,
            catalog,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// `None` when no source has lyrics. Errors are not cached.
    pub async fn lyrics(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        if let Some(hit) = self.cache.lock().unwrap().entries.get(&q.video_id) {
            return Ok(hit.clone());
        }
        let found = self.resolve(q).await?;
        let mut cache = self.cache.lock().unwrap();
        if cache
            .entries
            .insert(q.video_id.clone(), found.clone())
            .is_none()
        {
            cache.order.push_back(q.video_id.clone());
            if cache.order.len() > CACHE_ENTRIES
                && let Some(oldest) = cache.order.pop_front()
            {
                cache.entries.remove(&oldest);
            }
        }
        Ok(found)
    }

    /// [`LyricsService::lyrics`] for background work: answers from the cache when it can, but
    /// never adds to it, so it can't push out the songs people are looking at.
    pub async fn lyrics_uncached(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        if let Some(hit) = self.cache.lock().unwrap().entries.get(&q.video_id) {
            return Ok(hit.clone());
        }
        self.resolve(q).await
    }

    async fn resolve(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        // The search checks a synced match's timing, or stands in when there is no match: run
        // it alongside the get so a slow LRCLIB costs one wait, not two. The get is answered
        // first; when it settles the song on its own (an error, plain or instrumental lyrics),
        // the search is dropped, which cancels it, instead of being waited for.
        let search = self.lrclib.search(q);
        tokio::pin!(search);
        let mut searched = None;
        let got = {
            let get = self.lrclib.get(q);
            tokio::pin!(get);
            tokio::select! {
                got = &mut get => got,
                done = &mut search => {
                    searched = Some(done);
                    get.await
                }
            }
        };
        if let Some(rec) = got?
            && duration_matches(&rec, q.duration_secs)
            && let Some(found) = lyrics_from_record(&q.video_id, &rec)
        {
            if !found.synced {
                return Ok(Some(found));
            }
            let searched = match searched {
                Some(done) => done,
                None => search.await,
            };
            // Check its timing against the other uploads; without them it stands.
            let others = searched.unwrap_or_else(|e| {
                tracing::warn!(video = %q.video_id, "lyrics timing check skipped: {e:#}");
                Vec::new()
            });
            return Ok(Some(agreed_timing(found, &others, q.duration_secs)));
        }
        // Not found, or a different cut of the song: look through the search.
        let records = match searched {
            Some(done) => done,
            None => search.await,
        }?;
        let first = records
            .iter()
            .filter(|r| duration_matches(r, q.duration_secs))
            .find_map(|r| lyrics_from_record(&q.video_id, r));
        if let Some(found) = first {
            if !found.synced {
                return Ok(Some(found));
            }
            return Ok(Some(agreed_timing(found, &records, q.duration_secs)));
        }
        Ok(self
            .catalog
            .youtube_lyrics(&q.video_id)
            .await?
            .filter(|t| !t.trim().is_empty())
            .map(|plain| Lyrics {
                video_id: q.video_id.clone(),
                source: LyricsSource::Youtube,
                synced: false,
                lines: Vec::new(),
                plain: Some(plain),
                instrumental: false,
            }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::catalog::{Artist, ArtistSummary, Collection, CollectionKind, CollectionSummary};

    fn line(time_ms: u64, text: &str) -> LyricLine {
        LyricLine {
            time_ms,
            text: text.into(),
            words: Vec::new(),
        }
    }

    fn word(time_ms: u64, text: &str) -> LyricWord {
        LyricWord {
            time_ms,
            text: text.into(),
        }
    }

    fn joined(l: &LyricLine) -> String {
        l.words.iter().map(|w| w.text.as_str()).collect()
    }

    #[test]
    fn parse_lrc_reads_word_stamps_and_cleans_the_text() {
        let l = parse_lrc("[00:12.00]<00:12.00>One <00:12.50>more <00:13.10>time<00:14.00>");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].time_ms, 12000);
        assert_eq!(l[0].text, "One more time");
        assert_eq!(
            l[0].words,
            vec![
                word(12000, "One "),
                word(12500, "more "),
                word(13100, "time")
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_word_stamps_keep_syllables_and_leading_text() {
        // Text before the first word stamp starts with the line; a syllable split has no space.
        let l = parse_lrc("[00:01.00]Oh <00:01.40>beau<00:01.70>ti<00:01.90>ful   <00:02.50> day ");
        assert_eq!(l[0].text, "Oh beautiful day");
        assert_eq!(
            l[0].words,
            vec![
                word(1000, "Oh "),
                word(1400, "beau"),
                word(1700, "ti"),
                word(1900, "ful "),
                word(2500, "day"),
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_word_stamps_follow_each_repeat_of_a_line() {
        let l = parse_lrc("[00:01.00][01:01.00]<00:01.00>Hey <00:01.50>you");
        assert_eq!(l[0].words, vec![word(1000, "Hey "), word(1500, "you")]);
        assert_eq!(l[1].words, vec![word(61000, "Hey "), word(61500, "you")]);
    }

    #[test]
    fn parse_lrc_word_stamps_of_a_repeat_count_from_the_stamp_they_follow() {
        // Line stamps out of order: the word stamps belong to the 10 s copy, not the first one written.
        let l = parse_lrc("[00:30.00][00:10.00]<00:10.00>Hey <00:10.50>you");
        assert_eq!(l[0].time_ms, 10000);
        assert_eq!(l[0].words, vec![word(10000, "Hey "), word(10500, "you")]);
        assert_eq!(l[1].time_ms, 30000);
        assert_eq!(l[1].words, vec![word(30000, "Hey "), word(30500, "you")]);
        // Word stamps written for the later copy.
        let l = parse_lrc("[00:10.00][00:30.00]<00:30.00>Hey <00:30.50>you");
        assert_eq!(l[0].words, vec![word(10000, "Hey "), word(10500, "you")]);
        assert_eq!(l[1].words, vec![word(30000, "Hey "), word(30500, "you")]);
    }

    #[test]
    fn parse_lrc_word_stamps_a_little_early_still_belong_to_their_line_stamp() {
        // The first word is stamped 50 ms before the 30 s copy it is written for.
        let l = parse_lrc("[00:30.00][00:10.00]<00:29.95>Hey <00:30.40>you");
        assert_eq!(l[0].time_ms, 10000);
        assert_eq!(l[0].words, vec![word(9950, "Hey "), word(10400, "you")]);
        assert_eq!(l[1].time_ms, 30000);
        assert_eq!(l[1].words, vec![word(29950, "Hey "), word(30400, "you")]);
        // A line stamp more than a second after the first word is another copy's.
        let l = parse_lrc("[00:10.00][00:12.00]<00:10.50>Hey <00:11.00>you");
        assert_eq!(l[0].words, vec![word(10500, "Hey "), word(11000, "you")]);
        assert_eq!(l[1].words, vec![word(12500, "Hey "), word(13000, "you")]);
    }

    #[test]
    fn parse_lrc_text_before_an_early_first_word_stamp_does_not_light_after_it() {
        // The 30 s line stamp is 50 ms after the first word: the unstamped "Oh" starts with "Hey",
        // not after it (the view lights words up to the first one later than the position).
        let l = parse_lrc("[00:30.00][00:10.00]Oh <00:29.95>Hey");
        assert_eq!(l[0].words, vec![word(9950, "Oh "), word(9950, "Hey")]);
        assert_eq!(l[1].words, vec![word(29950, "Oh "), word(29950, "Hey")]);
        // No line stamp at or before the first word: the text before it starts with it too.
        let l = parse_lrc("[00:10.00]Oh <00:05.00>Hey");
        assert_eq!(l[0].words, vec![word(5000, "Oh "), word(5000, "Hey")]);
    }

    #[test]
    fn parse_lrc_huge_stamps_do_not_overflow() {
        // A word stamp within a second of u64::MAX: adding the early margin or the line stamp
        // must not overflow (a panic in debug builds).
        let l = parse_lrc("[00:01.00]<0:18446744073709550.999>Hey");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].text, "Hey");
        // Stamps whose milliseconds do not fit a u64 are not stamps.
        let l = parse_lrc("[00:01.00]<0:18446744073709552.000>Hey <307445734561826:00.00>you");
        assert_eq!(
            l[0].text,
            "<0:18446744073709552.000>Hey <307445734561826:00.00>you"
        );
        assert!(l[0].words.is_empty());
        assert!(parse_lrc("[307445734561826:00.00]Hey").is_empty());
    }

    #[test]
    fn parse_lrc_word_stamps_before_the_space_keep_it_on_the_word_before() {
        let l = parse_lrc("[00:12.00]<00:12.00>One<00:12.50> more<00:13.10> time");
        assert_eq!(l[0].text, "One more time");
        assert_eq!(
            l[0].words,
            vec![
                word(12000, "One "),
                word(12500, "more "),
                word(13100, "time")
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_without_word_stamps_has_no_words_and_keeps_angle_text() {
        let l = parse_lrc("[00:01.00]a <b> c\n[00:02.00]<00:02.00>");
        assert_eq!(l[0].text, "a <b> c");
        assert!(l[0].words.is_empty());
        // Only stamps, no words: an empty line (a gap), like "[00:02.00]".
        assert_eq!(l[1], line(2000, ""));
    }

    #[test]
    fn a_line_without_words_serializes_without_the_field() {
        let json = serde_json::to_value(line(5, "x")).unwrap();
        assert_eq!(json, serde_json::json!({"timeMs": 5, "text": "x"}));
        let with = parse_lrc("[00:00.10]<00:00.10>x");
        let json = serde_json::to_value(&with[0]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"timeMs": 100, "text": "x", "words": [{"timeMs": 100, "text": "x"}]})
        );
    }

    #[test]
    fn parse_lrc_basic_and_sorted() {
        let l = parse_lrc("[ar:Daft Punk]\n[00:12.34]One more time\n[00:05.00]Intro\n");
        assert_eq!(l, vec![line(5000, "Intro"), line(12340, "One more time")]);
    }

    #[test]
    fn parse_lrc_multiple_stamps_and_ms_precision() {
        let l = parse_lrc("[00:01.5][01:02.345]Hey");
        assert_eq!(l, vec![line(1500, "Hey"), line(62345, "Hey")]);
    }

    #[test]
    fn parse_lrc_keeps_empty_lines_as_spacing_and_skips_garbage() {
        let l = parse_lrc("[00:03.00]\n hello\n[xx:yy]bad");
        assert_eq!(l, vec![line(3000, "")]);
    }

    #[test]
    fn primary_artist_splits() {
        assert_eq!(primary_artist("Daft Punk, Pharrell Williams"), "Daft Punk");
        assert_eq!(primary_artist("Daft Punk"), "Daft Punk");
        assert_eq!(primary_artist("A & B"), "A");
        assert_eq!(primary_artist("A feat. B, C"), "A");
        assert_eq!(primary_artist("A x B"), "A");
    }

    #[derive(Default)]
    struct FakeLrc {
        gets: Mutex<VecDeque<anyhow::Result<Option<LrcRecord>>>>,
        searches: Mutex<VecDeque<anyhow::Result<Vec<LrcRecord>>>>,
        get_calls: AtomicUsize,
        search_calls: AtomicUsize,
        /// When set, `get` and `search` each wait here until the other has started.
        meet: Option<tokio::sync::Barrier>,
        /// When set, `search` never answers, like a stalled LRCLIB.
        stall_search: bool,
    }

    #[async_trait]
    impl LrcLibApi for FakeLrc {
        async fn get(&self, _q: &LyricsQuery) -> anyhow::Result<Option<LrcRecord>> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(meet) = &self.meet {
                meet.wait().await;
            }
            self.gets.lock().unwrap().pop_front().unwrap_or(Ok(None))
        }
        async fn search(&self, _q: &LyricsQuery) -> anyhow::Result<Vec<LrcRecord>> {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(meet) = &self.meet {
                meet.wait().await;
            }
            if self.stall_search {
                std::future::pending::<()>().await;
            }
            self.searches
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Vec::new()))
        }
    }

    #[derive(Default)]
    struct FakeCatalog {
        text: Option<String>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Catalog for FakeCatalog {
        async fn search_collections(
            &self,
            _: &str,
            _: CollectionKind,
        ) -> anyhow::Result<Vec<CollectionSummary>> {
            unimplemented!()
        }
        async fn album(&self, _: &str) -> anyhow::Result<Option<Collection>> {
            unimplemented!()
        }
        async fn playlist(&self, _: &str) -> anyhow::Result<Option<Collection>> {
            unimplemented!()
        }
        async fn artist(&self, _: &str) -> anyhow::Result<Option<Artist>> {
            unimplemented!()
        }
        async fn find_artist(&self, _: &str) -> anyhow::Result<Option<String>> {
            unimplemented!()
        }
        async fn search_artists(&self, _: &str) -> anyhow::Result<Vec<ArtistSummary>> {
            unimplemented!()
        }
        async fn youtube_lyrics(&self, _: &str) -> anyhow::Result<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.text.clone())
        }
    }

    fn rec(
        duration: f64,
        synced: Option<&str>,
        plain: Option<&str>,
        instrumental: bool,
    ) -> LrcRecord {
        LrcRecord {
            duration: Some(duration),
            instrumental,
            plain_lyrics: plain.map(Into::into),
            synced_lyrics: synced.map(Into::into),
        }
    }

    fn query(duration: Option<u32>) -> LyricsQuery {
        LyricsQuery {
            video_id: "v1".into(),
            title: "One More Time".into(),
            artists: "Daft Punk".into(),
            album: None,
            duration_secs: duration,
        }
    }

    fn service(lrc: &Arc<FakeLrc>, cat: &Arc<FakeCatalog>) -> LyricsService {
        LyricsService::new(lrc.clone(), cat.clone())
    }

    #[tokio::test]
    async fn synced_from_get_wins() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets.lock().unwrap().push_back(Ok(Some(rec(
            200.0,
            Some("[00:01.00]Hi\n[00:02.00]There"),
            Some("Hi\nThere"),
            false,
        ))));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.source, LyricsSource::Lrclib);
        assert!(l.synced);
        assert_eq!(l.lines, vec![line(1000, "Hi"), line(2000, "There")]);
        // The search is read too, to check the record's timing against the other uploads.
        assert_eq!(lrc.search_calls.load(Ordering::SeqCst), 1);
    }

    /// The (made-up) words every test upload of one song shares.
    const WORDS: &str = "we walk the open road";

    /// An LRC whose lines `tag 1 words`, `tag 2 words`... start at `times` (seconds).
    fn lrc_with(tag: &str, words: &str, times: &[f64]) -> String {
        times
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let cs = (t * 100.0).round() as u64;
                format!(
                    "[{:02}:{:02}.{:02}]{tag} {} {words}\n",
                    cs / 6000,
                    cs / 100 % 60,
                    cs % 100,
                    i + 1
                )
            })
            .collect()
    }

    fn synced_rec(duration: f64, tag: &str, times: &[f64]) -> LrcRecord {
        synced_rec_with(duration, tag, WORDS, times)
    }

    fn synced_rec_with(duration: f64, tag: &str, words: &str, times: &[f64]) -> LrcRecord {
        rec(duration, Some(&lrc_with(tag, words, times)), None, false)
    }

    /// The tag of the upload served: the first word of its first sung line.
    fn first_tag(l: &Lyrics) -> &str {
        let text = &l.lines.iter().find(|l| !l.text.is_empty()).unwrap().text;
        text.split(' ').next().unwrap()
    }

    // The timing of "Natural" (Imagine Dragons) on LRCLIB: the exact-album record is a sloppy
    // upload, 1-2 s late; the other uploads of the same cut agree within a tenth of a second.
    const LATE: &[f64] = &[10.89, 13.44, 16.13, 18.64, 21.17];
    const GOOD_A: &[f64] = &[9.81, 12.07, 14.52, 17.75, 20.76];
    const GOOD_B: &[f64] = &[9.89, 12.06, 14.50, 17.76, 20.80];
    const GOOD_C: &[f64] = &[9.82, 12.08, 14.58, 17.70, 20.71];

    #[tokio::test]
    async fn a_late_get_record_loses_to_the_uploads_that_agree() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec(189.0, "a", GOOD_A),
            synced_rec(185.0, "b", GOOD_B),
            synced_rec(178.0, "other cut", &[2.91, 4.51, 7.58]), // too short: no vote
            synced_rec(189.0, "c", GOOD_C),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert!(l.synced);
        assert!(["a", "b", "c"].contains(&first_tag(&l)), "{l:?}");
    }

    #[tokio::test]
    async fn the_get_record_wins_without_enough_uploads_to_vote() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches
            .lock()
            .unwrap()
            .push_back(Ok(vec![synced_rec(189.0, "a", GOOD_A)]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "late");
    }

    #[tokio::test]
    async fn copies_of_one_upload_vote_once() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec(189.0, "a", GOOD_A),
            synced_rec(189.0, "a", GOOD_A),
            synced_rec(189.0, "a", GOOD_A),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "late");
    }

    #[tokio::test]
    async fn re_uploads_of_one_timing_with_text_edits_vote_once() {
        // The same sloppy-or-not timing uploaded again with a capital, a full stop or a typo
        // fixed is still one opinion about when the lines are sung.
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec_with(189.0, "a", WORDS, GOOD_A),
            synced_rec_with(189.0, "a", "We walk the open road.", GOOD_A),
            synced_rec_with(189.0, "a", "we walk the open raod", GOOD_A),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "late");
    }

    #[tokio::test]
    async fn the_get_and_the_check_search_run_at_the_same_time() {
        // Each call waits for the other to start: one after the other would never finish.
        let lrc = Arc::new(FakeLrc {
            meet: Some(tokio::sync::Barrier::new(2)),
            ..FakeLrc::default()
        });
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec(189.0, "a", GOOD_A),
            synced_rec(189.0, "b", GOOD_B),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        let l = tokio::time::timeout(Duration::from_secs(5), svc.lyrics(&query(Some(190))))
            .await
            .expect("get and search ran one after the other")
            .unwrap()
            .unwrap();
        assert!(["a", "b"].contains(&first_tag(&l)), "{l:?}");
    }

    /// `resolve` for a `get` answer while the search never answers; `None` when it waited for
    /// the search. Paused time jumps to the timeout as soon as nothing else can run.
    async fn resolve_with_stalled_search(
        got: anyhow::Result<Option<LrcRecord>>,
    ) -> Option<anyhow::Result<Option<Lyrics>>> {
        let lrc = Arc::new(FakeLrc {
            stall_search: true,
            ..FakeLrc::default()
        });
        lrc.gets.lock().unwrap().push_back(got);
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        tokio::time::timeout(Duration::from_secs(60), svc.lyrics(&query(Some(200))))
            .await
            .ok()
    }

    #[tokio::test(start_paused = true)]
    async fn a_plain_get_record_does_not_wait_for_the_search() {
        let got = Ok(Some(rec(200.0, None, Some("Hi\nThere"), false)));
        let l = resolve_with_stalled_search(got)
            .await
            .expect("waited for the search")
            .unwrap()
            .unwrap();
        assert!(!l.synced);
        assert_eq!(l.plain.as_deref(), Some("Hi\nThere"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_instrumental_get_record_does_not_wait_for_the_search() {
        let got = Ok(Some(rec(200.0, None, None, true)));
        let l = resolve_with_stalled_search(got)
            .await
            .expect("waited for the search")
            .unwrap()
            .unwrap();
        assert!(l.instrumental);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_get_does_not_wait_for_the_search() {
        let got = Err(anyhow::anyhow!("LRCLIB is down"));
        let err = resolve_with_stalled_search(got)
            .await
            .expect("waited for the search")
            .unwrap_err();
        assert!(err.to_string().contains("LRCLIB is down"), "{err:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_synced_get_record_still_waits_for_the_timing_check() {
        let got = Ok(Some(synced_rec(200.0, "late", LATE)));
        assert!(resolve_with_stalled_search(got).await.is_none());
    }

    #[tokio::test]
    async fn a_failed_check_search_keeps_the_get_record() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches
            .lock()
            .unwrap()
            .push_back(Err(anyhow::anyhow!("lrclib down")));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "late");
    }

    #[tokio::test]
    async fn a_late_first_search_record_loses_to_the_uploads_that_agree() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec(189.0, "late", LATE),
            synced_rec(189.0, "a", GOOD_A),
            synced_rec(189.0, "b", GOOD_B),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert!(["a", "b"].contains(&first_tag(&l)), "{l:?}");
    }

    /// Line times (ms): `n` lines, one every `step` ms from `start`.
    fn every(start: u64, step: u64, n: u64) -> Vec<u64> {
        (0..n).map(|i| start + i * step).collect()
    }

    #[test]
    fn an_upload_that_stops_early_does_not_win_the_vote() {
        let full_a = every(10_000, 3_000, 60);
        let full_b: Vec<u64> = full_a.iter().map(|t| t + 50).collect();
        let partial = full_a[..15].to_vec();
        assert_eq!(
            agreed_index(&[full_a.clone(), full_b.clone(), partial.clone()]),
            0
        );
        // Even when the matched record is the partial one, the full ones don't lose to it.
        assert_ne!(agreed_index(&[full_a, partial.clone(), full_b]), 1);
    }

    #[test]
    fn uploads_that_agree_with_nothing_keep_the_matched_record() {
        // A line every 2 s against two other songs with lines every 3.7–4.1 s: nearest lines are
        // about a second apart whatever the timing, which is no agreement. (Two uploads of one
        // other song would agree with each other: the text check keeps those out.)
        let found = every(2_000, 2_000, 80);
        let mut t = 0;
        let other: Vec<u64> = (0..40)
            .map(|i| {
                t += if i % 2 == 0 { 3_700 } else { 4_100 };
                t
            })
            .collect();
        assert_eq!(agreed_index(&[found, other, every(1_900, 3_900, 40)]), 0);
    }

    #[test]
    fn a_matched_record_that_agrees_with_one_upload_stays() {
        let good_a: Vec<u64> = GOOD_A.iter().map(|s| (s * 1000.0) as u64).collect();
        let good_b: Vec<u64> = GOOD_B.iter().map(|s| (s * 1000.0) as u64).collect();
        let late: Vec<u64> = LATE.iter().map(|s| (s * 1000.0) as u64).collect();
        assert_eq!(agreed_index(&[good_a, late, good_b]), 0);
    }

    #[tokio::test]
    async fn a_partial_upload_does_not_replace_the_full_get_record() {
        let full: Vec<f64> = (0..60).map(|i| 10.0 + 3.0 * f64::from(i)).collect();
        let shifted: Vec<f64> = full.iter().map(|t| t + 0.05).collect();
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(200.0, "found", &full))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec(200.0, "a", &shifted),
            synced_rec(200.0, "partial", &full[..15]),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sung_times(&l.lines).len(), 60, "{l:?}");
    }

    #[test]
    fn ties_go_to_the_upload_with_the_most_lines() {
        // An upload missing only its last lines times like the full one on the lines it has.
        let full = every(10_000, 3_000, 60);
        let late: Vec<u64> = full.iter().map(|t| t + 1_500).collect();
        let first_45 = full[..45].to_vec();
        assert_eq!(
            agreed_index(&[late.clone(), first_45.clone(), full.clone()]),
            2
        );
        assert_eq!(agreed_index(&[late, full, first_45]), 1);
    }

    #[test]
    fn near_ties_go_to_the_upload_with_the_most_lines() {
        // Uploads that agree differ by a few ms, so a shorter one can score a hair better than
        // the full ones: here 20 ms against 30 ms for a 54-line upload that drops the outro.
        let full = every(10_000, 3_000, 60);
        let shift = |by: u64, n: usize| -> Vec<u64> { full[..n].iter().map(|t| t + by).collect() };
        let times = [shift(1_500, 60), shift(0, 60), shift(20, 54), shift(30, 60)];
        let best = agreed_index(&times);
        assert!([1, 3].contains(&best), "served {best}");
    }

    #[test]
    fn a_longer_upload_does_not_beat_clearly_better_timing() {
        // A 66-line upload (6 lines split in two) 250 ms off is not a near tie with ones 0-20 ms
        // apart: the better timed one is served.
        let full = every(10_000, 3_000, 60);
        let shift = |by: u64| -> Vec<u64> { full.iter().map(|t| t + by).collect() };
        let mut split = shift(250);
        split.extend(full[..6].iter().map(|t| t + 1_750));
        split.sort_unstable();
        let times = [shift(1_500), shift(0), shift(20), split, shift(10)];
        assert_eq!(agreed_index(&times), 4);
    }

    #[tokio::test]
    async fn an_upload_missing_its_outro_is_not_served() {
        let full: Vec<f64> = (0..60).map(|i| 10.0 + 3.0 * f64::from(i)).collect();
        let late: Vec<f64> = full.iter().map(|t| t + 1.5).collect();
        for full_first in [true, false] {
            let lrc = Arc::new(FakeLrc::default());
            lrc.gets
                .lock()
                .unwrap()
                .push_back(Ok(Some(synced_rec(200.0, "late", &late))));
            let mut found = vec![
                synced_rec(200.0, "full", &full),
                synced_rec(200.0, "partial", &full[..45]),
            ];
            if !full_first {
                found.reverse();
            }
            lrc.searches.lock().unwrap().push_back(Ok(found));
            let cat = Arc::new(FakeCatalog::default());
            let l = service(&lrc, &cat)
                .lyrics(&query(Some(200)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sung_times(&l.lines).len(), 60, "{l:?}");
        }
    }

    #[tokio::test]
    async fn other_songs_in_the_search_do_not_replace_the_get_record() {
        // No song length, so every search result passes the duration check.
        let found: Vec<f64> = (1..=80).map(|i| 2.0 * f64::from(i)).collect();
        let other: Vec<f64> = (1..=40).map(|i| 3.9 * f64::from(i)).collect();
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(160.0, "found", &found))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec_with(160.0, "x", "paper birds fly over town", &other),
            synced_rec_with(158.0, "y", "silver rain in my hands", &other),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "found");
    }

    #[tokio::test]
    async fn translated_uploads_do_not_replace_the_get_record() {
        // Better timing, other words: the listener would see another language.
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(synced_rec(189.0, "late", LATE))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            synced_rec_with(189.0, "a", "nous marchons sur la route", GOOD_A),
            synced_rec_with(189.0, "b", "nous marchons sur la route", GOOD_B),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(190)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_tag(&l), "late");
    }

    #[tokio::test]
    async fn get_with_duration_off_by_more_than_3s_falls_to_search() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets.lock().unwrap().push_back(Ok(Some(rec(
            210.0,
            Some("[00:01.00]Long"),
            None,
            false,
        ))));
        lrc.searches.lock().unwrap().push_back(Ok(vec![
            rec(230.0, Some("[00:01.00]Far"), None, false),
            rec(202.5, Some("[00:01.00]Close"), None, false),
            rec(200.0, Some("[00:01.00]Later"), None, false),
        ]));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.lines, vec![line(1000, "Close")]);
        assert_eq!(lrc.search_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn lrclib_plain_beats_youtube() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(rec(200.0, None, Some("la la"), false))));
        let cat = Arc::new(FakeCatalog {
            text: Some("yt".into()),
            ..Default::default()
        });
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.source, LyricsSource::Lrclib);
        assert!(!l.synced);
        assert_eq!(l.plain.as_deref(), Some("la la"));
        assert_eq!(cat.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn youtube_used_when_lrclib_has_nothing() {
        let lrc = Arc::new(FakeLrc::default());
        let cat = Arc::new(FakeCatalog {
            text: Some("from yt".into()),
            ..Default::default()
        });
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.source, LyricsSource::Youtube);
        assert!(!l.synced);
        assert_eq!(l.plain.as_deref(), Some("from yt"));
    }

    #[tokio::test]
    async fn instrumental() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(rec(200.0, None, None, true))));
        let cat = Arc::new(FakeCatalog::default());
        let l = service(&lrc, &cat)
            .lyrics(&query(Some(200)))
            .await
            .unwrap()
            .unwrap();
        assert!(l.instrumental);
        assert!(l.lines.is_empty());
        assert_eq!(l.plain, None);
    }

    #[tokio::test]
    async fn none_anywhere_is_none_and_cached() {
        let lrc = Arc::new(FakeLrc::default());
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        assert!(svc.lyrics(&query(None)).await.unwrap().is_none());
        assert!(svc.lyrics(&query(None)).await.unwrap().is_none());
        assert_eq!(lrc.get_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cat.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn errors_are_not_cached() {
        let lrc = Arc::new(FakeLrc::default());
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Err(anyhow::anyhow!("lrclib down")));
        lrc.gets
            .lock()
            .unwrap()
            .push_back(Ok(Some(rec(200.0, None, Some("back"), false))));
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        assert!(svc.lyrics(&query(Some(200))).await.is_err());
        let l = svc.lyrics(&query(Some(200))).await.unwrap();
        assert_eq!(l.unwrap().plain.as_deref(), Some("back"));
    }

    #[tokio::test]
    async fn cache_evicts_oldest_beyond_limit() {
        let lrc = Arc::new(FakeLrc::default());
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        for i in 0..=CACHE_ENTRIES {
            let mut q = query(None);
            q.video_id = format!("v{i}");
            svc.lyrics(&q).await.unwrap();
        }
        let calls = lrc.get_calls.load(Ordering::SeqCst);
        let mut q = query(None);
        q.video_id = "v0".into();
        svc.lyrics(&q).await.unwrap();
        assert_eq!(lrc.get_calls.load(Ordering::SeqCst), calls + 1);
    }

    #[tokio::test]
    async fn the_lyric_sweeper_does_not_push_songs_out_of_the_cache() {
        use crate::lyric_search::LyricFetcher;

        let lrc = Arc::new(FakeLrc::default());
        let cat = Arc::new(FakeCatalog::default());
        let svc = service(&lrc, &cat);
        // The song being viewed, then a full cache behind it.
        for i in 0..CACHE_ENTRIES {
            let mut q = query(None);
            q.video_id = format!("v{i}");
            svc.lyrics(&q).await.unwrap();
        }
        // The background sweeper fetches many other songs.
        for i in 0..CACHE_ENTRIES {
            let mut q = query(None);
            q.video_id = format!("sweep{i}");
            LyricFetcher::fetch(&svc, &q).await.unwrap();
        }
        let calls = lrc.get_calls.load(Ordering::SeqCst);
        let mut q = query(None);
        q.video_id = "v0".into();
        svc.lyrics(&q).await.unwrap();
        assert_eq!(
            lrc.get_calls.load(Ordering::SeqCst),
            calls,
            "the oldest viewed song is still cached"
        );
        // A song the viewer already has is answered from the cache, without asking LRCLIB.
        LyricFetcher::fetch(&svc, &q).await.unwrap();
        assert_eq!(lrc.get_calls.load(Ordering::SeqCst), calls);
    }

    #[tokio::test]
    async fn lrclib_http_against_local_server() {
        use axum::extract::Query;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::get;
        use axum::{Json, Router};
        use serde_json::json;

        async fn get_h(
            Query(p): Query<HashMap<String, String>>,
            headers: HeaderMap,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            assert!(
                headers["user-agent"]
                    .to_str()
                    .unwrap()
                    .starts_with("Music/")
            );
            if p["track_name"] == "Missing" {
                return Err(StatusCode::NOT_FOUND);
            }
            assert_eq!(p["artist_name"], "Daft Punk");
            assert_eq!(p["duration"], "320");
            Ok(Json(json!({
                "id": 1, "trackName": "x", "artistName": "y", "albumName": "z",
                "duration": 320.0, "instrumental": false,
                "plainLyrics": "plain", "syncedLyrics": "[00:01.00]hi"
            })))
        }
        async fn search_h(Query(p): Query<HashMap<String, String>>) -> Json<serde_json::Value> {
            assert_eq!(p["artist_name"], "Daft Punk");
            Json(json!([{
                "id": 2, "duration": 319.0, "instrumental": false,
                "plainLyrics": null, "syncedLyrics": null
            }]))
        }
        let app = Router::new()
            .route("/api/get", get(get_h))
            .route("/api/search", get(search_h));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let api = LrcLib::new(base);
        let mut q = query(Some(320));
        q.artists = "Daft Punk, Pharrell Williams".into();
        let found = api.get(&q).await.unwrap().unwrap();
        assert_eq!(found.synced_lyrics.as_deref(), Some("[00:01.00]hi"));
        assert_eq!(found.duration, Some(320.0));
        q.title = "Missing".into();
        assert!(api.get(&q).await.unwrap().is_none());
        let found = api.search(&q).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].plain_lyrics, None);
    }
}
