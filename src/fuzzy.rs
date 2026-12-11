//! Typo-tolerant text matching for searching the songs Pinson already knows
//! (the play history).
//!
//! A query matches when its text appears as-is, or when every word of it
//! starts some word of the fields with a few typos allowed. Case and Latin
//! accents never count ("beyonce" finds "Beyoncé"). A typo is one inserted,
//! deleted, replaced or swapped-adjacent character. Short words must match
//! exactly, so "ab" never matches everything.

/// A prepared search query.
#[derive(Debug, Clone)]
pub struct Matcher {
    /// The whole query, folded, whitespace collapsed.
    phrase: String,
    /// The query's words, folded.
    tokens: Vec<Token>,
    /// What every matching text contains (see [`Matcher::clues`]).
    clues: Vec<Clue>,
}

#[derive(Debug, Clone)]
struct Token {
    text: String,
    chars: Vec<char>,
    /// Typos allowed.
    budget: usize,
}

impl Matcher {
    /// `None` for a blank query (it would match everything).
    pub fn new(query: &str) -> Option<Matcher> {
        let folded = fold(query);
        let words: Vec<&str> = folded.split_whitespace().collect();
        if words.is_empty() {
            return None;
        }
        let tokens: Vec<Token> = words
            .iter()
            .map(|w| Token {
                text: (*w).to_owned(),
                chars: w.chars().collect(),
                budget: typo_budget(w),
            })
            .collect();
        Some(Matcher {
            phrase: words.join(" "),
            clues: clues(&tokens),
            tokens,
        })
    }

    /// Whether the query matches the text of `fields` taken together.
    pub fn matches(&self, fields: &[&str]) -> bool {
        self.matches_folded(&fold(&fields.join(" ")))
    }

    /// [`Matcher::matches`] on text already passed through [`fold`] (the fields joined by a
    /// space, as the song catalog's `search_key` stores them).
    pub fn matches_folded(&self, folded: &str) -> bool {
        // Cheap tests first: most texts fail a clue, and a text that fails one can't match.
        if !self.clues.iter().all(|c| c.holds(folded)) {
            return false;
        }
        let single_spaced = folded
            .split(' ')
            .all(|w| !w.is_empty() && !w.contains(char::is_whitespace));
        let has_phrase = if single_spaced {
            folded.contains(&self.phrase)
        } else {
            folded
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(&self.phrase)
        };
        if has_phrase {
            return true;
        }
        let (mut chars, mut used) = (Vec::new(), Vec::new());
        self.tokens.iter().all(|token| {
            folded.split_whitespace().any(|word| {
                if word.contains(&token.text) {
                    return true;
                }
                if token.budget == 0 {
                    return false;
                }
                // "(feat." is still the word "feat."
                let trimmed = word.trim_start_matches(|c: char| !c.is_alphanumeric());
                chars.clear();
                chars.extend(trimmed.chars());
                // A typo takes away at most one of the token's letters, so the others are
                // in the word, each letter of the word standing for one of them.
                if shared_letters(&token.chars, &chars, &mut used) + token.budget
                    < token.chars.len()
                {
                    return false;
                }
                prefix_distance(&token.chars, &chars) <= token.budget
            })
        })
    }

    /// Tests that rule texts out, for every query word: every text the query matches passes
    /// them all. A word with no typo allowed must appear as-is. Otherwise it matches a word
    /// start within its typo budget, and one typo takes away at most one of its letters (a
    /// swap keeps both) and breaks at most three of its letter pairs (a swap breaks the pair
    /// before, the swapped pair and the pair after), so the other letters and pairs appear.
    pub fn clues(&self) -> &[Clue] {
        &self.clues
    }
}

/// A test every text the query matches passes: at least `at_least` of the query word's
/// `pieces` appear in the folded text, each at its own place (a piece the word has twice
/// counts twice only if the text has it twice).
#[derive(Debug, Clone, PartialEq)]
pub struct Clue {
    /// Each distinct piece and how many times the query word has it.
    pub pieces: Vec<(String, usize)>,
    pub at_least: usize,
}

impl Clue {
    fn new(pieces: Vec<String>, at_least: usize) -> Clue {
        let mut counted: Vec<(String, usize)> = Vec::new();
        for piece in pieces {
            match counted.iter_mut().find(|(p, _)| *p == piece) {
                Some((_, n)) => *n += 1,
                None => counted.push((piece, 1)),
            }
        }
        Clue {
            pieces: counted,
            at_least,
        }
    }

    /// Whether `folded` passes; stops as soon as the answer is known.
    pub fn holds(&self, folded: &str) -> bool {
        let mut left: usize = self.pieces.iter().map(|(_, n)| n).sum();
        let mut found = 0;
        for (piece, wanted) in &self.pieces {
            if found + left < self.at_least {
                return false;
            }
            found += occurrences(folded, piece, *wanted);
            left -= wanted;
            if found >= self.at_least {
                return true;
            }
        }
        found >= self.at_least
    }
}

/// How many times `piece` starts in `text`, overlaps included, counting up to `max`.
fn occurrences(text: &str, piece: &str, max: usize) -> usize {
    let mut count = 0;
    let mut from = 0;
    while count < max {
        let Some(at) = text[from..].find(piece) else {
            break;
        };
        count += 1;
        // Step one character, so "zzz" holds "zz" twice.
        from += at + text[from + at..].chars().next().map_or(1, char::len_utf8);
    }
    count
}

fn clues(tokens: &[Token]) -> Vec<Clue> {
    let mut clues = Vec::new();
    for token in tokens {
        if token.budget == 0 {
            clues.push(Clue::new(vec![token.text.clone()], 1));
            continue;
        }
        let pairs: Vec<String> = token.chars.windows(2).map(|w| w.iter().collect()).collect();
        let letters: Vec<String> = token.chars.iter().map(char::to_string).collect();
        for (pieces, breaks) in [(pairs, 3), (letters, 1)] {
            let at_least = pieces.len().saturating_sub(breaks * token.budget);
            if at_least > 0 {
                clues.push(Clue::new(pieces, at_least));
            }
        }
    }
    clues
}

/// Typos allowed in a query word, by how many letters and digits it has.
pub(crate) fn typo_budget(word: &str) -> usize {
    match word.chars().filter(|c| c.is_alphanumeric()).count() {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    }
}

/// Lowercases and strips the accents of Latin letters.
pub(crate) fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
            'æ' => out.push_str("ae"),
            'ç' | 'ć' | 'č' => out.push('c'),
            'ď' | 'đ' => out.push('d'),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => out.push('e'),
            'ğ' => out.push('g'),
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => out.push('i'),
            'ł' | 'ľ' => out.push('l'),
            'ñ' | 'ń' | 'ň' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => out.push('o'),
            'œ' => out.push_str("oe"),
            'ř' => out.push('r'),
            'ś' | 'š' | 'ş' => out.push('s'),
            'ß' => out.push_str("ss"),
            'ť' | 'ţ' => out.push('t'),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'ź' | 'ż' | 'ž' => out.push('z'),
            '’' | '‘' => out.push('\''),
            _ => out.push(c),
        }
    }
    out
}

/// How many of `token`'s letters `word` has, each letter of `word` counted once
/// (`used` is scratch space).
fn shared_letters(token: &[char], word: &[char], used: &mut Vec<bool>) -> usize {
    used.clear();
    used.resize(word.len(), false);
    token
        .iter()
        .filter(|c| {
            let free = word
                .iter()
                .zip(used.iter_mut())
                .find(|(w, u)| *w == *c && !**u);
            free.map(|(_, u)| *u = true).is_some()
        })
        .count()
}

/// The fewest typos that turn `token` into some prefix of `word` (an
/// optimal-string-alignment distance, so a swap of neighbours is one typo).
fn prefix_distance(token: &[char], word: &[char]) -> usize {
    let (n, m) = (token.len(), word.len());
    // d[i * w + j]: typos between token[..i] and word[..j].
    let w = m + 1;
    let mut d = vec![0usize; (n + 1) * w];
    for i in 0..=n {
        d[i * w] = i;
    }
    for (j, cell) in d[..w].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(token[i - 1] != word[j - 1]);
            let mut best = (d[(i - 1) * w + j] + 1)
                .min(d[i * w + j - 1] + 1)
                .min(d[(i - 1) * w + j - 1] + cost);
            if i > 1 && j > 1 && token[i - 1] == word[j - 2] && token[i - 2] == word[j - 1] {
                best = best.min(d[(i - 2) * w + j - 2] + 1);
            }
            d[i * w + j] = best;
        }
    }
    d[n * w..].iter().copied().min().unwrap_or(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(query: &str, title: &str, artists: &str) -> bool {
        Matcher::new(query).unwrap().matches(&[title, artists])
    }

    #[test]
    fn blank_query_is_none() {
        assert!(Matcher::new("").is_none());
        assert!(Matcher::new("   \t").is_none());
    }

    #[test]
    fn exact_substring_still_matches() {
        assert!(m("night", "Midnight City", "M83"));
        assert!(m("m83", "Midnight City", "M83"));
        assert!(m("city m8", "Midnight City", "M83"));
    }

    #[test]
    fn ignores_case_and_accents() {
        assert!(m("BEYONCE", "Halo", "Beyoncé"));
        assert!(m("beyoncé", "Halo", "Beyonce"));
        assert!(m("coeur", "Mon cœur", "Artist"));
        assert!(m("dont", "Don’t Stop Me Now", "Queen"));
    }

    #[test]
    fn words_in_any_order_across_title_and_artists() {
        assert!(m("punk lucky", "Get Lucky", "Daft Punk"));
        assert!(!m("punk nightcall", "Get Lucky", "Daft Punk"));
    }

    #[test]
    fn tolerates_typos() {
        assert!(m("dfat punk", "Get Lucky", "Daft Punk")); // swap
        assert!(m("daf punk", "Get Lucky", "Daft Punk")); // prefix: "daf"
        assert!(m("lucy", "Get Lucky", "Daft Punk")); // prefix of "lucky"
        assert!(m("luckky", "Get Lucky", "Daft Punk")); // extra letter
        assert!(m("kavinksy", "Nightcall", "Kavinsky")); // swap
        assert!(m("stromae", "Alors on danse", "Stromae"));
        assert!(m("stromea", "Alors on danse", "Stromae"));
        assert!(m("rihana", "Umbrella", "Rihanna")); // missing letter
        assert!(m("bohemain rapsody", "Bohemian Rhapsody", "Queen")); // two errors, long word
        assert!(m("feat", "Song (feat. Someone)", "Artist"));
    }

    #[test]
    fn short_words_and_unrelated_words_do_not_match() {
        assert!(!m("ab", "Get Lucky", "Daft Punk"));
        assert!(!m("dog", "Get Lucky", "Daft Punk")); // 3 letters: exact only
        assert!(!m("metallica", "Get Lucky", "Daft Punk"));
        assert!(!m("zzzz", "Midnight City", "M83"));
    }

    #[test]
    fn punctuation_in_the_query_matches_literally() {
        assert!(m("100%", "100% Pure", "Artist"));
        assert!(!m("100%", "100 Pure", "Artist"));
        assert!(!m("a_b", "axb", "Artist"));
    }

    fn clues_hold(matcher: &Matcher, folded: &str) -> bool {
        matcher.clues().iter().all(|c| c.holds(folded))
    }

    #[test]
    fn clue_counts_a_repeated_piece_only_as_often_as_the_text_has_it() {
        let clue = Clue::new(vec!["z".into(); 4], 3);
        assert_eq!(clue.pieces, [("z".to_owned(), 4)]);
        assert!(!clue.holds("jazz"));
        assert!(clue.holds("jazz pizza"));
        let pairs = Clue::new(vec!["zz".into(); 3], 2);
        assert!(!pairs.holds("jazz"));
        assert!(pairs.holds("zzz"));
        assert_eq!(occurrences("éé é", "é", 9), 3);
    }

    #[test]
    fn clues_keep_every_text_the_matcher_accepts() {
        let cases = [
            ("dfat pnuk", "Get Lucky", "Daft Punk"),
            ("bohemain rapsody", "Bohemian Rhapsody", "Queen"),
            ("kavinksy", "Nightcall", "Kavinsky"),
            ("beyonce", "Halo", "Beyoncé"),
            ("city m8", "Midnight City", "M83"),
            ("100%", "100% Pure", "Artist"),
            ("feat", "Song (feat. Someone)", "Artist"),
            ("rihana", "Umbrella", "Rihanna"),
            ("aaaa", "Baaab", "Artist"),
        ];
        for (query, title, artists) in cases {
            let matcher = Matcher::new(query).unwrap();
            assert!(matcher.matches(&[title, artists]), "{query}");
            assert!(
                clues_hold(&matcher, &fold(&format!("{title} {artists}"))),
                "{query}"
            );
        }
    }

    #[test]
    fn clues_reject_texts_far_from_the_query() {
        let text = fold("Get Lucky Daft Punk");
        for query in [
            "metallica",
            "zzz",
            "xq",
            "nightcall",
            "daft metallica",
            "zzzz",
            "qxwv",
        ] {
            assert!(!clues_hold(&Matcher::new(query).unwrap(), &text), "{query}");
        }
    }

    /// Random words with up to their typo budget of random edits: whenever the matcher still
    /// accepts the text, the clues must too, or the SQL pre-filter would lose a match.
    #[test]
    fn clues_never_drop_a_typo_match() {
        let mut seed: u64 = 42;
        let mut next = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let letters: Vec<char> = "abcdeilnorstu".chars().collect();
        let mut checked = 0;
        for _ in 0..20_000 {
            let word: Vec<char> = (0..3 + next(9))
                .map(|_| letters[next(letters.len())])
                .collect();
            let mut typed = word.clone();
            for _ in 0..typo_budget(&word.iter().collect::<String>()) {
                let at = next(typed.len());
                match next(4) {
                    0 => typed[at] = letters[next(letters.len())],
                    1 => typed.insert(at, letters[next(letters.len())]),
                    2 if typed.len() > 1 => {
                        typed.remove(at);
                    }
                    _ if at + 1 < typed.len() => typed.swap(at, at + 1),
                    _ => {}
                }
            }
            // Sometimes type only the start of the word.
            if next(3) == 0 && typed.len() > 4 {
                typed.truncate(typed.len() - 1 - next(typed.len() - 4));
            }
            let query: String = typed.iter().collect();
            let title = format!("x{} {}", word.iter().collect::<String>(), "yy");
            let Some(matcher) = Matcher::new(&query) else {
                continue;
            };
            if matcher.matches(&[&title, "zz"]) {
                checked += 1;
                assert!(
                    clues_hold(&matcher, &fold(&format!("{title} zz"))),
                    "{query} ~ {title}"
                );
            }
            let title = format!("{} yy", word.iter().collect::<String>());
            if matcher.matches(&[&title, "zz"]) {
                checked += 1;
                assert!(
                    clues_hold(&matcher, &fold(&format!("{title} zz"))),
                    "{query} ~ {title}"
                );
            }
        }
        assert!(checked > 10_000, "{checked}");
    }

    #[test]
    fn matches_folded_agrees_with_matches() {
        for (query, title, artists) in [
            ("BEYONCE", "Halo", "Beyoncé"),
            ("city m83", "Midnight  City", "M83"),
            ("dfat", "Get Lucky", "Daft Punk"),
            ("zzzz", "Get Lucky", "Daft Punk"),
        ] {
            let matcher = Matcher::new(query).unwrap();
            assert_eq!(
                matcher.matches_folded(&fold(&format!("{title} {artists}"))),
                matcher.matches(&[title, artists]),
                "{query}"
            );
        }
    }

    #[test]
    fn prefix_distance_counts_typos() {
        let c = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(prefix_distance(&c("daft"), &c("daft")), 0);
        assert_eq!(prefix_distance(&c("daf"), &c("daft")), 0);
        assert_eq!(prefix_distance(&c("dfat"), &c("daft")), 1);
        assert_eq!(prefix_distance(&c("dabt"), &c("daft")), 1);
        assert_eq!(prefix_distance(&c("dafts"), &c("daft")), 1);
        assert_eq!(prefix_distance(&c("abc"), &c("")), 3);
    }
}
