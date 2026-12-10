//! The `Song` type shared by search, the queue and the API.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub video_id: String,
    pub title: String,
    pub artists: String,
    pub album: Option<String>,
    pub duration_secs: Option<u32>,
    pub artwork_url: Option<String>,
}

/// Length of a YouTube (and YouTube Music) video id.
pub const VIDEO_ID_LEN: usize = 11;

/// Whether `id` has the shape of a YouTube video id: exactly 11 letters,
/// digits, `-` or `_`. Ids become part of a yt-dlp URL and of file names,
/// so anything else (`&`, `#`, `/`, spaces, long strings) is refused.
pub fn valid_video_id(id: &str) -> bool {
    id.len() == VIDEO_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Parses "m:ss" or "h:mm:ss" into seconds.
pub fn parse_duration(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    parts.iter().try_fold(0u32, |acc, p| {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        acc.checked_mul(60)?.checked_add(p.parse().ok()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_ids_have_youtubes_shape() {
        for ok in ["FGBhQbmPwH8", "dQw4w9WgXcQ", "a-b_c-d_e-f", "00000000000"] {
            assert!(valid_video_id(ok), "{ok}");
        }
        for bad in [
            "",
            "abc",
            "FGBhQbmPwH",
            "FGBhQbmPwH8x",
            "FGBhQbmP&H8",
            "FGBhQbmP#H8",
            "FGBhQbm/wH8",
            "FGBhQb mPwH",
            "x&list=PLab",
            "../../etc/p",
            "FGBhQbmPwHé",
        ] {
            assert!(!valid_video_id(bad), "{bad:?}");
        }
        assert!(!valid_video_id(&"a".repeat(5000)));
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration("3:45"), Some(225));
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration("1:02:03"), Some(3723));
    }

    #[test]
    fn parse_duration_garbage() {
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("3:xx"), None);
    }

    #[test]
    fn song_serializes_camel_case() {
        let song = Song {
            video_id: "abc123".into(),
            title: "One More Time".into(),
            artists: "Daft Punk".into(),
            album: Some("Discovery".into()),
            duration_secs: Some(225),
            artwork_url: None,
        };
        let v = serde_json::to_value(&song).unwrap();
        assert_eq!(v["videoId"], "abc123");
        assert_eq!(v["durationSecs"], 225);
    }
}
