//! Backup and restore of the library: favorites, playlists and play history as one JSON file.
//!
//! A restore merges and never deletes: songs that are already favorites, playlists whose id
//! exists and plays already recorded are left alone, so restoring the same file twice adds
//! nothing. The whole file is checked before anything is written.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::favorites::Favorites;
use crate::history::History;
use crate::playlists::{Playlist, Playlists, validate_name};
use crate::song::{Song, valid_video_id};

/// The `format` field of every backup file.
pub const FORMAT: &str = "pinson-backup";
/// The newest backup `version` this server reads and the one it writes.
pub const VERSION: u32 = 1;
/// Longest playlist id accepted from a backup (Pinson makes 10-character ids).
const MAX_PLAYLIST_ID: usize = 64;

/// The backup file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    pub format: String,
    pub version: u32,
    /// UTC RFC 3339.
    pub exported_at: String,
    /// In their order on the Favorites page.
    #[serde(default)]
    pub favorites: Vec<Song>,
    /// In creation order.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    /// Oldest first.
    #[serde(default)]
    pub history: Vec<BackupPlay>,
}

/// One play in a backup.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPlay {
    /// RFC 3339.
    pub played_at: String,
    pub song: Song,
}

/// What a restore added.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    pub favorites: usize,
    pub playlists: usize,
    pub plays: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// The file is not a backup this server can read; nothing was written.
    #[error("{0}")]
    Invalid(String),
    #[error("{0:#}")]
    Io(anyhow::Error),
}

impl From<anyhow::Error> for RestoreError {
    fn from(e: anyhow::Error) -> Self {
        Self::Io(e)
    }
}

/// Everything in the library now.
pub fn export(
    favorites: &Favorites,
    playlists: &Playlists,
    history: &History,
) -> anyhow::Result<Backup> {
    let mut plays = history.since(None)?;
    plays.reverse();
    Ok(Backup {
        format: FORMAT.into(),
        version: VERSION,
        exported_at: chrono::Utc::now().to_rfc3339(),
        favorites: favorites.list(),
        playlists: playlists.all(),
        history: plays
            .into_iter()
            .map(|(played_at, song)| BackupPlay { played_at, song })
            .collect(),
    })
}

/// Checks `backup`, then adds what the library lacks: playlists, then favorites, then plays.
pub fn restore(
    backup: Backup,
    favorites: &Favorites,
    playlists: &Playlists,
    history: &History,
) -> Result<RestoreReport, RestoreError> {
    let backup = checked(backup)?;
    let playlists_added = playlists
        .restore(backup.playlists)
        .map_err(|e| RestoreError::Io(anyhow::anyhow!(e)))?;
    let favorites_added = favorites.append_missing(backup.favorites)?;
    let plays: Vec<(String, Song)> = backup
        .history
        .into_iter()
        .map(|p| (p.played_at, p.song))
        .collect();
    let plays_added = history.merge(&plays)?;
    Ok(RestoreReport {
        favorites: favorites_added,
        playlists: playlists_added,
        plays: plays_added,
    })
}

/// `backup` with play times in UTC, or why it can't be restored.
fn checked(mut backup: Backup) -> Result<Backup, RestoreError> {
    let invalid = |m: String| Err(RestoreError::Invalid(m));
    if backup.format != FORMAT {
        return invalid("this is not a Pinson backup".into());
    }
    if backup.version == 0 || backup.version > VERSION {
        return invalid(format!(
            "backup version {} is not supported (this Pinson reads version {VERSION})",
            backup.version
        ));
    }
    let songs = backup
        .favorites
        .iter()
        .chain(backup.playlists.iter().flat_map(|p| &p.songs))
        .chain(backup.history.iter().map(|p| &p.song));
    for song in songs {
        if song.video_id.trim().is_empty() {
            return invalid("a song has a blank videoId".into());
        }
        // Ids reach a yt-dlp URL when the song plays.
        if !valid_video_id(&song.video_id) {
            let shown: String = song.video_id.chars().take(20).collect();
            return invalid(format!("{shown:?} is not a YouTube videoId"));
        }
    }
    let mut ids = HashSet::new();
    for p in &mut backup.playlists {
        let id_ok = !p.id.is_empty()
            && p.id.len() <= MAX_PLAYLIST_ID
            && p.id.bytes().all(|b| b.is_ascii_alphanumeric());
        if !id_ok {
            return invalid(format!("playlist id {:?} is not valid", p.id));
        }
        if !ids.insert(p.id.clone()) {
            return invalid(format!("playlist id {} appears twice", p.id));
        }
        p.name = validate_name(&p.name)
            .map_err(|e| RestoreError::Invalid(format!("playlist {}: {e}", p.id)))?;
    }
    for play in &mut backup.history {
        let Ok(at) = chrono::DateTime::parse_from_rfc3339(&play.played_at) else {
            return invalid(format!(
                "playedAt {:?} is not an RFC 3339 time",
                play.played_at
            ));
        };
        play.played_at = at.with_timezone(&chrono::Utc).to_rfc3339();
    }
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn song(id: &str) -> Song {
        Song {
            video_id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: None,
            duration_secs: Some(200),
            artwork_url: None,
        }
    }

    fn ids(songs: &[Song]) -> Vec<&str> {
        songs.iter().map(|s| s.video_id.as_str()).collect()
    }

    struct Library {
        favorites: Favorites,
        playlists: Playlists,
        history: History,
    }

    impl Library {
        fn new() -> Self {
            let db = Db::in_memory();
            Self {
                favorites: Favorites::open(db.clone()).unwrap(),
                playlists: Playlists::open(db.clone()).unwrap(),
                history: History::new(db),
            }
        }

        fn export(&self) -> Backup {
            export(&self.favorites, &self.playlists, &self.history).unwrap()
        }

        fn restore(&self, backup: Backup) -> Result<RestoreReport, RestoreError> {
            restore(backup, &self.favorites, &self.playlists, &self.history)
        }

        fn plays(&self) -> Vec<(String, String)> {
            self.history
                .page(None, None, 100)
                .unwrap()
                .into_iter()
                .map(|p| (p.played_at, p.song.video_id))
                .collect()
        }
    }

    /// Favorites b, a; playlist "Mix" with c, a; plays a (10:00), b (11:00).
    fn filled() -> Library {
        let lib = Library::new();
        lib.favorites.add(song("a0000000000")).unwrap();
        lib.favorites.add(song("b0000000000")).unwrap();
        lib.playlists
            .create("Mix", vec![song("c0000000000"), song("a0000000000")])
            .unwrap();
        lib.history
            .record_at(&song("a0000000000"), "2026-11-01T10:00:00+00:00")
            .unwrap();
        lib.history
            .record_at(&song("b0000000000"), "2026-11-01T11:00:00+00:00")
            .unwrap();
        lib
    }

    #[test]
    fn export_holds_favorites_playlists_and_history_oldest_first() {
        let lib = filled();
        let backup = lib.export();
        assert_eq!(backup.format, FORMAT);
        assert_eq!(backup.version, VERSION);
        assert_eq!(ids(&backup.favorites), ["b0000000000", "a0000000000"]);
        assert_eq!(backup.playlists.len(), 1);
        assert_eq!(backup.playlists[0].name, "Mix");
        assert_eq!(
            ids(&backup.playlists[0].songs),
            ["c0000000000", "a0000000000"]
        );
        let plays: Vec<_> = backup
            .history
            .iter()
            .map(|p| (p.played_at.as_str(), p.song.video_id.as_str()))
            .collect();
        assert_eq!(
            plays,
            [
                ("2026-11-01T10:00:00+00:00", "a0000000000"),
                ("2026-11-01T11:00:00+00:00", "b0000000000")
            ]
        );
    }

    #[test]
    fn backup_json_round_trips_in_camel_case() {
        let backup = filled().export();
        let text = serde_json::to_string(&backup).unwrap();
        assert!(text.contains("\"exportedAt\""));
        assert!(text.contains("\"playedAt\""));
        assert_eq!(serde_json::from_str::<Backup>(&text).unwrap(), backup);
    }

    #[test]
    fn restore_into_an_empty_library_rebuilds_it() {
        let source = filled();
        let backup = source.export();
        let target = Library::new();
        let report = target.restore(backup.clone()).unwrap();
        assert_eq!(
            report,
            RestoreReport {
                favorites: 2,
                playlists: 1,
                plays: 2
            }
        );
        assert_eq!(target.favorites.list(), source.favorites.list());
        assert_eq!(target.playlists.all(), source.playlists.all());
        assert_eq!(target.plays(), source.plays());
    }

    #[test]
    fn restoring_twice_adds_nothing() {
        let lib = filled();
        let backup = lib.export();
        assert_eq!(lib.restore(backup).unwrap(), RestoreReport::default());
        assert_eq!(ids(&lib.favorites.list()), ["b0000000000", "a0000000000"]);
        assert_eq!(lib.playlists.all().len(), 1);
        assert_eq!(lib.plays().len(), 2);
    }

    #[test]
    fn restore_merges_with_what_is_there() {
        let backup = filled().export();
        let lib = Library::new();
        lib.favorites.add(song("z0000000000")).unwrap();
        lib.favorites.add(song("a0000000000")).unwrap();
        let mine = lib
            .playlists
            .create("Mine", vec![song("z0000000000")])
            .unwrap();
        lib.history
            .record_at(&song("z0000000000"), "2026-11-01T10:30:00+00:00")
            .unwrap();

        let report = lib.restore(backup).unwrap();

        assert_eq!(
            report,
            RestoreReport {
                favorites: 1,
                playlists: 1,
                plays: 2
            }
        );
        // Mine first, then the backup's missing ones in their order.
        assert_eq!(
            ids(&lib.favorites.list()),
            ["a0000000000", "z0000000000", "b0000000000"]
        );
        let all = lib.playlists.all();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], mine);
        assert_eq!(all[1].name, "Mix");
        // Newest first, in time order, not in the order they were added.
        assert_eq!(
            lib.plays(),
            [
                (
                    "2026-11-01T11:00:00+00:00".to_owned(),
                    "b0000000000".to_owned()
                ),
                (
                    "2026-11-01T10:30:00+00:00".to_owned(),
                    "z0000000000".to_owned()
                ),
                (
                    "2026-11-01T10:00:00+00:00".to_owned(),
                    "a0000000000".to_owned()
                ),
            ]
        );
        // New plays still go on top.
        lib.history.record(&song("n0000000000")).unwrap();
        assert_eq!(lib.plays()[0].1, "n0000000000");
    }

    #[test]
    fn a_playlist_whose_id_exists_is_left_alone() {
        let lib = filled();
        let mut backup = lib.export();
        let id = backup.playlists[0].id.clone();
        lib.playlists.rename(&id, "Renamed since").unwrap();
        backup.playlists[0].songs.push(song("x0000000000"));
        assert_eq!(lib.restore(backup).unwrap().playlists, 0);
        let kept = lib.playlists.get(&id).unwrap();
        assert_eq!(kept.name, "Renamed since");
        assert_eq!(ids(&kept.songs), ["c0000000000", "a0000000000"]);
    }

    #[test]
    fn play_times_are_stored_in_utc() {
        let lib = Library::new();
        let mut backup = lib.export();
        backup.history.push(BackupPlay {
            played_at: "2026-11-01T12:00:00+02:00".into(),
            song: song("a0000000000"),
        });
        lib.restore(backup.clone()).unwrap();
        assert_eq!(
            lib.plays(),
            [(
                "2026-11-01T10:00:00+00:00".to_owned(),
                "a0000000000".to_owned()
            )]
        );
        // The same instant written another way is the same play.
        assert_eq!(lib.restore(backup).unwrap().plays, 0);
    }

    fn rejected(edit: impl FnOnce(&mut Backup)) -> String {
        let source = filled();
        let mut backup = source.export();
        edit(&mut backup);
        let lib = Library::new();
        let err = lib.restore(backup).unwrap_err();
        assert!(matches!(err, RestoreError::Invalid(_)), "{err:?}");
        // Nothing was written.
        assert!(lib.favorites.list().is_empty());
        assert!(lib.playlists.all().is_empty());
        assert!(lib.plays().is_empty());
        err.to_string()
    }

    #[test]
    fn a_bad_file_is_refused_and_changes_nothing() {
        assert!(rejected(|b| b.format = "something".into()).contains("not a Pinson backup"));
        assert!(rejected(|b| b.version = VERSION + 1).contains("version"));
        assert!(rejected(|b| b.version = 0).contains("version"));
        assert!(rejected(|b| b.history[1].played_at = "yesterday".into()).contains("playedAt"));
        assert!(rejected(|b| b.playlists[0].name = "  ".into()).contains("name"));
        assert!(rejected(|b| b.playlists[0].id = "../x".into()).contains("id"));
        assert!(
            rejected(|b| {
                let copy = b.playlists[0].clone();
                b.playlists.push(copy);
            })
            .contains("twice")
        );
        assert!(rejected(|b| b.favorites[1].video_id = " ".into()).contains("videoId"));
        for odd in [
            "x&list=PL01",
            "abcdefghij#",
            "abc/defghij",
            "abc defghij",
            "short",
            &"a0000000000".repeat(64),
        ] {
            assert!(
                rejected(|b| b.favorites[0].video_id = odd.into()).contains("videoId"),
                "{odd}"
            );
            assert!(
                rejected(|b| b.playlists[0].songs[0].video_id = odd.into()).contains("videoId"),
                "{odd}"
            );
            assert!(
                rejected(|b| b.history[0].song.video_id = odd.into()).contains("videoId"),
                "{odd}"
            );
        }
    }

    #[test]
    fn a_backup_without_lists_reads_as_empty() {
        let backup: Backup = serde_json::from_str(
            r#"{"format":"pinson-backup","version":1,"exportedAt":"2026-12-06T10:00:00+00:00"}"#,
        )
        .unwrap();
        let lib = Library::new();
        assert_eq!(lib.restore(backup).unwrap(), RestoreReport::default());
    }
}
