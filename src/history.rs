//! Play history: every song that was actually played (server-only).

use std::collections::HashSet;

use serde::Serialize;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::JoinHandle;

use crate::db::{CATALOG_SONG_COLUMNS, Db, read_song, register_song};
use crate::fuzzy::Matcher;
use crate::song::Song;

/// How many plays [`History::since`] reads per database lock.
const SINCE_CHUNK: usize = 5_000;

/// How many of the most recent plays the Home mixes look at.
pub const MIX_SEED_WINDOW: usize = 100;

/// One recorded play: its row id (the paging cursor), when it started (UTC RFC 3339) and the song.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Play {
    pub id: i64,
    pub played_at: String,
    pub song: Song,
}

#[derive(Clone)]
pub struct History {
    db: Db,
}

impl History {
    pub fn new(db: Db) -> History {
        History { db }
    }

    /// Adds a play at the front. Every play is kept.
    pub fn record(&self, song: &Song) -> anyhow::Result<()> {
        self.record_at(song, &chrono::Utc::now().to_rfc3339())
    }

    pub(crate) fn record_at(&self, song: &Song, played_at: &str) -> anyhow::Result<()> {
        self.db.with(|c| {
            let tx = c.transaction()?;
            let song_id = register_song(&tx, song)?;
            tx.execute(
                "INSERT INTO history (played_at, song_id) VALUES (?1, ?2)",
                (played_at, song_id),
            )?;
            tx.commit()
        })
    }

    /// Adds the plays (UTC RFC 3339 time, song) not recorded yet, then renumbers the history
    /// in time order so newest-first lists stay right; returns how many were added.
    pub(crate) fn merge(&self, plays: &[(String, Song)]) -> anyhow::Result<usize> {
        self.db.with(|c| {
            let tx = c.transaction()?;
            let mut known: HashSet<(String, String)> = tx
                .prepare(
                    "SELECT played_at, songs.video_id FROM history JOIN songs ON songs.id = song_id",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?)))?
                .filter_map(|row| match row {
                    Ok((at, Some(id))) => Some(Ok((at, id))),
                    Ok((_, None)) => None,
                    Err(e) => Some(Err(e)),
                })
                .collect::<rusqlite::Result<_>>()?;
            let mut added = 0;
            for (played_at, song) in plays {
                if !known.insert((played_at.clone(), song.video_id.clone())) {
                    continue;
                }
                let song_id = register_song(&tx, song)?;
                tx.execute(
                    "INSERT INTO history (played_at, song_id) VALUES (?1, ?2)",
                    (played_at, song_id),
                )?;
                added += 1;
            }
            if added > 0 {
                // Ids order every newest-first list, so give them back in time order.
                tx.execute_batch(
                    "CREATE TEMP TABLE history_in_time AS
                         SELECT played_at, song_id FROM history ORDER BY played_at, id;
                     DELETE FROM history;
                     INSERT INTO history (played_at, song_id)
                         SELECT played_at, song_id FROM history_in_time ORDER BY rowid;
                     DROP TABLE history_in_time;",
                )?;
            }
            tx.commit()?;
            Ok(added)
        })
    }

    /// The song with this id if it was ever played. The catalog keeps one row per id, so
    /// "newest" is that row as it stands now.
    pub fn find(&self, video_id: &str) -> anyhow::Result<Option<Song>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {CATALOG_SONG_COLUMNS} FROM history JOIN songs ON songs.id = song_id
                 WHERE songs.video_id = ?1 ORDER BY history.id DESC LIMIT 1"
            ))?;
            let mut rows = stmt.query_map([video_id], |r| read_song(r, 0))?;
            rows.next().transpose()
        })
    }

    /// The last `limit` plays, newest first; repeats are kept.
    pub fn recent(&self, limit: usize) -> anyhow::Result<Vec<Song>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {CATALOG_SONG_COLUMNS} FROM history JOIN songs ON songs.id = song_id
                 ORDER BY history.id DESC LIMIT ?1"
            ))?;
            stmt.query_map([limit as i64], |r| read_song(r, 0))?
                .collect()
        })
    }

    /// Plays that started at or after `cutoff` (all plays when `None`), newest first, as
    /// `(played_at, song)`. Every row is stored as UTC RFC 3339 (`+00:00`), so comparing the
    /// text against `cutoff.to_rfc3339()` orders the same as comparing the instants. The
    /// history is read in chunks, so a long one never holds the database for long.
    pub fn since(
        &self,
        cutoff: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<Vec<(String, Song)>> {
        self.since_in_chunks(cutoff, SINCE_CHUNK)
    }

    pub(crate) fn since_in_chunks(
        &self,
        cutoff: Option<chrono::DateTime<chrono::Utc>>,
        chunk: usize,
    ) -> anyhow::Result<Vec<(String, Song)>> {
        let cutoff = cutoff.map(|c| c.to_rfc3339());
        let mut plays = Vec::new();
        let mut before: Option<i64> = None;
        loop {
            let rows: Vec<(i64, String, Song)> = self.db.with(|c| {
                let mut stmt = c.prepare_cached(&format!(
                    "SELECT history.id, played_at, {CATALOG_SONG_COLUMNS}
                     FROM history JOIN songs ON songs.id = song_id
                     WHERE (?1 IS NULL OR played_at >= ?1) AND (?2 IS NULL OR history.id < ?2)
                     ORDER BY history.id DESC LIMIT ?3"
                ))?;
                stmt.query_map(rusqlite::params![cutoff, before, chunk as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, read_song(r, 2)?))
                })?
                .collect()
            })?;
            let more = rows.len() == chunk;
            before = rows.last().map(|(id, ..)| *id);
            plays.extend(rows.into_iter().map(|(_, at, song)| (at, song)));
            if !more {
                return Ok(plays);
            }
        }
    }

    /// Up to `limit` plays older than the play `before` (all plays when `None`), newest first,
    /// repeats kept. A non-blank `query` keeps the plays whose title and artists match it,
    /// typos allowed (see [`Matcher`]).
    ///
    /// A search looks at songs, not plays, so repeats cost nothing: it reads every song's
    /// folded search key, matches them outside the database lock (most fail a cheap
    /// [`Matcher::clues`] test first), then one bounded query pages through the plays of
    /// the songs that matched. A query that matches nothing reads no play.
    pub fn page(
        &self,
        query: Option<&str>,
        before: Option<i64>,
        limit: usize,
    ) -> anyhow::Result<Vec<Play>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(matcher) = query.and_then(Matcher::new) else {
            return self.plays(None, before, limit);
        };
        // The lock is held for the read only; matching runs without it.
        let matched: Vec<i64> = self
            .search_keys()?
            .into_iter()
            .filter(|(_, key)| matcher.matches_folded(key))
            .map(|(id, _)| id)
            .collect();
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        self.plays(Some(&matched), before, limit)
    }

    /// The `(id, search_key)` of every song in the catalog: one plain read, the cheapest
    /// way to see them all (a filter in SQL costs more than [`Matcher`]'s own clues).
    fn search_keys(&self) -> anyhow::Result<Vec<(i64, String)>> {
        self.db.with(|c| {
            let mut stmt =
                c.prepare_cached("SELECT id, search_key FROM songs WHERE search_key IS NOT NULL")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
    }

    /// Up to `limit` plays older than `before`, newest first, of the songs `song_ids` (every
    /// song when `None`).
    fn plays(
        &self,
        song_ids: Option<&[i64]>,
        before: Option<i64>,
        limit: usize,
    ) -> anyhow::Result<Vec<Play>> {
        let song_ids = song_ids.map(|ids| {
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            format!("[{}]", ids.join(","))
        });
        self.db.with(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "SELECT history.id, played_at, {CATALOG_SONG_COLUMNS}
                 FROM history JOIN songs ON songs.id = song_id
                 WHERE (?1 IS NULL OR history.id < ?1)
                   AND (?2 IS NULL OR song_id IN (SELECT value FROM json_each(?2)))
                 ORDER BY history.id DESC LIMIT ?3"
            ))?;
            stmt.query_map(rusqlite::params![before, song_ids, limit as i64], |r| {
                Ok(Play {
                    id: r.get(0)?,
                    played_at: r.get(1)?,
                    song: read_song(r, 2)?,
                })
            })?
            .collect()
        })
    }
}

/// Records every song that arrives on `plays`, until the channel closes.
pub fn spawn_recorder(history: History, mut plays: broadcast::Receiver<Song>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match plays.recv().await {
                Ok(song) => {
                    let history = history.clone();
                    match tokio::task::spawn_blocking(move || history.record(&song)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::warn!("recording play history: {e:#}"),
                        Err(e) => tracing::warn!("recording play history: {e}"),
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Song {
        Song {
            video_id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: None,
            duration_secs: Some(180),
            artwork_url: None,
        }
    }

    fn ids(songs: &[Song]) -> Vec<&str> {
        songs.iter().map(|s| s.video_id.as_str()).collect()
    }

    #[test]
    fn recent_is_newest_first_with_repeats() {
        let h = History::new(Db::in_memory());
        for id in ["A", "B", "A"] {
            h.record(&song(id)).unwrap();
        }
        assert_eq!(ids(&h.recent(10).unwrap()), ["A", "B", "A"]);
        assert_eq!(h.recent(2).unwrap().len(), 2);
    }

    #[test]
    fn find_returns_the_played_song_or_none() {
        let h = History::new(Db::in_memory());
        h.record(&song("a")).unwrap();
        h.record(&song("a")).unwrap();
        assert_eq!(h.find("a").unwrap().unwrap().title, "Title a");
        assert_eq!(h.find("zz").unwrap(), None);
    }

    fn song_named(id: &str, title: &str, artists: &str) -> Song {
        Song {
            title: title.into(),
            artists: artists.into(),
            ..song(id)
        }
    }

    fn play_ids(plays: &[Play]) -> Vec<&str> {
        plays.iter().map(|p| p.song.video_id.as_str()).collect()
    }

    fn titles(plays: &[Play]) -> Vec<&str> {
        plays.iter().map(|p| p.song.title.as_str()).collect()
    }

    #[test]
    fn keeps_every_play() {
        let h = History::new(Db::in_memory());
        for i in 0..105 {
            h.record(&song(&format!("s{i}"))).unwrap();
        }
        let all = h.recent(200).unwrap();
        assert_eq!(all.len(), 105);
        assert_eq!(all[0].video_id, "s104");
        assert_eq!(all[104].video_id, "s0");
    }

    #[test]
    fn page_is_newest_first_and_cursor_paged() {
        let h = History::new(Db::in_memory());
        for id in ["A", "B", "C", "D"] {
            h.record(&song(id)).unwrap();
        }
        let first = h.page(None, None, 2).unwrap();
        assert_eq!(play_ids(&first), ["D", "C"]);
        assert!(first[0].id > first[1].id);
        for p in &first {
            assert!(chrono::DateTime::parse_from_rfc3339(&p.played_at).is_ok());
        }
        let second = h.page(None, Some(first[1].id), 2).unwrap();
        assert_eq!(play_ids(&second), ["B", "A"]);
        assert!(second[0].id > second[1].id);
        assert!(h.page(None, Some(second[1].id), 2).unwrap().is_empty());
    }

    #[test]
    fn page_search_matches_title_or_artists_case_insensitive() {
        let h = History::new(Db::in_memory());
        h.record(&song_named("1", "Get Lucky", "Daft Punk"))
            .unwrap();
        h.record(&song_named("2", "Nightcall", "Kavinsky")).unwrap();
        h.record(&song_named("3", "Midnight City", "M83")).unwrap();
        assert_eq!(
            titles(&h.page(Some("daft"), None, 10).unwrap()),
            ["Get Lucky"]
        );
        assert_eq!(
            titles(&h.page(Some("NIGHT"), None, 10).unwrap()),
            ["Midnight City", "Nightcall"]
        );
        assert_eq!(h.page(Some("  "), None, 10).unwrap().len(), 3);
    }

    #[test]
    fn page_search_treats_wildcards_literally() {
        let h = History::new(Db::in_memory());
        for (i, t) in ["100% Pure", "100 Pure", "a_b", "axb", r"x\y", "xy"]
            .iter()
            .enumerate()
        {
            h.record(&song_named(&i.to_string(), t, "Artist")).unwrap();
        }
        assert_eq!(
            titles(&h.page(Some("100%"), None, 10).unwrap()),
            ["100% Pure"]
        );
        assert_eq!(titles(&h.page(Some("a_b"), None, 10).unwrap()), ["a_b"]);
        assert_eq!(titles(&h.page(Some(r"x\y"), None, 10).unwrap()), [r"x\y"]);
    }

    #[test]
    fn page_search_tolerates_typos_and_accents() {
        let h = History::new(Db::in_memory());
        h.record(&song_named("1", "Get Lucky", "Daft Punk"))
            .unwrap();
        h.record(&song_named("2", "Halo", "Beyoncé")).unwrap();
        h.record(&song_named("3", "Nightcall", "Kavinsky")).unwrap();
        assert_eq!(
            titles(&h.page(Some("dfat pnuk"), None, 10).unwrap()),
            ["Get Lucky"]
        );
        assert_eq!(
            titles(&h.page(Some("beyonce"), None, 10).unwrap()),
            ["Halo"]
        );
        assert_eq!(
            titles(&h.page(Some("kavinksy"), None, 10).unwrap()),
            ["Nightcall"]
        );
        assert!(h.page(Some("metallica"), None, 10).unwrap().is_empty());
    }

    #[test]
    fn page_search_pages_through_the_matches() {
        let h = History::new(Db::in_memory());
        for (i, t) in ["Daft 1", "Other", "Daft 2", "Other", "Daft 3"]
            .iter()
            .enumerate()
        {
            h.record(&song_named(&i.to_string(), t, "Artist")).unwrap();
        }
        let first = h.page(Some("daft"), None, 2).unwrap();
        assert_eq!(titles(&first), ["Daft 3", "Daft 2"]);
        let second = h.page(Some("daft"), Some(first[1].id), 2).unwrap();
        assert_eq!(titles(&second), ["Daft 1"]);
    }

    #[test]
    fn page_search_pages_through_repeats_of_a_song() {
        let h = History::new(Db::in_memory());
        for id in ["a", "b", "a", "c", "a"] {
            let title = if id == "a" { "Daft Song" } else { "Other" };
            h.record(&song_named(id, title, "Artist")).unwrap();
        }
        let first = h.page(Some("daft"), None, 2).unwrap();
        assert_eq!(play_ids(&first), ["a", "a"]);
        assert!(first[0].id > first[1].id);
        let second = h.page(Some("daft"), Some(first[1].id), 2).unwrap();
        assert_eq!(play_ids(&second), ["a"]);
        assert!(second[0].id < first[1].id);
        assert!(
            h.page(Some("daft"), Some(second[0].id), 2)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn page_search_finds_a_song_by_its_updated_title() {
        let db = Db::in_memory();
        let h = History::new(db.clone());
        h.record(&song_named("a", "Old Name", "Artist")).unwrap();
        db.with(|c| {
            let tx = c.transaction()?;
            crate::db::refresh_song(&tx, &song_named("a", "Nouveau Nom", "Artist"))?;
            tx.commit()
        })
        .unwrap();
        assert_eq!(
            titles(&h.page(Some("nouveau"), None, 10).unwrap()),
            ["Nouveau Nom"]
        );
        assert!(h.page(Some("old"), None, 10).unwrap().is_empty());
    }

    #[test]
    fn page_search_ignores_songs_never_played() {
        let db = Db::in_memory();
        let h = History::new(db.clone());
        h.record(&song_named("a", "Played", "Artist")).unwrap();
        db.with(|c| {
            let tx = c.transaction()?;
            register_song(&tx, &song_named("b", "Played Too", "Artist"))?;
            tx.commit()
        })
        .unwrap();
        assert_eq!(
            titles(&h.page(Some("played"), None, 10).unwrap()),
            ["Played"]
        );
    }

    #[test]
    fn since_in_small_chunks_returns_the_same_plays() {
        use chrono::{Duration, TimeZone, Utc};
        let h = History::new(Db::in_memory());
        let start = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        for i in 0..7 {
            record_at(
                &h,
                &(start + Duration::days(i)).to_rfc3339(),
                &format!("s{i}"),
            );
        }
        let cutoff = Some(start + Duration::days(2));
        for chunk in [1, 2, 3, 5, 100] {
            assert_eq!(
                h.since_in_chunks(None, chunk).unwrap(),
                h.since(None).unwrap()
            );
            assert_eq!(h.since_in_chunks(cutoff, chunk).unwrap().len(), 5);
            assert_eq!(
                h.since_in_chunks(cutoff, chunk).unwrap(),
                h.since(cutoff).unwrap()
            );
        }
        assert_eq!(h.since(None).unwrap().len(), 7);
        assert_eq!(h.since(None).unwrap()[0].1.video_id, "s6");
    }

    fn record_at(h: &History, played_at: &str, id: &str) {
        h.record_at(&song(id), played_at).unwrap();
    }

    #[test]
    fn since_filters_by_instant_newest_first() {
        use chrono::{Duration, TimeZone, Utc};
        let h = History::new(Db::in_memory());
        let cutoff = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        // Same format `record` writes: UTC, with or without a fractional second.
        let before = (cutoff - Duration::milliseconds(1)).to_rfc3339();
        record_at(&h, &before, "old");
        record_at(&h, &cutoff.to_rfc3339(), "edge");
        record_at(
            &h,
            &(cutoff + Duration::nanoseconds(1)).to_rfc3339(),
            "after",
        );
        record_at(&h, &(cutoff + Duration::days(1)).to_rfc3339(), "late");
        assert!(before.ends_with("+00:00"));
        let got = h.since(Some(cutoff)).unwrap();
        let got_ids: Vec<&str> = got.iter().map(|(_, s)| s.video_id.as_str()).collect();
        assert_eq!(got_ids, ["late", "after", "edge"]);
        assert_eq!(got[2].0, cutoff.to_rfc3339());
        assert_eq!(h.since(None).unwrap().len(), 4);
    }

    #[test]
    fn since_includes_plays_recorded_now() {
        let h = History::new(Db::in_memory());
        h.record(&song("A")).unwrap();
        let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
        assert_eq!(h.since(Some(cutoff)).unwrap().len(), 1);
        assert!(
            h.since(Some(chrono::Utc::now() + chrono::Duration::seconds(5)))
                .unwrap()
                .is_empty()
        );
    }

    /// Fills `h` with `plays` plays of `songs` distinct songs with made-up titles and artists.
    fn fill(h: &History, songs: usize, plays: usize) {
        const SYLLABLES: [&str; 16] = [
            "ka", "lo", "mi", "ra", "su", "ne", "to", "vi", "da", "po", "le", "zu", "ba", "ri",
            "go", "fe",
        ];
        let mut seed: u64 = 7;
        let mut word = |len: usize| {
            (0..len)
                .map(|_| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    SYLLABLES[(seed >> 33) as usize % SYLLABLES.len()]
                })
                .collect::<String>()
        };
        let catalog: Vec<Song> = (0..songs)
            .map(|i| {
                song_named(
                    &format!("v{i}"),
                    &format!("{} {} {}", word(3), word(2), word(3)),
                    &format!("{} {}", word(2), word(3)),
                )
            })
            .collect();
        h.db.with(|c| {
            let tx = c.transaction()?;
            for i in 0..plays {
                let song_id = register_song(&tx, &catalog[i % songs])?;
                tx.execute(
                    "INSERT INTO history (played_at, song_id) VALUES ('2026-01-01T00:00:00+00:00', ?1)",
                    [song_id],
                )?;
            }
            tx.commit()
        })
        .unwrap();
    }

    /// The card's target: with 100k plays, a search that matches nothing answers well under
    /// 100 ms. Timing only means something in release: `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn search_with_no_match_is_fast_on_a_big_history() {
        let h = History::new(Db::in_memory());
        fill(&h, 100_000, 100_000);
        for query in ["metallica", "zzzz", "xq", "kalo zzzz", "lomi", "kalomi"] {
            // Best of 5, so a busy machine doesn't decide the result.
            let mut took = std::time::Duration::MAX;
            let mut found = Vec::new();
            for _ in 0..5 {
                let start = std::time::Instant::now();
                found = h.page(Some(query), None, 50).unwrap();
                took = took.min(start.elapsed());
            }
            eprintln!("{query:>12}: {:>3} plays in {took:?}", found.len());
            if matches!(query, "metallica" | "zzzz" | "xq" | "kalo zzzz") {
                assert!(found.is_empty());
                assert!(
                    took < std::time::Duration::from_millis(100),
                    "{query}: {took:?}"
                );
            }
        }
        let start = std::time::Instant::now();
        assert_eq!(h.since(None).unwrap().len(), 100_000);
        eprintln!("since(None): {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn recorder_stores_songs_until_the_channel_closes() {
        let h = History::new(Db::in_memory());
        let (tx, rx) = broadcast::channel(8);
        let task = spawn_recorder(h.clone(), rx);
        tx.send(song("A")).unwrap();
        tx.send(song("B")).unwrap();
        drop(tx);
        task.await.unwrap();
        assert_eq!(ids(&h.recent(10).unwrap()), ["B", "A"]);
    }
}
