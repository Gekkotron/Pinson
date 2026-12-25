//! A made-up source for the tests of the list.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::{LyricLine, LyricWord, Lyrics, LyricsProvider, LyricsQuery, LyricsTiming};

#[derive(Clone)]
enum Answer {
    Nothing,
    Lyrics(LyricsTiming),
    Instrumental,
    Failure,
}

/// Clones share their call count and login.
#[derive(Clone)]
pub struct Fake {
    id: &'static str,
    best: LyricsTiming,
    answer: Answer,
    delay: Duration,
    needs_login: bool,
    logged_in: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl Fake {
    /// A source with no lyrics, which could give up to `best`.
    pub fn new(id: &'static str, best: LyricsTiming) -> Self {
        Self {
            id,
            best,
            answer: Answer::Nothing,
            delay: Duration::ZERO,
            needs_login: false,
            logged_in: Arc::default(),
            calls: Arc::default(),
        }
    }

    pub fn has(mut self, timing: LyricsTiming) -> Self {
        self.answer = Answer::Lyrics(timing);
        self
    }

    pub fn instrumental(mut self) -> Self {
        self.answer = Answer::Instrumental;
        self
    }

    pub fn failing(mut self) -> Self {
        self.answer = Answer::Failure;
        self
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn needs_login(mut self) -> Self {
        self.needs_login = true;
        self
    }

    pub fn log_in(&self) {
        self.logged_in.store(true, Ordering::SeqCst);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl LyricsProvider for Fake {
    fn id(&self) -> &'static str {
        self.id
    }

    fn name(&self) -> &'static str {
        self.id
    }

    fn timing(&self) -> LyricsTiming {
        self.best
    }

    fn needs_login(&self) -> bool {
        self.needs_login
    }

    fn configured(&self) -> bool {
        !self.needs_login || self.logged_in.load(Ordering::SeqCst)
    }

    async fn fetch(&self, q: &LyricsQuery) -> anyhow::Result<Option<Lyrics>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let lyrics = |timing: Option<LyricsTiming>| {
            let timed = timing > Some(LyricsTiming::Plain);
            let words = match timing {
                Some(LyricsTiming::Word) => vec![LyricWord {
                    time_ms: 1000,
                    text: "la".into(),
                }],
                _ => Vec::new(),
            };
            let line = LyricLine {
                time_ms: 1000,
                text: "la".into(),
                words,
            };
            Ok(Some(Lyrics {
                video_id: q.video_id.clone(),
                source: self.id,
                synced: timed,
                lines: timed.then_some(line).into_iter().collect(),
                plain: timing.map(|_| "la".into()),
                instrumental: timing.is_none(),
            }))
        };
        match self.answer {
            Answer::Nothing => Ok(None),
            Answer::Lyrics(timing) => lyrics(Some(timing)),
            Answer::Instrumental => lyrics(None),
            Answer::Failure => anyhow::bail!("{} is down", self.id),
        }
    }
}

pub fn providers<const N: usize>(fakes: [Fake; N]) -> Vec<Arc<dyn LyricsProvider>> {
    fakes
        .into_iter()
        .map(|f| Arc::new(f) as Arc<dyn LyricsProvider>)
        .collect()
}

pub fn query(video_id: &str) -> LyricsQuery {
    LyricsQuery {
        video_id: video_id.into(),
        title: "t".into(),
        artists: "a".into(),
        album: None,
        duration_secs: None,
    }
}
