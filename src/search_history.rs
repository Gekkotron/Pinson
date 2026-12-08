//! Recent searches: what the house searched for, newest first (server-only,
//! so every device sees the same list).
//!
//! A query is kept once: searching the same text again (ignoring case and
//! extra spaces) moves it to the top. Only the newest [`KEEP`] are kept.

use anyhow::Context;
use serde::Serialize;

use crate::db::Db;

/// How many searches are kept.
pub const KEEP: usize = 50;

/// The longest query accepted, in characters.
pub const MAX_CHARS: usize = 200;

/// One remembered search: the text as last typed and when (UTC RFC 3339).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentSearch {
    pub query: String,
    pub searched_at: String,
}

/// The text kept for `query`: trimmed, inner runs of whitespace made one space.
pub fn tidy(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How two queries are matched: tidied and lowercase.
fn key(query: &str) -> String {
    tidy(query).to_lowercase()
}

#[derive(Clone)]
pub struct SearchHistory {
    db: Db,
}

impl SearchHistory {
    pub fn new(db: Db) -> SearchHistory {
        SearchHistory { db }
    }

    /// Remembers `query` at the top. A blank query is ignored.
    pub fn record(&self, query: &str) -> anyhow::Result<()> {
        self.record_at(
            query,
            &chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
    }

    pub(crate) fn record_at(&self, query: &str, searched_at: &str) -> anyhow::Result<()> {
        let text = tidy(query);
        if text.is_empty() {
            return Ok(());
        }
        let key = key(&text);
        self.db
            .with(|c| {
                let tx = c.transaction()?;
                // Delete then insert, so the row gets the newest rowid: it sorts first even
                // when two searches share a timestamp.
                tx.execute("DELETE FROM search_history WHERE key = ?1", [&key])?;
                tx.execute(
                    "INSERT INTO search_history (key, query, searched_at) VALUES (?1, ?2, ?3)",
                    [&key, &text, searched_at],
                )?;
                tx.execute(
                    "DELETE FROM search_history WHERE rowid NOT IN (
                         SELECT rowid FROM search_history ORDER BY rowid DESC LIMIT ?1)",
                    [KEEP as i64],
                )?;
                tx.commit()
            })
            .context("saving search")
    }

    /// Every remembered search, newest first.
    pub fn list(&self) -> anyhow::Result<Vec<RecentSearch>> {
        self.db.with(|c| {
            let mut stmt =
                c.prepare("SELECT query, searched_at FROM search_history ORDER BY rowid DESC")?;
            stmt.query_map([], |r| {
                Ok(RecentSearch {
                    query: r.get(0)?,
                    searched_at: r.get(1)?,
                })
            })?
            .collect()
        })
    }

    /// Forgets one search (matched like [`record`](Self::record)); returns whether it was there.
    pub fn remove(&self, query: &str) -> anyhow::Result<bool> {
        let key = key(query);
        self.db
            .with(|c| c.execute("DELETE FROM search_history WHERE key = ?1", [&key]))
            .map(|n| n > 0)
            .context("removing search")
    }

    /// Forgets every search.
    pub fn clear(&self) -> anyhow::Result<()> {
        self.db
            .with(|c| c.execute("DELETE FROM search_history", []).map(|_| ()))
            .context("clearing searches")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SearchHistory {
        SearchHistory::new(Db::in_memory())
    }

    fn queries(s: &SearchHistory) -> Vec<String> {
        s.list().unwrap().into_iter().map(|r| r.query).collect()
    }

    #[test]
    fn starts_empty() {
        assert!(store().list().unwrap().is_empty());
    }

    #[test]
    fn lists_newest_first_with_the_time() {
        let s = store();
        s.record_at("daft punk", "2026-12-08T10:00:00Z").unwrap();
        s.record_at("abba", "2026-12-08T10:00:00Z").unwrap();
        assert_eq!(
            s.list().unwrap(),
            [
                RecentSearch {
                    query: "abba".into(),
                    searched_at: "2026-12-08T10:00:00Z".into()
                },
                RecentSearch {
                    query: "daft punk".into(),
                    searched_at: "2026-12-08T10:00:00Z".into()
                },
            ]
        );
    }

    #[test]
    fn the_same_search_again_moves_to_the_top_with_its_new_spelling() {
        let s = store();
        s.record("daft punk").unwrap();
        s.record("abba").unwrap();
        s.record("  Daft   Punk ").unwrap();
        assert_eq!(queries(&s), ["Daft Punk", "abba"]);
    }

    #[test]
    fn blank_searches_are_ignored() {
        let s = store();
        s.record("   ").unwrap();
        s.record("").unwrap();
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn keeps_only_the_newest() {
        let s = store();
        for i in 0..KEEP + 3 {
            s.record(&format!("q{i}")).unwrap();
        }
        let kept = queries(&s);
        assert_eq!(kept.len(), KEEP);
        assert_eq!(kept[0], format!("q{}", KEEP + 2));
        assert_eq!(kept[KEEP - 1], "q3");
    }

    #[test]
    fn remove_matches_case_and_spaces() {
        let s = store();
        s.record("Daft Punk").unwrap();
        s.record("abba").unwrap();
        assert!(s.remove(" daft  punk").unwrap());
        assert!(!s.remove("daft punk").unwrap());
        assert_eq!(queries(&s), ["abba"]);
    }

    #[test]
    fn clear_forgets_everything() {
        let s = store();
        s.record("a").unwrap();
        s.record("b").unwrap();
        s.clear().unwrap();
        assert!(s.list().unwrap().is_empty());
    }
}
