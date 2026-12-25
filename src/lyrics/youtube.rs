//! YouTube Music's own lyrics: plain text.

use std::sync::Arc;

use async_trait::async_trait;

use super::{Lyrics, LyricsProvider, LyricsQuery, LyricsTiming};
use crate::catalog::Catalog;

/// The `source` id of YouTube Music's lyrics.
pub const YOUTUBE: &str = "youtube";

/// YouTube Music as a source of the list.
pub struct YoutubeLyrics {
    catalog: Arc<dyn Catalog>,
}

impl YoutubeLyrics {
    pub fn new(catalog: Arc<dyn Catalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl LyricsProvider for YoutubeLyrics {
    fn id(&self) -> &'static str {
        YOUTUBE
    }

    fn name(&self) -> &'static str {
        "YouTube Music"
    }

    fn timing(&self) -> LyricsTiming {
        LyricsTiming::Plain
    }

    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        Ok(self
            .catalog
            .youtube_lyrics(&q.video_id)
            .await?
            .filter(|t| !t.trim().is_empty())
            .map(|plain| Lyrics {
                video_id: q.video_id.clone(),
                source: YOUTUBE,
                synced: false,
                lines: Vec::new(),
                plain: Some(plain),
                instrumental: false,
            }))
    }
}
