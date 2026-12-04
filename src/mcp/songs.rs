//! Turning song IDs back into full songs from what Pinson has already seen.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::favorites::Favorites;
use crate::history::History;
use crate::playlists::Playlists;
use crate::song::Song;

use super::Ctx;

pub const MAX_SONG_IDS: usize = 500;
pub const SEEN_CAPACITY: usize = 5000;

/// The most recent songs shown to the assistant (search results and the like), bounded.
#[derive(Clone)]
pub struct SeenSongs {
    inner: Arc<Mutex<Seen>>,
}

struct Seen {
    cap: usize,
    /// Oldest first.
    order: VecDeque<String>,
    songs: HashMap<String, Song>,
}

impl Default for SeenSongs {
    fn default() -> Self {
        Self::with_capacity(SEEN_CAPACITY)
    }
}

impl SeenSongs {
    pub fn with_capacity(cap: usize) -> SeenSongs {
        SeenSongs {
            inner: Arc::new(Mutex::new(Seen {
                cap,
                order: VecDeque::new(),
                songs: HashMap::new(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remembers `songs`; past the capacity the oldest go first, and a song
    /// remembered again counts as new.
    pub fn remember(&self, songs: &[Song]) {
        let mut seen = self.lock();
        for song in songs {
            if seen
                .songs
                .insert(song.video_id.clone(), song.clone())
                .is_some()
            {
                seen.order.retain(|id| *id != song.video_id);
            }
            seen.order.push_back(song.video_id.clone());
            while seen.order.len() > seen.cap {
                if let Some(old) = seen.order.pop_front() {
                    seen.songs.remove(&old);
                }
            }
        }
    }

    pub fn get(&self, video_id: &str) -> Option<Song> {
        self.lock().songs.get(video_id).cloned()
    }
}

/// A song as tool output: no artwork, absent fields omitted.
pub fn compact(song: &Song) -> Value {
    let mut v = json!({
        "id": song.video_id,
        "title": song.title,
        "artists": song.artists,
    });
    if let Some(album) = &song.album {
        v["album"] = json!(album);
    }
    if let Some(duration) = song.duration_secs {
        v["duration"] = json!(duration);
    }
    v
}

/// Unknown IDs, in the order given.
#[derive(Debug, PartialEq)]
pub struct UnknownSongs(pub Vec<String>);

/// Order kept, duplicates collapsed to their first position.
/// Lookup order per id: history (newest), favorites, playlists (creation order), `seen`.
pub async fn resolve(ctx: &Ctx, ids: &[String]) -> anyhow::Result<Result<Vec<Song>, UnknownSongs>> {
    let s = ctx.services.clone();
    let seen = ctx.seen.clone();
    let ids = ids.to_vec();
    tokio::task::spawn_blocking(move || {
        resolve_in(&s.history, &s.favorites, &s.playlists, &seen, &ids)
    })
    .await?
}

fn resolve_in(
    history: &History,
    favorites: &Favorites,
    playlists: &Playlists,
    seen: &SeenSongs,
    ids: &[String],
) -> anyhow::Result<Result<Vec<Song>, UnknownSongs>> {
    let favorites = favorites.list();
    // Read lazily: most lookups end in history or favorites.
    let mut playlist_songs: Option<Vec<Song>> = None;
    let mut done = HashSet::new();
    let mut found = Vec::new();
    let mut unknown = Vec::new();
    for id in ids {
        if !done.insert(id.as_str()) {
            continue;
        }
        let song = match history.find(id)? {
            Some(song) => Some(song),
            None => favorites
                .iter()
                .find(|s| s.video_id == *id)
                .cloned()
                .or_else(|| {
                    playlist_songs
                        .get_or_insert_with(|| songs_in_playlists(playlists))
                        .iter()
                        .find(|s| s.video_id == *id)
                        .cloned()
                })
                .or_else(|| seen.get(id)),
        };
        match song {
            Some(song) => found.push(song),
            None => unknown.push(id.clone()),
        }
    }
    Ok(if unknown.is_empty() {
        Ok(found)
    } else {
        Err(UnknownSongs(unknown))
    })
}

/// Every playlist's songs, playlists in creation order.
fn songs_in_playlists(playlists: &Playlists) -> Vec<Song> {
    let mut all: Vec<_> = playlists
        .list()
        .iter()
        .filter_map(|p| playlists.get(&p.id))
        .collect();
    all.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    all.into_iter().flat_map(|p| p.songs).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn song(id: &str, title: &str) -> Song {
        Song {
            video_id: id.into(),
            title: title.into(),
            artists: "Artist".into(),
            album: None,
            duration_secs: Some(200),
            artwork_url: Some("https://img/x.jpg".into()),
        }
    }

    struct Sources {
        history: History,
        favorites: Favorites,
        playlists: Playlists,
        seen: SeenSongs,
    }

    fn sources() -> Sources {
        Sources {
            history: History::new(Db::in_memory()),
            favorites: Favorites::in_memory(),
            playlists: Playlists::in_memory(),
            seen: SeenSongs::default(),
        }
    }

    impl Sources {
        fn resolve(&self, ids: &[&str]) -> Result<Vec<Song>, UnknownSongs> {
            let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
            resolve_in(
                &self.history,
                &self.favorites,
                &self.playlists,
                &self.seen,
                &ids,
            )
            .unwrap()
        }

        fn title(&self, id: &str) -> String {
            self.resolve(&[id]).unwrap().remove(0).title
        }
    }

    #[test]
    fn resolve_prefers_history_then_favorites_then_playlists_then_seen() {
        // Favorites and playlists share the catalog row with history, so only the
        // history-vs-seen and favorites/playlists-vs-seen orders are distinguishable.
        let s = sources();
        s.history.record(&song("a", "history")).unwrap();
        s.seen.remember(&[song("a", "seen")]);
        assert_eq!(s.title("a"), "history");

        let s = sources();
        s.favorites.add(song("a", "favorite")).unwrap();
        s.playlists
            .create("P", vec![song("a", "playlist")])
            .unwrap();
        s.seen.remember(&[song("a", "seen")]);
        assert_eq!(s.title("a"), "favorite");

        let s = sources();
        s.playlists
            .create("P", vec![song("a", "playlist")])
            .unwrap();
        s.seen.remember(&[song("a", "seen")]);
        assert_eq!(s.title("a"), "playlist");

        let s = sources();
        s.seen.remember(&[song("a", "seen")]);
        assert_eq!(s.title("a"), "seen");
    }

    #[test]
    fn resolve_keeps_order_and_collapses_duplicates() {
        let s = sources();
        s.seen.remember(&[song("a", "A"), song("b", "B")]);
        let ids: Vec<_> = s
            .resolve(&["b", "a", "b"])
            .unwrap()
            .into_iter()
            .map(|x| x.video_id)
            .collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn resolve_reports_every_unknown_id() {
        let s = sources();
        s.seen.remember(&[song("a", "A")]);
        assert_eq!(
            s.resolve(&["a", "x", "y"]),
            Err(UnknownSongs(vec!["x".into(), "y".into()]))
        );
    }

    #[test]
    fn seen_drops_oldest_past_capacity() {
        let seen = SeenSongs::with_capacity(2);
        seen.remember(&[song("a", "A"), song("b", "B"), song("c", "C")]);
        assert!(seen.get("a").is_none());
        assert!(seen.get("b").is_some() && seen.get("c").is_some());
    }

    #[test]
    fn seen_refreshes_on_remember() {
        let seen = SeenSongs::with_capacity(2);
        seen.remember(&[song("a", "A"), song("b", "B")]);
        seen.remember(&[song("a", "A")]);
        seen.remember(&[song("c", "C")]);
        assert!(seen.get("b").is_none());
        assert!(seen.get("a").is_some());
    }

    #[test]
    fn compact_omits_missing_fields_and_artwork() {
        assert_eq!(
            compact(&song("a", "T")),
            json!({"id": "a", "title": "T", "artists": "Artist", "duration": 200})
        );
    }
}
