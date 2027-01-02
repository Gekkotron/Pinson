//! The autoplay switch and the filter that turns a radio into suggestions.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::hidden::HiddenSet;
use crate::song::Song;
use crate::stats::split_artists;

/// Settings key holding "on" or "off".
pub const AUTOPLAY_SETTING: &str = "autoplay";
/// Settings key holding the crossfade length in whole seconds.
pub const CROSSFADE_SETTING: &str = "crossfade";
/// Settings key holding the repeat mode: "off", "all" or "one".
pub const REPEAT_SETTING: &str = "repeat";
/// Crossfade length when nothing valid is stored.
const DEFAULT_CROSSFADE_SECS: u32 = 6;
/// Longest crossfade.
const MAX_CROSSFADE_SECS: u32 = 12;
/// Most suggestions shown at once.
pub const SHOWN_SUGGESTIONS: usize = 10;
/// How many of the latest plays are kept out of suggestions.
pub const RECENT_FILTER: usize = 50;
/// How many of the latest plays count as heard lately: [`vary`] puts those songs after
/// the ones not heard lately.
pub const HEARD_WINDOW: usize = 500;

/// On unless the stored value is "off".
pub fn autoplay_enabled(db: &Db) -> anyhow::Result<bool> {
    Ok(db.setting(AUTOPLAY_SETTING)?.as_deref() != Some("off"))
}

pub fn set_autoplay_enabled(db: &Db, on: bool) -> anyhow::Result<()> {
    db.set_setting(AUTOPLAY_SETTING, if on { "on" } else { "off" })
}

/// Crossfade length in seconds: 6 when missing or invalid, else clamped to 0..=12.
pub fn crossfade_secs(db: &Db) -> anyhow::Result<u32> {
    Ok(db
        .setting(CROSSFADE_SETTING)?
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(DEFAULT_CROSSFADE_SECS, |s| s.min(MAX_CROSSFADE_SECS)))
}

pub fn set_crossfade_secs(db: &Db, secs: u32) -> anyhow::Result<()> {
    db.set_setting(CROSSFADE_SETTING, &secs.to_string())
}

/// What happens when a song, or the queue, ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    /// Play on to the next song.
    #[default]
    Off,
    /// Loop the songs that were queued.
    All,
    /// Play the current song again.
    One,
}

impl Repeat {
    fn as_str(self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }
}

/// The stored repeat mode: off when missing or invalid.
pub fn repeat_mode(db: &Db) -> anyhow::Result<Repeat> {
    Ok(match db.setting(REPEAT_SETTING)?.as_deref() {
        Some("all") => Repeat::All,
        Some("one") => Repeat::One,
        _ => Repeat::Off,
    })
}

pub fn set_repeat_mode(db: &Db, mode: Repeat) -> anyhow::Result<()> {
    db.set_setting(REPEAT_SETTING, mode.as_str())
}

/// The radio in its order, without excluded or hidden songs or repeats, cut to
/// `SHOWN_SUGGESTIONS`.
pub fn pick_suggestions(
    radio: &[Song],
    exclude: &HashSet<String>,
    hidden: &HiddenSet,
) -> Vec<Song> {
    let mut songs = suggestable(radio, exclude, hidden);
    songs.truncate(SHOWN_SUGGESTIONS);
    songs
}

/// The radio in its order, without excluded or hidden songs or repeats.
pub fn suggestable(radio: &[Song], exclude: &HashSet<String>, hidden: &HiddenSet) -> Vec<Song> {
    let mut seen = HashSet::new();
    radio
        .iter()
        .filter(|s| {
            !exclude.contains(&s.video_id) && !hidden.hides(s) && seen.insert(s.video_id.clone())
        })
        .cloned()
        .collect()
}

/// The songs to suggest from while YouTube playback is broken: the radio's songs found in
/// `local` (songs with an offline copy) first, in radio order, then the rest of `local`.
pub fn prefer_offline(radio: &[Song], local: Vec<Song>) -> Vec<Song> {
    let local_ids: HashSet<&str> = local.iter().map(|s| s.video_id.as_str()).collect();
    let first: Vec<Song> = radio
        .iter()
        .filter(|s| local_ids.contains(s.video_id.as_str()))
        .cloned()
        .collect();
    let taken: HashSet<String> = first.iter().map(|s| s.video_id.clone()).collect();
    let rest = local.into_iter().filter(|s| !taken.contains(&s.video_id));
    first.into_iter().chain(rest).collect()
}

/// How fast YouTube Music's order loses weight in [`vary`]'s shuffle: the song this far
/// down the radio is half as likely to come first as the top one.
const HALF_WEIGHT_AT: f64 = 8.0;

/// Orders a freshly loaded radio for variety, so the same song doesn't start the same
/// suggestions every time: songs not in `heard` (the latest plays) before those in it, and
/// in each group a shuffle that still favours YouTube Music's order. Artists are spread
/// later, by [`spread_suggestions`], once the songs that won't be suggested are left out.
pub fn vary(radio: Vec<Song>, heard: &HashSet<String>, rng: &mut impl rand::Rng) -> Vec<Song> {
    let (old, fresh): (Vec<Song>, Vec<Song>) =
        radio.into_iter().partition(|s| heard.contains(&s.video_id));
    let mut out = weighted_shuffle(fresh, rng);
    out.extend(weighted_shuffle(old, rng));
    out
}

/// Spreads the artists of suggestions (a [`vary`]-ordered radio, already without the songs
/// that can't be suggested), so no artist follows itself when another can go between,
/// starting after `after` (the song the suggestions play after). Songs in `heard` stay
/// after the others.
pub fn spread_suggestions(
    songs: Vec<Song>,
    after: Option<&Song>,
    heard: &HashSet<String>,
) -> Vec<Song> {
    let (old, fresh): (Vec<Song>, Vec<Song>) =
        songs.into_iter().partition(|s| heard.contains(&s.video_id));
    let mut last = after.map(artist_keys).unwrap_or_default();
    let mut out = Vec::with_capacity(fresh.len() + old.len());
    for group in [fresh, old] {
        spread_artists(group, &mut last, &mut out);
    }
    out
}

/// A random order in which a song's chance to come early halves every [`HALF_WEIGHT_AT`]
/// places: each song draws an exponential time whose rate is its weight, and the earliest
/// goes first.
fn weighted_shuffle(songs: Vec<Song>, rng: &mut impl rand::Rng) -> Vec<Song> {
    let mut keyed: Vec<(f64, Song)> = songs
        .into_iter()
        .enumerate()
        .map(|(at, song)| {
            // In (0, 1], so the logarithm is finite.
            let u = 1.0 - rng.random::<f64>();
            (-u.ln() * (at as f64 / HALF_WEIGHT_AT).exp2(), song)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
    keyed.into_iter().map(|(_, song)| song).collect()
}

/// Appends `songs` to `out` nearly in their order, but never an artist of the song before
/// (`last`) when another can go first. The most common artist is placed as soon as leaving
/// it for later would force two of its songs together.
fn spread_artists(songs: Vec<Song>, last: &mut HashSet<String>, out: &mut Vec<Song>) {
    let mut rest: Vec<(HashSet<String>, Song)> =
        songs.into_iter().map(|s| (artist_keys(&s), s)).collect();
    while !rest.is_empty() {
        let fits = |keys: &HashSet<String>| keys.is_disjoint(last);
        let crowded = most_common_artist(&rest).filter(|(_, count)| *count > rest.len() - count);
        let at = crowded
            .and_then(|(artist, _)| {
                rest.iter()
                    .position(|(keys, _)| keys.contains(&artist) && fits(keys))
            })
            .or_else(|| rest.iter().position(|(keys, _)| fits(keys)))
            .unwrap_or(0);
        let (keys, song) = rest.remove(at);
        *last = keys;
        out.push(song);
    }
}

/// The artist credited on the most songs, and on how many.
fn most_common_artist(songs: &[(HashSet<String>, Song)]) -> Option<(String, usize)> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for key in songs.iter().flat_map(|(keys, _)| keys) {
        *counts.entry(key).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
        .map(|(key, count)| (key.to_owned(), count))
}

/// A song's credited artists, trimmed and lowercase.
fn artist_keys(song: &Song) -> HashSet<String> {
    split_artists(&song.artists)
        .into_iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| !a.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn song(id: &str) -> Song {
        Song {
            video_id: id.into(),
            title: id.into(),
            artists: "a".into(),
            album: None,
            duration_secs: None,
            artwork_url: None,
        }
    }

    fn ids(songs: &[Song]) -> Vec<&str> {
        songs.iter().map(|s| s.video_id.as_str()).collect()
    }

    #[test]
    fn autoplay_is_on_by_default() {
        assert!(autoplay_enabled(&Db::in_memory()).unwrap());
    }

    #[test]
    fn autoplay_setting_round_trips() {
        let db = Db::in_memory();
        set_autoplay_enabled(&db, false).unwrap();
        assert!(!autoplay_enabled(&db).unwrap());
        assert_eq!(
            db.setting(AUTOPLAY_SETTING).unwrap().as_deref(),
            Some("off")
        );
        set_autoplay_enabled(&db, true).unwrap();
        assert!(autoplay_enabled(&db).unwrap());
    }

    #[test]
    fn crossfade_defaults_to_six_and_round_trips() {
        let db = Db::in_memory();
        assert_eq!(crossfade_secs(&db).unwrap(), 6);
        set_crossfade_secs(&db, 0).unwrap();
        assert_eq!(crossfade_secs(&db).unwrap(), 0);
        set_crossfade_secs(&db, 12).unwrap();
        assert_eq!(crossfade_secs(&db).unwrap(), 12);
    }

    #[test]
    fn crossfade_invalid_or_large_values_are_fixed() {
        let db = Db::in_memory();
        db.set_setting(CROSSFADE_SETTING, "abc").unwrap();
        assert_eq!(crossfade_secs(&db).unwrap(), 6);
        db.set_setting(CROSSFADE_SETTING, "99").unwrap();
        assert_eq!(crossfade_secs(&db).unwrap(), 12);
    }

    #[test]
    fn repeat_defaults_to_off_and_round_trips() {
        let db = Db::in_memory();
        assert_eq!(repeat_mode(&db).unwrap(), Repeat::Off);
        for mode in [Repeat::All, Repeat::One, Repeat::Off] {
            set_repeat_mode(&db, mode).unwrap();
            assert_eq!(repeat_mode(&db).unwrap(), mode);
        }
        set_repeat_mode(&db, Repeat::One).unwrap();
        assert_eq!(db.setting(REPEAT_SETTING).unwrap().as_deref(), Some("one"));
    }

    #[test]
    fn repeat_invalid_value_is_off() {
        let db = Db::in_memory();
        db.set_setting(REPEAT_SETTING, "loop").unwrap();
        assert_eq!(repeat_mode(&db).unwrap(), Repeat::Off);
    }

    #[test]
    fn pick_drops_excluded_and_repeats() {
        let radio: Vec<Song> = ["S", "a", "b", "a", "q", "c"].map(song).into();
        let exclude: HashSet<String> = ["S", "q"].map(String::from).into();
        assert_eq!(
            ids(&pick_suggestions(&radio, &exclude, &HiddenSet::default())),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn pick_stops_at_ten() {
        let radio: Vec<Song> = (0..25).map(|i| song(&format!("s{i}"))).collect();
        let picked = pick_suggestions(&radio, &HashSet::new(), &HiddenSet::default());
        assert_eq!(picked, radio[..10]);
    }

    #[test]
    fn pick_of_a_fully_excluded_radio_is_empty() {
        let radio: Vec<Song> = ["a", "b"].map(song).into();
        let exclude: HashSet<String> = ["a", "b"].map(String::from).into();
        assert!(pick_suggestions(&radio, &exclude, &HiddenSet::default()).is_empty());
    }

    #[test]
    fn pick_drops_hidden_songs_and_artists_and_still_gives_ten() {
        let mut radio: Vec<Song> = (0..30).map(|i| song(&format!("s{i}"))).collect();
        radio[2].artists = "Bad, Good".into();
        radio[5].artists = "bad".into();
        let hidden = HiddenSet {
            songs: ["s0", "s1"].map(String::from).into(),
            artists: ["bad"].map(String::from).into(),
        };
        let picked = pick_suggestions(&radio, &HashSet::new(), &hidden);
        assert_eq!(picked.len(), SHOWN_SUGGESTIONS);
        assert_eq!(
            ids(&picked),
            [
                "s3", "s4", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13"
            ]
        );
    }

    #[test]
    fn pick_of_a_fully_hidden_radio_is_empty() {
        let radio: Vec<Song> = ["a", "b"].map(song).into();
        let hidden = HiddenSet {
            songs: HashSet::new(),
            artists: ["a"].map(String::from).into(),
        };
        assert!(pick_suggestions(&radio, &HashSet::new(), &hidden).is_empty());
    }

    #[test]
    fn broken_youtube_prefers_offline_songs_radio_ones_first() {
        let radio = ["r1", "x", "r2", "y"].map(song);
        let local = vec![song("f1"), song("r2"), song("f2"), song("r1")];
        assert_eq!(
            ids(&prefer_offline(&radio, local)),
            ["r1", "r2", "f1", "f2"]
        );
        assert_eq!(ids(&prefer_offline(&radio, Vec::new())), Vec::<&str>::new());
        assert_eq!(ids(&prefer_offline(&[], vec![song("f1")])), ["f1"]);
    }

    fn by(id: &str, artists: &str) -> Song {
        Song {
            artists: artists.into(),
            ..song(id)
        }
    }

    fn varied(radio: &[Song], heard: &[&str], seed: u64) -> Vec<Song> {
        vary(
            radio.to_vec(),
            &set(heard),
            &mut StdRng::seed_from_u64(seed),
        )
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|h| h.to_string()).collect()
    }

    fn spread(songs: &[Song], after: &Song, heard: &[&str]) -> Vec<Song> {
        spread_suggestions(songs.to_vec(), Some(after), &set(heard))
    }

    /// Thirty songs, each by its own artist.
    fn solo_radio() -> Vec<Song> {
        (0..30)
            .map(|i| by(&format!("s{i}"), &format!("artist {i}")))
            .collect()
    }

    #[test]
    fn vary_keeps_every_song() {
        let radio = solo_radio();
        for seed in 0..20 {
            let mut out = ids(&varied(&radio, &[], seed))
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            out.sort();
            let mut want: Vec<String> = radio.iter().map(|s| s.video_id.clone()).collect();
            want.sort();
            assert_eq!(out, want);
        }
    }

    #[test]
    fn vary_changes_the_order_from_one_start_to_the_next() {
        let radio = solo_radio();
        let orders: HashSet<Vec<String>> = (0..10)
            .map(|seed| {
                ids(&varied(&radio, &[], seed))
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .collect();
        assert!(orders.len() >= 9, "only {} different orders", orders.len());
        let firsts: HashSet<String> = (0..50)
            .map(|seed| varied(&radio, &[], seed)[0].video_id.clone())
            .collect();
        assert!(
            firsts.len() >= 5,
            "only {} different first songs",
            firsts.len()
        );
    }

    #[test]
    fn vary_still_favours_the_radio_top() {
        let radio = solo_radio();
        let runs = 1000;
        let top_first = (0..runs)
            .filter(|&seed| {
                let out = varied(&radio, &[], seed);
                let at = |id: &str| out.iter().position(|s| s.video_id == id).unwrap();
                at("s0") < at("s29")
            })
            .count();
        assert!(
            top_first > runs as usize * 7 / 10,
            "top first {top_first} / {runs}"
        );
        let firsts_in_top_ten = (0..runs)
            .filter(|&seed| {
                let first = &varied(&radio, &[], seed)[0].video_id;
                radio[..10].iter().any(|s| &s.video_id == first)
            })
            .count();
        assert!(
            firsts_in_top_ten > runs as usize * 55 / 100,
            "first in top ten {firsts_in_top_ten} / {runs}"
        );
    }

    #[test]
    fn vary_puts_songs_heard_lately_after_fresh_ones() {
        let radio = solo_radio();
        let heard = ["s0", "s1", "s2", "s3", "s4"];
        for seed in 0..50 {
            let out = varied(&radio, &heard, seed);
            let tail: HashSet<&str> = ids(&out[25..]).into_iter().collect();
            assert_eq!(tail, heard.into_iter().collect(), "seed {seed}");
        }
    }

    #[test]
    fn varied_then_spread_keeps_artists_apart_when_it_can() {
        // A radio full of the seed's artist, like YouTube Music's often are.
        let mut radio: Vec<Song> = (0..12).map(|i| by(&format!("x{i}"), "X")).collect();
        radio.extend((0..12).map(|i| by(&format!("o{i}"), &format!("Other {i}"))));
        for seed in 0..50 {
            let out = spread(&varied(&radio, &[], seed), &by("S", "x"), &[]);
            assert_eq!(out.len(), radio.len());
            assert_ne!(
                out[0].artists, "X",
                "seed {seed}: first follows the seed's artist"
            );
            for pair in out.windows(2) {
                assert!(
                    !(pair[0].artists == "X" && pair[1].artists == "X"),
                    "seed {seed}: {} then {}",
                    pair[0].video_id,
                    pair[1].video_id
                );
            }
        }
    }

    #[test]
    fn spread_keeps_the_order_when_no_artist_follows_itself() {
        let songs = vec![by("a", "X"), by("b", "Y"), by("c", "X")];
        assert_eq!(ids(&spread(&songs, &by("S", "Z"), &[])), ["a", "b", "c"]);
    }

    #[test]
    fn spread_moves_a_song_by_the_artist_before_it() {
        let songs = vec![by("x1", "X"), by("f", "F")];
        assert_eq!(ids(&spread(&songs, &by("S", "X"), &[])), ["f", "x1"]);
        let songs = vec![by("a", "X"), by("b", "X"), by("c", "Y"), by("d", "Z")];
        assert_eq!(
            ids(&spread(&songs, &by("S", "W"), &[])),
            ["a", "c", "b", "d"]
        );
    }

    #[test]
    fn spread_without_a_song_before_starts_with_the_first() {
        let songs = vec![by("x1", "X"), by("x2", "X"), by("f", "F")];
        assert_eq!(
            ids(&spread_suggestions(songs, None, &HashSet::new())),
            ["x1", "f", "x2"]
        );
    }

    #[test]
    fn spread_keeps_songs_heard_lately_after_the_others() {
        let songs = vec![by("f1", "X"), by("f2", "X"), by("h", "Y")];
        // h could go between the two X songs, but it was heard lately.
        assert_eq!(
            ids(&spread(&songs, &by("S", "Z"), &["h"])),
            ["f1", "f2", "h"]
        );
        // The first heard song still avoids the artist of the last fresh one.
        let songs = vec![by("f", "X"), by("h1", "X"), by("h2", "Y")];
        assert_eq!(
            ids(&spread(&songs, &by("S", "Z"), &["h1", "h2"])),
            ["f", "h2", "h1"]
        );
    }

    #[test]
    fn spread_counts_a_shared_credit_as_the_same_artist() {
        let songs = vec![by("a", "Y feat. Z"), by("b", "W")];
        assert_eq!(ids(&spread(&songs, &by("S", "X & Z"), &[])), ["b", "a"]);
    }

    #[test]
    fn spread_keeps_an_artist_twice_in_a_row_when_nothing_else_is_left() {
        let songs = vec![by("a", "X"), by("b", "X"), by("c", "Y")];
        assert_eq!(ids(&spread(&songs, &by("S", "X"), &[])), ["c", "a", "b"]);
    }

    #[test]
    fn vary_and_spread_of_nothing_is_nothing() {
        assert!(varied(&[], &["S"], 1).is_empty());
        assert!(spread(&[], &by("S", "X"), &["S"]).is_empty());
    }
}
