//! Which source's lyrics to serve.
//!
//! The sources are read in list order. Word-timed lyrics end the search, and so do line-timed ones
//! unless the listener prefers word-by-word; plain text never does while a later source could
//! still have timed lyrics. When the list runs out, the best timing found wins, the earlier source
//! on a tie. An instrumental answer ends the search too, but doesn't hide lyrics an earlier source
//! already had. A source that fails or takes longer than [`SOURCE_TIMEOUT`] is skipped.
//!
//! A source is asked once the one before it has answered, or after a short head start when that
//! one is slow, so sources that hang cost their time together rather than one after the other. The
//! answers are still read in list order, so being fast never wins over being first.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::time::Instant;

use super::{Lyrics, LyricsProvider, LyricsQuery, LyricsTiming};

/// How long a source gets to answer.
pub(super) const SOURCE_TIMEOUT: Duration = Duration::from_secs(5);
/// The last source of the list is asked at most this long after the first, so a lookup takes at
/// most this and [`SOURCE_TIMEOUT`], however long the list is.
const LAST_ASKED_AFTER: Duration = Duration::from_secs(4);
/// The most a slow source delays the next one.
const MAX_HEAD_START: Duration = Duration::from_millis(1500);

/// What the lookup is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Want {
    /// The lyrics to show.
    Best { prefer_word_by_word: bool },
    /// Any lyrics, asking as few sources as possible: one at a time, up to the first that has some.
    AnyText,
}

impl Want {
    /// Whether lyrics with this timing end the search.
    fn ends(self, timing: LyricsTiming) -> bool {
        match self {
            Want::Best {
                prefer_word_by_word,
            } => {
                timing == LyricsTiming::Word
                    || (timing == LyricsTiming::Line && !prefer_word_by_word)
            }
            Want::AnyText => true,
        }
    }

    fn head_start(self, sources: usize) -> Option<Duration> {
        match self {
            Want::Best { .. } => {
                let gaps = sources.saturating_sub(1).max(1) as u32;
                Some((LAST_ASKED_AFTER / gaps).min(MAX_HEAD_START))
            }
            Want::AnyText => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct Selected {
    pub lyrics: Option<Lyrics>,
    /// The best the list has. `false` when it was settled for at the end of a list where a source
    /// failed, which may do better next time.
    pub keep: bool,
}

enum Slot {
    Waiting,
    Asked,
    Done(Option<Lyrics>),
    Failed,
}

/// Where reading the answers in list order gets to.
enum Read {
    /// The answer is this source's (`None`: no source has lyrics).
    Settled { at: Option<usize>, keep: bool },
    /// It depends on this source, which hasn't answered.
    Needs(usize),
}

/// Reads the answers in list order. With `past_asked`, the sources still being asked count as
/// having nothing, which tells what to ask meanwhile.
fn read(
    providers: &[Arc<dyn LyricsProvider>],
    slots: &[Slot],
    want: Want,
    past_asked: bool,
) -> Read {
    let mut best: Option<(LyricsTiming, usize)> = None;
    let mut failed = false;
    for (i, (provider, slot)) in providers.iter().zip(slots).enumerate() {
        if best.is_some_and(|(timing, _)| provider.timing() <= timing) {
            continue; // can't improve on it
        }
        match slot {
            Slot::Asked if past_asked => {}
            Slot::Waiting | Slot::Asked => return Read::Needs(i),
            Slot::Failed => failed = true,
            Slot::Done(None) => {}
            Slot::Done(Some(found)) => {
                let timing = found.timing();
                if found.instrumental || want.ends(timing) {
                    let at = match best {
                        Some((_, earlier)) if found.instrumental => earlier,
                        _ => i,
                    };
                    return Read::Settled {
                        at: Some(at),
                        keep: true,
                    };
                }
                if best.is_none_or(|(b, _)| timing > b) {
                    best = Some((timing, i));
                }
            }
        }
    }
    Read::Settled {
        at: best.map(|(_, i)| i),
        keep: !failed,
    }
}

/// Asks `providers` (the active ones, in list order) for the song's lyrics. `Err` when none has
/// any and at least one failed.
pub(super) async fn select(
    providers: &[Arc<dyn LyricsProvider>],
    q: &LyricsQuery,
    want: Want,
) -> anyhow::Result<Selected> {
    let head_start = want.head_start(providers.len());
    let mut slots: Vec<Slot> = providers.iter().map(|_| Slot::Waiting).collect();
    let mut errors: Vec<String> = Vec::new();
    let mut asked = FuturesUnordered::new();
    let mut latest: Option<(usize, Instant)> = None;
    loop {
        if let Read::Settled { at, keep } = read(providers, &slots, want, false) {
            let lyrics = at.and_then(|i| match &mut slots[i] {
                Slot::Done(found) => found.take(),
                _ => None,
            });
            if lyrics.is_none() && !errors.is_empty() {
                anyhow::bail!("{}", errors.join("; "));
            }
            // Dropping `asked` cancels the requests that no longer matter.
            return Ok(Selected { lyrics, keep });
        }
        let next = match read(providers, &slots, want, true) {
            Read::Needs(i) => Some(i),
            Read::Settled { .. } => None,
        };
        // When the next source may be asked without an answer from the latest one.
        let next_at = match latest {
            Some((i, at)) if matches!(slots[i], Slot::Asked) => head_start.map(|h| at + h),
            _ => Some(Instant::now()),
        };
        if let (Some(i), Some(at)) = (next, next_at)
            && at <= Instant::now()
        {
            slots[i] = Slot::Asked;
            latest = Some((i, Instant::now()));
            let provider = &providers[i];
            asked.push(async move {
                let answer = tokio::time::timeout(SOURCE_TIMEOUT, provider.fetch(q)).await;
                (i, answer)
            });
            continue;
        }
        let head_start_over = async {
            match next.and(next_at) {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Undecided with nothing more to ask yet: at least one source is being asked.
            Some((i, answer)) = asked.next() => {
                slots[i] = match answer {
                    Ok(Ok(found)) => Slot::Done(found),
                    failure => {
                        let why = match failure {
                            Ok(Err(e)) => format!("{e:#}"),
                            _ => format!("no answer in {} s", SOURCE_TIMEOUT.as_secs()),
                        };
                        let name = providers[i].name();
                        tracing::warn!(video = %q.video_id, "lyrics from {name} skipped: {why}");
                        errors.push(format!("{name}: {why}"));
                        Slot::Failed
                    }
                };
            }
            () = head_start_over => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Fake, providers, query};
    use super::*;
    use crate::lyrics::LyricsTiming::*;

    const DEFAULT: Want = Want::Best {
        prefer_word_by_word: false,
    };
    const PREFER_WORDS: Want = Want::Best {
        prefer_word_by_word: true,
    };

    /// The source served (`None`: no lyrics).
    async fn served<const N: usize>(fakes: [&Fake; N], want: Want) -> Option<&'static str> {
        select(&providers(fakes.map(Clone::clone)), &query("song"), want)
            .await
            .unwrap()
            .lyrics
            .map(|l| l.source)
    }

    #[tokio::test]
    async fn the_first_source_with_timed_lyrics_wins_and_ends_the_search() {
        let a = Fake::new("a", Word);
        let b = Fake::new("b", Word).has(Line);
        let c = Fake::new("c", Word).has(Word);
        assert_eq!(served([&a, &b, &c], DEFAULT).await, Some("b"));
        assert_eq!((a.calls(), b.calls(), c.calls()), (1, 1, 0));
        assert_eq!(served([&c, &b, &a], DEFAULT).await, Some("c"));
    }

    #[tokio::test]
    async fn later_word_timing_beats_earlier_line_timing_only_when_preferred() {
        let line = Fake::new("line", Word).has(Line);
        let word = Fake::new("word", Word).has(Word);
        assert_eq!(served([&line, &word], DEFAULT).await, Some("line"));
        assert_eq!(word.calls(), 0);
        assert_eq!(served([&line, &word], PREFER_WORDS).await, Some("word"));
        // No words anywhere: the first line-timed source.
        let other = Fake::new("other", Word).has(Line);
        assert_eq!(served([&line, &other], PREFER_WORDS).await, Some("line"));
    }

    #[tokio::test]
    async fn later_line_timing_beats_earlier_plain_text() {
        let plain = Fake::new("plain", Plain).has(Plain);
        let line = Fake::new("line", Line).has(Line);
        for want in [DEFAULT, PREFER_WORDS] {
            assert_eq!(served([&plain, &line], want).await, Some("line"));
        }
        let none = Fake::new("none", Line);
        let more = Fake::new("more", Word).has(Plain);
        assert_eq!(served([&plain, &none, &more], DEFAULT).await, Some("plain"));
    }

    #[tokio::test]
    async fn a_source_that_cannot_do_better_is_not_asked() {
        let plain = Fake::new("plain", Word).has(Plain);
        let text = Fake::new("text", Plain).has(Plain);
        assert_eq!(served([&plain, &text], DEFAULT).await, Some("plain"));
        assert_eq!(text.calls(), 0);
        let line = Fake::new("line", Word).has(Line);
        let lines = Fake::new("lines", Line).has(Line);
        assert_eq!(served([&line, &lines], PREFER_WORDS).await, Some("line"));
        assert_eq!(lines.calls(), 0);
    }

    #[tokio::test]
    async fn an_instrumental_answer_ends_the_search() {
        let a = Fake::new("a", Word).instrumental();
        let b = Fake::new("b", Word).has(Word);
        assert_eq!(served([&a, &b], PREFER_WORDS).await, Some("a"));
        assert_eq!(b.calls(), 0);
        // It doesn't hide the lyrics an earlier source has.
        let plain = Fake::new("plain", Word).has(Plain);
        assert_eq!(served([&plain, &a, &b], DEFAULT).await, Some("plain"));
        assert_eq!(b.calls(), 0);
    }

    #[tokio::test]
    async fn a_failing_source_is_skipped() {
        let down = Fake::new("down", Word).failing();
        let line = Fake::new("line", Word).has(Line);
        assert_eq!(served([&down, &line], DEFAULT).await, Some("line"));
    }

    #[tokio::test]
    async fn an_answer_settled_for_after_a_failure_is_not_for_keeps() {
        let down = Fake::new("down", Word).failing();
        let plain = Fake::new("plain", Plain).has(Plain);
        let line = Fake::new("line", Line).has(Line);
        let keep = async |fakes: [&Fake; 2], want| {
            select(&providers(fakes.map(Clone::clone)), &query("song"), want)
                .await
                .unwrap()
                .keep
        };
        assert!(!keep([&down, &plain], DEFAULT).await);
        assert!(!keep([&down, &line], PREFER_WORDS).await);
        assert!(keep([&down, &line], DEFAULT).await, "as good as it gets");
        assert!(keep([&line, &down], DEFAULT).await, "never asked");
    }

    #[tokio::test]
    async fn nothing_found_is_an_error_when_a_source_failed() {
        let down = Fake::new("down", Word).failing();
        let none = Fake::new("none", Word);
        let down2 = Fake::new("down2", Word).failing();
        let err = select(
            &providers([down, none.clone(), down2]),
            &query("song"),
            DEFAULT,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("down: ") && err.contains("down2: "), "{err}");
        assert_eq!(served([&none], DEFAULT).await, None);
        assert_eq!(served([], DEFAULT).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_source_times_out_and_the_next_one_answers() {
        let hung = Fake::new("hung", Word).after(Duration::from_secs(600));
        let line = Fake::new("line", Word).has(Line);
        let start = Instant::now();
        assert_eq!(served([&hung, &line], DEFAULT).await, Some("line"));
        assert_eq!(start.elapsed(), SOURCE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_whole_list_of_hanging_sources_ends_in_time() {
        const IDS: [&str; 9] = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        let hung = IDS.map(|id| Fake::new(id, Word).after(Duration::from_secs(600)));
        let start = Instant::now();
        select(&providers(hung.clone()), &query("song"), DEFAULT)
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(hung.iter().all(|h| h.calls() == 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_source_still_wins_over_a_fast_later_one() {
        let slow = Fake::new("slow", Word)
            .has(Line)
            .after(Duration::from_secs(3));
        let fast = Fake::new("fast", Word).has(Line);
        let last = Fake::new("last", Word).has(Line);
        assert_eq!(served([&slow, &fast, &last], DEFAULT).await, Some("slow"));
        // "fast" was asked meanwhile, and has all "last" could add.
        assert_eq!((fast.calls(), last.calls()), (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_source_that_answers_quickly_is_the_only_one_asked() {
        let a = Fake::new("a", Word)
            .has(Line)
            .after(Duration::from_millis(900));
        let b = Fake::new("b", Word).has(Line);
        assert_eq!(served([&a, &b], DEFAULT).await, Some("a"));
        assert_eq!(b.calls(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn any_text_stops_at_the_first_lyrics_and_asks_one_source_at_a_time() {
        let none = Fake::new("none", Word);
        let slow = Fake::new("slow", Plain)
            .has(Plain)
            .after(Duration::from_secs(4));
        let word = Fake::new("word", Word).has(Word);
        assert_eq!(
            served([&none, &slow, &word], Want::AnyText).await,
            Some("slow")
        );
        assert_eq!(word.calls(), 0);
    }
}
