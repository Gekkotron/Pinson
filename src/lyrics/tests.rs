//! The service with LRCLIB and YouTube Music, the default list.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::lrclib::{agreed_index, sung_times};
use super::*;
use crate::catalog::{Artist, ArtistSummary, Collection, CollectionKind, CollectionSummary};

fn line(time_ms: u64, text: &str) -> LyricLine {
    LyricLine {
        time_ms,
        text: text.into(),
        words: Vec::new(),
    }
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

fn rec(duration: f64, synced: Option<&str>, plain: Option<&str>, instrumental: bool) -> LrcRecord {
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
    let providers = builtin_providers(lrc.clone(), cat.clone());
    LyricsService::new(providers, Db::in_memory())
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
    assert_eq!(l.source, LRCLIB);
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
    // Asked directly: the list gives up on a source after 5 s.
    let lrc = Arc::new(FakeLrc {
        stall_search: true,
        ..FakeLrc::default()
    });
    let got = Ok(Some(synced_rec(200.0, "late", LATE)));
    lrc.gets.lock().unwrap().push_back(got);
    let (source, q) = (LrcLibLyrics::new(lrc), query(Some(200)));
    let answer = tokio::time::timeout(Duration::from_secs(60), source.fetch(&q)).await;
    assert!(answer.is_err());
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
    lrc.gets
        .lock()
        .unwrap()
        .push_back(Ok(Some(rec(210.0, Some("[00:01.00]Long"), None, false))));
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
    assert_eq!(l.source, LRCLIB);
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
    assert_eq!(l.source, YOUTUBE);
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

mod list {
    //! The service with a list of made-up sources.

    use super::super::testing::{Fake, providers, query};
    use super::super::*;
    use crate::lyric_search::LyricFetcher;
    use crate::lyrics::LyricsTiming::*;

    fn service<const N: usize>(fakes: [&Fake; N], db: &Db) -> LyricsService {
        LyricsService::new(providers(fakes.map(Clone::clone)), db.clone())
    }

    fn update(prefer: bool, order: &[&str], enabled: &[&str]) -> SourcesUpdate {
        SourcesUpdate {
            prefer_word_by_word: prefer,
            order: order.iter().map(|s| s.to_string()).collect(),
            enabled: enabled.iter().map(|s| s.to_string()).collect(),
        }
    }

    async fn source(svc: &LyricsService) -> Option<&'static str> {
        svc.lyrics(&query("song")).await.unwrap().map(|l| l.source)
    }

    #[tokio::test]
    async fn the_saved_order_is_followed_and_survives_a_restart() {
        let (a, b) = (
            Fake::new("a", Line).has(Line),
            Fake::new("b", Word).has(Word),
        );
        let db = Db::in_memory();
        let svc = service([&a, &b], &db);
        assert_eq!(source(&svc).await, Some("a"));
        // Saving clears the cache: the same song now follows the new order.
        svc.save_sources(&update(false, &["b", "a"], &["a", "b"]))
            .unwrap();
        assert_eq!(source(&svc).await, Some("b"));
        svc.save_sources(&update(true, &["a", "b"], &["a", "b"]))
            .unwrap();
        assert_eq!(source(&svc).await, Some("b"));

        let again = service([&a, &b], &db);
        assert_eq!(again.sources(), svc.sources());
        assert!(again.sources().prefer_word_by_word);
    }

    #[tokio::test]
    async fn a_disabled_source_is_never_asked() {
        let (a, b) = (
            Fake::new("a", Word).has(Word),
            Fake::new("b", Word).has(Line),
        );
        let svc = service([&a, &b], &Db::in_memory());
        svc.save_sources(&update(true, &["a", "b"], &["b"]))
            .unwrap();
        assert_eq!(source(&svc).await, Some("b"));
        LyricFetcher::fetch(&svc, &query("other")).await.unwrap();
        assert_eq!(a.calls(), 0);
        svc.save_sources(&update(true, &["a", "b"], &[])).unwrap();
        assert_eq!(source(&svc).await, None);
        // Nothing asked says nothing about the song, so the sweeper must not store "no lyrics".
        assert!(LyricFetcher::fetch(&svc, &query("new")).await.is_err());
    }

    #[tokio::test]
    async fn no_lyrics_is_cached_only_when_every_source_answered() {
        let (down, none) = (Fake::new("down", Word).failing(), Fake::new("none", Word));
        let svc = service([&down, &none], &Db::in_memory());
        for _ in 0..2 {
            svc.lyrics(&query("song")).await.unwrap_err();
        }
        assert_eq!(none.calls(), 2);
        svc.save_sources(&update(false, &["down", "none"], &["none"]))
            .unwrap();
        for _ in 0..2 {
            assert_eq!(source(&svc).await, None);
        }
        assert_eq!(none.calls(), 3);
    }

    #[tokio::test]
    async fn plain_text_served_because_a_source_failed_is_not_cached() {
        let down = Fake::new("down", Word).failing();
        let plain = Fake::new("plain", Plain).has(Plain);
        let svc = service([&down, &plain], &Db::in_memory());
        for _ in 0..2 {
            assert_eq!(source(&svc).await, Some("plain"));
        }
        assert_eq!(down.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_started_before_a_save_does_not_fill_the_new_cache() {
        let slow = Fake::new("slow", Word)
            .has(Line)
            .after(std::time::Duration::from_secs(1));
        let other = Fake::new("other", Word).has(Line);
        let svc = service([&slow, &other], &Db::in_memory());
        let save = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            svc.save_sources(&update(false, &["other", "slow"], &["other", "slow"]))
                .unwrap();
        };
        let (old, ()) = tokio::join!(source(&svc), save);
        assert_eq!(old, Some("slow"));
        assert_eq!(source(&svc).await, Some("other"));
    }

    #[test]
    fn lookups_do_not_wait_for_a_save_stuck_on_the_database() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (a, b) = (
            Fake::new("a", Line).has(Line),
            Fake::new("b", Line).has(Line),
        );
        let db = Db::in_memory();
        let svc = service([&a, &b], &db);
        std::thread::scope(|s| {
            let svc = &svc;
            // Another writer has the connection: the save waits for it.
            let busy = db.hold();
            let save = s.spawn(|| svc.save_sources(&update(false, &["b", "a"], &["a", "b"])));
            std::thread::sleep(Duration::from_millis(100));
            let (tx, rx) = mpsc::channel();
            s.spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let found = runtime.block_on(source(svc));
                let _ = tx.send((svc.sources(), found));
            });
            let (list, found) = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("a lookup waited for the save");
            // The save isn't in yet: lookups still follow the old list.
            assert_eq!(list.sources[0].id, "a");
            assert_eq!(found, Some("a"));
            drop(busy);
            assert_eq!(save.join().unwrap().unwrap().sources[0].id, "b");
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(source(&svc)), Some("b"));
    }

    #[tokio::test]
    async fn the_sweeper_stops_at_the_first_source_with_lyrics() {
        let none = Fake::new("none", Word);
        let plain = Fake::new("plain", Word).has(Plain);
        let word = Fake::new("word", Word).has(Word);
        let svc = service([&none, &plain, &word], &Db::in_memory());
        svc.save_sources(&update(
            true,
            &["none", "plain", "word"],
            &["none", "plain", "word"],
        ))
        .unwrap();
        let found = LyricFetcher::fetch(&svc, &query("song")).await.unwrap();
        assert_eq!(found.unwrap().source, "plain");
        assert_eq!((none.calls(), plain.calls(), word.calls()), (1, 1, 0));
        // The view asks for the best.
        assert_eq!(source(&svc).await, Some("word"));
    }
}

#[tokio::test]
async fn a_search_that_hangs_costs_the_timing_check_not_the_lyrics() {
    use axum::routing::get;
    use axum::{Json, Router};

    let app = Router::new()
        .route(
            "/api/get",
            get(async || Json(serde_json::json!({"syncedLyrics": "[00:01.00]hi"}))),
        )
        .route("/api/search", get(std::future::pending::<()>));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let providers = builtin_providers(
        Arc::new(LrcLib::new(base)),
        Arc::new(FakeCatalog::default()),
    );
    let svc = LyricsService::new(providers, Db::in_memory());
    let l = svc.lyrics(&query(None)).await.unwrap().unwrap();
    assert_eq!(l.lines, vec![line(1000, "hi")]);
}
