//! Lyrics for a song, from a list of sources the listener orders (see `docs/api.md`).
//!
//! Each source is a [`LyricsProvider`] in its own file. [`sources`] keeps the saved list and
//! [`select`] picks the answer. To add a source: write its provider, then put it in
//! [`builtin_providers`] at its default position.

mod lrc;
mod lrclib;
mod provider;
mod select;
mod sources;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod youtube;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub use lrc::parse_lrc;
pub use lrclib::{LRCLIB, LrcLib, LrcLibApi, LrcLibLyrics, LrcRecord, primary_artist};
pub use provider::{LyricsProvider, LyricsTiming};
pub use sources::{SOURCES_SETTING, SourceInfo, SourceList, SourcesUpdate};
pub use youtube::{YOUTUBE, YoutubeLyrics};

use crate::catalog::Catalog;
use crate::db::Db;
use select::{Want, select};
use sources::SavedSources;

/// Most songs whose lyrics (or lack of them) are remembered.
const CACHE_ENTRIES: usize = 200;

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

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lyrics {
    pub video_id: String,
    /// The id of the [`LyricsProvider`] they come from.
    pub source: &'static str,
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    pub plain: Option<String>,
    pub instrumental: bool,
}

impl Lyrics {
    pub fn timing(&self) -> LyricsTiming {
        if self.lines.iter().any(|l| !l.words.is_empty()) {
            LyricsTiming::Word
        } else if self.synced && !self.lines.is_empty() {
            LyricsTiming::Line
        } else {
            LyricsTiming::Plain
        }
    }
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

/// Every source Pinson has, in the default order. The full order, once all are built: LRCLIB,
/// SimpMusic Lyrics, Spotify, BetterLyrics, lrc.red, KuGou, NetEase, YouTube transcription,
/// YouTube Music.
pub fn builtin_providers(
    lrclib: Arc<dyn LrcLibApi>,
    catalog: Arc<dyn Catalog>,
) -> Vec<Arc<dyn LyricsProvider>> {
    vec![
        Arc::new(LrcLibLyrics::new(lrclib)),
        Arc::new(YoutubeLyrics::new(catalog)),
    ]
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, Option<Lyrics>>,
    order: VecDeque<String>,
    /// Counts the clears, so a lookup started before one doesn't put its answer in after it.
    cleared: u64,
}

pub struct LyricsService {
    /// In the default order.
    providers: Vec<Arc<dyn LyricsProvider>>,
    db: Db,
    /// Taken only to read or swap, never across a database write: lookups lock it.
    saved: Mutex<SavedSources>,
    /// Held by a save for its whole length, so two saves can't store and swap out of order.
    saving: Mutex<()>,
    cache: Mutex<Cache>,
}

impl LyricsService {
    /// `providers` in their default order (see [`builtin_providers`]); the saved list is in `db`.
    pub fn new(providers: Vec<Arc<dyn LyricsProvider>>, db: Db) -> Self {
        Self {
            providers,
            saved: Mutex::new(SavedSources::load(&db)),
            saving: Mutex::new(()),
            db,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// The sources in the listener's order.
    pub fn sources(&self) -> SourceList {
        self.saved.lock().unwrap().list(&self.providers)
    }

    /// Why `update` can't be saved, if it can't.
    pub fn check_sources(&self, update: &SourcesUpdate) -> Result<(), String> {
        update.check(&self.providers)
    }

    /// Saves a list [`LyricsService::check_sources`] accepts and forgets the cached lyrics, so
    /// the next lookup follows it. Writes to the database: call it off the async threads.
    pub fn save_sources(&self, update: &SourcesUpdate) -> anyhow::Result<SourceList> {
        let _saving = self.saving.lock().unwrap();
        let next = self.saved.lock().unwrap().updated(update, &self.providers);
        // While the database is busy, lookups go on with the old list.
        next.store(&self.db)?;
        let list = next.list(&self.providers);
        *self.saved.lock().unwrap() = next;
        let mut cache = self.cache.lock().unwrap();
        *cache = Cache {
            cleared: cache.cleared + 1,
            ..Cache::default()
        };
        Ok(list)
    }

    /// `None` when no source has lyrics. Errors are not cached, nor are lyrics settled for because
    /// a source failed.
    pub async fn lyrics(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        let cleared = {
            let cache = self.cache.lock().unwrap();
            if let Some(hit) = cache.entries.get(&q.video_id) {
                return Ok(hit.clone());
            }
            cache.cleared
        };
        let (active, want) = {
            let saved = self.saved.lock().unwrap();
            let prefer_word_by_word = saved.prefer_word_by_word;
            let want = Want::Best {
                prefer_word_by_word,
            };
            (saved.active(&self.providers), want)
        };
        let found = select(&active, q, want).await?;
        let mut cache = self.cache.lock().unwrap();
        if found.keep
            && cache.cleared == cleared
            && cache
                .entries
                .insert(q.video_id.clone(), found.lyrics.clone())
                .is_none()
        {
            cache.order.push_back(q.video_id.clone());
            if cache.order.len() > CACHE_ENTRIES
                && let Some(oldest) = cache.order.pop_front()
            {
                cache.entries.remove(&oldest);
            }
        }
        Ok(found.lyrics)
    }

    /// Lyrics for background work that only needs their text: the first source with any, whatever
    /// their timing. Answers from the cache when it can, but never adds to it, so it can't push
    /// out the songs people are looking at. `Err` when every source is off: that says nothing
    /// about the song.
    pub async fn any_text(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        let active = self.saved.lock().unwrap().active(&self.providers);
        anyhow::ensure!(!active.is_empty(), "every lyrics source is off");
        if let Some(hit) = self.cache.lock().unwrap().entries.get(&q.video_id) {
            return Ok(hit.clone());
        }
        Ok(select(&active, q, Want::AnyText).await?.lyrics)
    }
}
