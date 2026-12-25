//! What a lyrics source is to the list.

use async_trait::async_trait;
use serde::Serialize;

use super::{Lyrics, LyricsQuery};

/// How finely lyrics follow the song, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LyricsTiming {
    /// Text only.
    Plain,
    /// Each line has its start time.
    Line,
    /// So do the words of at least one line.
    Word,
}

/// One place lyrics come from. The list ([`super::builtin_providers`]) asks it at most once per
/// lookup and gives it about 5 s, then drops the future; a source that can answer with less when
/// one of its requests hangs should give that request a shorter timeout of its own.
#[async_trait]
pub trait LyricsProvider: Send + Sync + 'static {
    /// The `source` of its lyrics, and its key in the saved list: never change it.
    fn id(&self) -> &'static str;

    /// Its name in the Sources sheet.
    fn name(&self) -> &'static str;

    /// The best it can give. It is not asked when that could not improve on what an earlier
    /// source found.
    fn timing(&self) -> LyricsTiming;

    /// Whether it needs a login before it can be asked.
    fn needs_login(&self) -> bool {
        false
    }

    /// Whether that login is set up. While it is not, the source stays off.
    fn configured(&self) -> bool {
        true
    }

    /// `None` when it has no lyrics for the song, `Err` when it could not tell.
    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>>;
}
