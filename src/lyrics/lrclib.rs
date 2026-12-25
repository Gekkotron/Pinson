//! LRCLIB (<https://lrclib.net>): synced or plain lyrics, checked against the song's length and,
//! when LRCLIB holds several uploads of the same cut, against each other's line times.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;
use serde::Deserialize;

use super::lrc::parse_lrc;
use super::{LyricLine, Lyrics, LyricsProvider, LyricsQuery, LyricsTiming};

/// The `source` id of LRCLIB's lyrics.
pub const LRCLIB: &str = "lrclib";
/// Under the time a source gets ([`super::select::SOURCE_TIMEOUT`]), so a search that hangs only
/// costs the timing check, not the record already found.
const HTTP_TIMEOUT: Duration = Duration::from_millis(4500);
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
            .timeout(HTTP_TIMEOUT)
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

/// What a record can show: instrumental, synced lines, or plain text.
fn lyrics_from_record(video_id: &str, rec: &LrcRecord) -> Option<Lyrics> {
    let base = |synced, lines, plain, instrumental| Lyrics {
        video_id: video_id.to_owned(),
        source: LRCLIB,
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
pub(super) fn sung_times(lines: &[LyricLine]) -> Vec<u64> {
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
pub(super) fn agreed_index(times: &[Vec<u64>]) -> usize {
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

/// LRCLIB as a source of the list.
pub struct LrcLibLyrics {
    lrclib: Arc<dyn LrcLibApi>,
}

impl LrcLibLyrics {
    pub fn new(lrclib: Arc<dyn LrcLibApi>) -> Self {
        Self { lrclib }
    }
}

#[async_trait]
impl LyricsProvider for LrcLibLyrics {
    fn id(&self) -> &'static str {
        LRCLIB
    }

    fn name(&self) -> &'static str {
        "LRCLIB"
    }

    /// A few records are enhanced LRC, with word stamps.
    fn timing(&self) -> LyricsTiming {
        LyricsTiming::Word
    }

    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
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
        Ok(None)
    }
}
