//! The list of sources as the listener saved it: their order, which are on, and "Prefer
//! word-by-word". Kept as one JSON value in the `settings` table.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{LyricsProvider, LyricsTiming};
use crate::db::Db;

/// Settings key holding a [`SavedSources`] as JSON.
pub const SOURCES_SETTING: &str = "lyrics_sources";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct SavedSources {
    pub prefer_word_by_word: bool,
    pub sources: Vec<SavedSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SavedSource {
    pub id: String,
    pub enabled: bool,
}

/// Body of `PUT /api/lyrics/sources`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcesUpdate {
    pub prefer_word_by_word: bool,
    /// Every source's id, first asked first.
    pub order: Vec<String>,
    /// The ids of the ones that are on.
    pub enabled: Vec<String>,
}

/// Answer of `GET /api/lyrics/sources`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceList {
    pub prefer_word_by_word: bool,
    pub sources: Vec<SourceInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub enabled: bool,
    pub needs_login: bool,
    pub configured: bool,
    /// The best it can give.
    pub timing: LyricsTiming,
}

impl SavedSources {
    /// What is stored; the default list when nothing is, or when it can't be read.
    pub fn load(db: &Db) -> Self {
        let stored = db.setting(SOURCES_SETTING).and_then(|v| {
            v.map(|v| serde_json::from_str(&v).map_err(anyhow::Error::from))
                .transpose()
        });
        stored
            .unwrap_or_else(|e| {
                tracing::warn!("saved lyrics sources ignored: {e:#}");
                None
            })
            .unwrap_or_default()
    }

    pub fn store(&self, db: &Db) -> anyhow::Result<()> {
        db.set_setting(SOURCES_SETTING, &serde_json::to_string(self)?)
    }

    /// The `providers` (in default order) in the saved order, each with its saved switch. One the
    /// saved list doesn't know (added to Pinson since) goes in at its default position, on; a
    /// saved id that is not a provider any more is dropped.
    pub fn merged(
        &self,
        providers: &[Arc<dyn LyricsProvider>],
    ) -> Vec<(Arc<dyn LyricsProvider>, bool)> {
        let mut seen = HashSet::new();
        let mut list: Vec<(Arc<dyn LyricsProvider>, bool)> = self
            .sources
            .iter()
            .filter(|s| seen.insert(s.id.as_str()))
            .filter_map(|s| {
                let p = providers.iter().find(|p| p.id() == s.id)?;
                Some((p.clone(), s.enabled))
            })
            .collect();
        for (i, p) in providers.iter().enumerate() {
            if !seen.contains(p.id()) {
                list.insert(i.min(list.len()), (p.clone(), true));
            }
        }
        list
    }

    /// The sources to ask, in order: on, and set up when they need a login.
    pub fn active(&self, providers: &[Arc<dyn LyricsProvider>]) -> Vec<Arc<dyn LyricsProvider>> {
        self.merged(providers)
            .into_iter()
            .filter(|(p, on)| *on && p.configured())
            .map(|(p, _)| p)
            .collect()
    }

    pub fn list(&self, providers: &[Arc<dyn LyricsProvider>]) -> SourceList {
        SourceList {
            prefer_word_by_word: self.prefer_word_by_word,
            sources: self
                .merged(providers)
                .into_iter()
                .map(|(p, on)| SourceInfo {
                    id: p.id(),
                    name: p.name(),
                    enabled: on && p.configured(),
                    needs_login: p.needs_login(),
                    configured: p.configured(),
                    timing: p.timing(),
                })
                .collect(),
        }
    }

    /// The list `update` asks for. A source that isn't set up shows as off whatever its switch
    /// says, so an update that leaves it out of `enabled` doesn't mean "off": it keeps its switch,
    /// and comes on by itself once set up.
    pub fn updated(&self, update: &SourcesUpdate, providers: &[Arc<dyn LyricsProvider>]) -> Self {
        let now = self.merged(providers);
        let switch = |id: &str| match now.iter().find(|(p, _)| p.id() == id) {
            Some((p, on)) if !p.configured() => *on,
            _ => update.enabled.iter().any(|e| e == id),
        };
        Self {
            prefer_word_by_word: update.prefer_word_by_word,
            sources: update
                .order
                .iter()
                .map(|id| SavedSource {
                    id: id.clone(),
                    enabled: switch(id),
                })
                .collect(),
        }
    }
}

impl SourcesUpdate {
    /// Why this can't be saved: an unknown id, or an order without every source exactly once.
    pub(super) fn check(&self, providers: &[Arc<dyn LyricsProvider>]) -> Result<(), String> {
        let known = |id: &String| providers.iter().any(|p| p.id() == id);
        if let Some(id) = self.order.iter().chain(&self.enabled).find(|id| !known(id)) {
            return Err(format!("unknown lyrics source: {id}"));
        }
        let distinct: HashSet<&String> = self.order.iter().collect();
        if distinct.len() != self.order.len() || distinct.len() != providers.len() {
            return Err("order must list every lyrics source once".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Fake, providers};
    use super::*;
    use crate::lyrics::LyricsTiming::*;

    fn saved(ids: &[(&str, bool)]) -> SavedSources {
        SavedSources {
            prefer_word_by_word: false,
            sources: ids
                .iter()
                .map(|&(id, enabled)| SavedSource {
                    id: id.into(),
                    enabled,
                })
                .collect(),
        }
    }

    fn ids(list: &SourceList) -> Vec<(&str, bool)> {
        list.sources.iter().map(|s| (s.id, s.enabled)).collect()
    }

    #[test]
    fn nothing_saved_is_the_default_order_all_on() {
        let p = providers([Fake::new("a", Word), Fake::new("b", Plain)]);
        let list = SavedSources::load(&Db::in_memory()).list(&p);
        assert!(!list.prefer_word_by_word);
        assert_eq!(ids(&list), [("a", true), ("b", true)]);
    }

    #[test]
    fn sources_added_later_go_in_at_their_default_position() {
        let p = providers(["a", "new1", "new2", "b"].map(|id| Fake::new(id, Line)));
        let list = saved(&[("a", true), ("b", false)]).list(&p);
        assert_eq!(
            ids(&list),
            [("a", true), ("new1", true), ("new2", true), ("b", false)]
        );
        // The listener's own order stays around them.
        let list = saved(&[("b", true), ("a", true)]).list(&p);
        assert_eq!(
            ids(&list).iter().map(|s| s.0).collect::<Vec<_>>(),
            ["b", "new1", "new2", "a"]
        );
    }

    #[test]
    fn a_saved_id_that_is_gone_or_repeated_is_ignored() {
        let p = providers(["a", "b"].map(|id| Fake::new(id, Line)));
        let list = saved(&[("gone", true), ("b", false), ("b", true), ("a", true)]).list(&p);
        assert_eq!(ids(&list), [("b", false), ("a", true)]);
    }

    #[test]
    fn a_source_without_its_login_is_off_until_it_is_set_up() {
        let login = Fake::new("login", Word).needs_login();
        let p = providers([login.clone(), Fake::new("a", Line)]);
        let list = SavedSources::default().list(&p);
        assert_eq!(ids(&list), [("login", false), ("a", true)]);
        assert!(list.sources[0].needs_login && !list.sources[0].configured);
        assert_eq!(SavedSources::default().active(&p).len(), 1);

        // Saving the list as shown (login off) doesn't switch it off for good.
        let update = SourcesUpdate {
            prefer_word_by_word: true,
            order: vec!["a".into(), "login".into()],
            enabled: vec!["a".into()],
        };
        let after = SavedSources::default().updated(&update, &p);
        login.log_in();
        assert_eq!(ids(&after.list(&p)), [("a", true), ("login", true)]);
        // Once set up, its switch is the listener's.
        let after = after.updated(&update, &p);
        assert_eq!(ids(&after.list(&p)), [("a", true), ("login", false)]);
    }

    #[test]
    fn an_unreadable_saved_list_is_the_default() {
        let db = Db::in_memory();
        db.set_setting(SOURCES_SETTING, "not json").unwrap();
        assert_eq!(SavedSources::load(&db), SavedSources::default());
    }
}
