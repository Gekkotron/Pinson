//! LRC text: time-stamped lines, with timed words in "enhanced LRC".

use super::{LyricLine, LyricWord};

/// One `[mm:ss.xx]` stamp at the start of `s`: (milliseconds, rest).
fn take_stamp(s: &str) -> Option<(u64, &str)> {
    take_stamp_in(s, '[', ']')
}

/// One `open mm:ss.xx close` stamp at the start of `s`: (milliseconds, rest).
fn take_stamp_in(s: &str, open: char, close: char) -> Option<(u64, &str)> {
    let s = s.strip_prefix(open)?;
    let (stamp, rest) = s.split_once(close)?;
    let (min, secs) = stamp.split_once(':')?;
    let (secs, frac) = match secs.split_once('.') {
        Some((s, f)) => (s, f),
        None => (secs, ""),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(min) || !digits(secs) || !(frac.is_empty() || digits(frac)) {
        return None;
    }
    // The fraction is a decimal: ".5" is 500 ms, ".345" is 345 ms.
    let millis: u64 = frac
        .chars()
        .chain("000".chars())
        .take(3)
        .collect::<String>()
        .parse()
        .ok()?;
    // Checked, so a stamp too big for the milliseconds to fit is no stamp rather than a panic.
    let total = min
        .parse::<u64>()
        .ok()?
        .checked_mul(60_000)?
        .checked_add(secs.parse::<u64>().ok()?.checked_mul(1000)?)?
        .checked_add(millis)?;
    Some((total, rest))
}

/// Parses LRC text. Lines without a valid time stamp (tags, noise) are
/// dropped; a line with several stamps yields one entry per stamp; the result
/// is sorted by time.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start();
        let mut times = Vec::new();
        while let Some((ms, after)) = take_stamp(rest) {
            times.push(ms);
            rest = after;
        }
        if times.is_empty() {
            continue;
        }
        let (line_text, base, words) = match split_words(rest, &times) {
            Some((base, words)) => (words.iter().map(|w| w.text.as_str()).collect(), base, words),
            None => (rest.trim().to_owned(), 0, Vec::new()),
        };
        lines.extend(times.into_iter().map(|time_ms| {
            LyricLine {
                time_ms,
                text: line_text.clone(),
                // A repeated line ([a][b]…) sings its words at the same offsets from each stamp.
                words: words
                    .iter()
                    .map(|w| LyricWord {
                        time_ms: w.time_ms.saturating_add(time_ms).saturating_sub(base),
                        text: w.text.clone(),
                    })
                    .collect(),
            }
        }));
    }
    lines.sort_by_key(|l| l.time_ms);
    lines
}

/// How long before its line stamp a line's first word stamp may be and still belong to it.
const EARLY_WORD_MS: u64 = 1000;

/// The timed words of a line's text after its line stamps `times`, when it has `<mm:ss.xx>` word
/// stamps (`None` otherwise), with the line stamp they are written for: the last one at or before
/// the first word stamp, or up to [`EARLY_WORD_MS`] after it (the earliest one if none is),
/// whatever order the stamps are written in.
/// Text before the first word stamp starts at that line stamp, or at the first word stamp when it
/// is earlier, so it never lights after the word that follows it. Spaces are kept at the end of each
/// word (a space written after a word stamp moves to the word before), runs of them shrink to
/// one, and the line's ends are trimmed, so the words joined are the line's clean text. A stamp
/// followed by no text (the end of the last word) adds nothing.
fn split_words(text: &str, times: &[u64]) -> Option<(u64, Vec<LyricWord>)> {
    // Each piece of text with its word stamp; `None` for the text before the first one.
    let mut pieces: Vec<(Option<u64>, &str)> = Vec::new();
    let mut at = None;
    let mut rest = text;
    let mut stamped = false;
    loop {
        // The text up to the next `<` that opens a valid stamp.
        let mut cut = None;
        let mut from = 0;
        while let Some(i) = rest[from..].find('<').map(|i| i + from) {
            if let Some((ms, after)) = take_stamp_in(&rest[i..], '<', '>') {
                cut = Some((i, ms, after));
                break;
            }
            from = i + 1;
        }
        match cut {
            Some((i, ms, after)) => {
                pieces.push((at, &rest[..i]));
                stamped = true;
                at = Some(ms);
                rest = after;
            }
            None => {
                pieces.push((at, rest));
                break;
            }
        }
    }
    if !stamped {
        return None;
    }
    let first_word = pieces.iter().find_map(|&(at, _)| at)?;
    let base = times
        .iter()
        .copied()
        .filter(|&t| t <= first_word.saturating_add(EARLY_WORD_MS))
        .max()
        .or_else(|| times.iter().copied().min())?;
    let lead = base.min(first_word);
    let mut words: Vec<LyricWord> = Vec::new();
    for (at, raw) in pieces {
        let mut piece = String::new();
        for (i, part) in raw.split(char::is_whitespace).enumerate() {
            if i > 0 && !piece.ends_with(' ') {
                piece.push(' ');
            }
            piece.push_str(part);
        }
        // A leading space ends the word before, so each word keeps the space after it.
        if piece.starts_with(' ')
            && let Some(w) = words.last_mut()
            && !w.text.ends_with(' ')
        {
            w.text.push(' ');
        }
        let piece = piece.trim_start();
        if piece.is_empty() {
            continue;
        }
        words.push(LyricWord {
            time_ms: at.unwrap_or(lead),
            text: piece.to_owned(),
        });
    }
    if let Some(w) = words.last_mut() {
        w.text.truncate(w.text.trim_end().len());
    }
    Some((base, words))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(time_ms: u64, text: &str) -> LyricLine {
        LyricLine {
            time_ms,
            text: text.into(),
            words: Vec::new(),
        }
    }

    fn word(time_ms: u64, text: &str) -> LyricWord {
        LyricWord {
            time_ms,
            text: text.into(),
        }
    }

    fn joined(l: &LyricLine) -> String {
        l.words.iter().map(|w| w.text.as_str()).collect()
    }

    #[test]
    fn parse_lrc_reads_word_stamps_and_cleans_the_text() {
        let l = parse_lrc("[00:12.00]<00:12.00>One <00:12.50>more <00:13.10>time<00:14.00>");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].time_ms, 12000);
        assert_eq!(l[0].text, "One more time");
        assert_eq!(
            l[0].words,
            vec![
                word(12000, "One "),
                word(12500, "more "),
                word(13100, "time")
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_word_stamps_keep_syllables_and_leading_text() {
        // Text before the first word stamp starts with the line; a syllable split has no space.
        let l = parse_lrc("[00:01.00]Oh <00:01.40>beau<00:01.70>ti<00:01.90>ful   <00:02.50> day ");
        assert_eq!(l[0].text, "Oh beautiful day");
        assert_eq!(
            l[0].words,
            vec![
                word(1000, "Oh "),
                word(1400, "beau"),
                word(1700, "ti"),
                word(1900, "ful "),
                word(2500, "day"),
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_word_stamps_follow_each_repeat_of_a_line() {
        let l = parse_lrc("[00:01.00][01:01.00]<00:01.00>Hey <00:01.50>you");
        assert_eq!(l[0].words, vec![word(1000, "Hey "), word(1500, "you")]);
        assert_eq!(l[1].words, vec![word(61000, "Hey "), word(61500, "you")]);
    }

    #[test]
    fn parse_lrc_word_stamps_of_a_repeat_count_from_the_stamp_they_follow() {
        // Line stamps out of order: the word stamps belong to the 10 s copy, not the first one written.
        let l = parse_lrc("[00:30.00][00:10.00]<00:10.00>Hey <00:10.50>you");
        assert_eq!(l[0].time_ms, 10000);
        assert_eq!(l[0].words, vec![word(10000, "Hey "), word(10500, "you")]);
        assert_eq!(l[1].time_ms, 30000);
        assert_eq!(l[1].words, vec![word(30000, "Hey "), word(30500, "you")]);
        // Word stamps written for the later copy.
        let l = parse_lrc("[00:10.00][00:30.00]<00:30.00>Hey <00:30.50>you");
        assert_eq!(l[0].words, vec![word(10000, "Hey "), word(10500, "you")]);
        assert_eq!(l[1].words, vec![word(30000, "Hey "), word(30500, "you")]);
    }

    #[test]
    fn parse_lrc_word_stamps_a_little_early_still_belong_to_their_line_stamp() {
        // The first word is stamped 50 ms before the 30 s copy it is written for.
        let l = parse_lrc("[00:30.00][00:10.00]<00:29.95>Hey <00:30.40>you");
        assert_eq!(l[0].time_ms, 10000);
        assert_eq!(l[0].words, vec![word(9950, "Hey "), word(10400, "you")]);
        assert_eq!(l[1].time_ms, 30000);
        assert_eq!(l[1].words, vec![word(29950, "Hey "), word(30400, "you")]);
        // A line stamp more than a second after the first word is another copy's.
        let l = parse_lrc("[00:10.00][00:12.00]<00:10.50>Hey <00:11.00>you");
        assert_eq!(l[0].words, vec![word(10500, "Hey "), word(11000, "you")]);
        assert_eq!(l[1].words, vec![word(12500, "Hey "), word(13000, "you")]);
    }

    #[test]
    fn parse_lrc_text_before_an_early_first_word_stamp_does_not_light_after_it() {
        // The 30 s line stamp is 50 ms after the first word: the unstamped "Oh" starts with "Hey",
        // not after it (the view lights words up to the first one later than the position).
        let l = parse_lrc("[00:30.00][00:10.00]Oh <00:29.95>Hey");
        assert_eq!(l[0].words, vec![word(9950, "Oh "), word(9950, "Hey")]);
        assert_eq!(l[1].words, vec![word(29950, "Oh "), word(29950, "Hey")]);
        // No line stamp at or before the first word: the text before it starts with it too.
        let l = parse_lrc("[00:10.00]Oh <00:05.00>Hey");
        assert_eq!(l[0].words, vec![word(5000, "Oh "), word(5000, "Hey")]);
    }

    #[test]
    fn parse_lrc_huge_stamps_do_not_overflow() {
        // A word stamp within a second of u64::MAX: adding the early margin or the line stamp
        // must not overflow (a panic in debug builds).
        let l = parse_lrc("[00:01.00]<0:18446744073709550.999>Hey");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].text, "Hey");
        // Stamps whose milliseconds do not fit a u64 are not stamps.
        let l = parse_lrc("[00:01.00]<0:18446744073709552.000>Hey <307445734561826:00.00>you");
        assert_eq!(
            l[0].text,
            "<0:18446744073709552.000>Hey <307445734561826:00.00>you"
        );
        assert!(l[0].words.is_empty());
        assert!(parse_lrc("[307445734561826:00.00]Hey").is_empty());
    }

    #[test]
    fn parse_lrc_word_stamps_before_the_space_keep_it_on_the_word_before() {
        let l = parse_lrc("[00:12.00]<00:12.00>One<00:12.50> more<00:13.10> time");
        assert_eq!(l[0].text, "One more time");
        assert_eq!(
            l[0].words,
            vec![
                word(12000, "One "),
                word(12500, "more "),
                word(13100, "time")
            ]
        );
        assert_eq!(joined(&l[0]), l[0].text);
    }

    #[test]
    fn parse_lrc_without_word_stamps_has_no_words_and_keeps_angle_text() {
        let l = parse_lrc("[00:01.00]a <b> c\n[00:02.00]<00:02.00>");
        assert_eq!(l[0].text, "a <b> c");
        assert!(l[0].words.is_empty());
        // Only stamps, no words: an empty line (a gap), like "[00:02.00]".
        assert_eq!(l[1], line(2000, ""));
    }

    #[test]
    fn a_line_without_words_serializes_without_the_field() {
        let json = serde_json::to_value(line(5, "x")).unwrap();
        assert_eq!(json, serde_json::json!({"timeMs": 5, "text": "x"}));
        let with = parse_lrc("[00:00.10]<00:00.10>x");
        let json = serde_json::to_value(&with[0]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"timeMs": 100, "text": "x", "words": [{"timeMs": 100, "text": "x"}]})
        );
    }

    #[test]
    fn parse_lrc_basic_and_sorted() {
        let l = parse_lrc("[ar:Daft Punk]\n[00:12.34]One more time\n[00:05.00]Intro\n");
        assert_eq!(l, vec![line(5000, "Intro"), line(12340, "One more time")]);
    }

    #[test]
    fn parse_lrc_multiple_stamps_and_ms_precision() {
        let l = parse_lrc("[00:01.5][01:02.345]Hey");
        assert_eq!(l, vec![line(1500, "Hey"), line(62345, "Hey")]);
    }

    #[test]
    fn parse_lrc_keeps_empty_lines_as_spacing_and_skips_garbage() {
        let l = parse_lrc("[00:03.00]\n hello\n[xx:yy]bad");
        assert_eq!(l, vec![line(3000, "")]);
    }
}
