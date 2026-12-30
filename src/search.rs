//! YouTube Music search through `ytmapi-rs`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;
use ytmapi_rs::YtMusic;
use ytmapi_rs::auth::noauth::NoAuthToken;
use ytmapi_rs::auth::{AuthToken, BrowserToken};
use ytmapi_rs::common::{SearchSuggestion, SuggestionType, TextRun, Thumbnail, YoutubeID};
use ytmapi_rs::parse::SearchResultSong;
use ytmapi_rs::query::search::SongsFilter;
use ytmapi_rs::query::{GetSearchSuggestionsQuery, Query, SearchQuery};

use crate::artwork::upscale;
use crate::song::{Song, parse_duration};

/// Most results returned by one search.
pub const MAX_RESULTS: usize = 20;

/// Most suggestions returned for one query.
pub const MAX_SUGGESTIONS: usize = 5;

const YTM_URL: &str = "https://music.youtube.com";
/// The user agent `ytmapi-rs` sends with every API call.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:88.0) Gecko/20100101 Firefox/88.0";

/// The `VISITOR_DATA` value from the page's `ytcfg.set({...})`.
fn visitor_id_from_page(page: &str) -> Option<String> {
    let (_, rest) = page.split_once(r#""VISITOR_DATA":""#)?;
    let (id, _) = rest.split_once('"')?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// An anonymous session.
///
/// `ytmapi-rs` 0.3.3 can no longer fetch the visitor id itself: YouTube
/// answers its `X-Origin` header with 400 (an HTTP/2 reset, "error sending
/// request"), and from the EU it redirects to a cookie-consent page. Fetch
/// the page without that header, with the consent cookie, over HTTP/1.1, and
/// hand the token to `ytmapi-rs`.
async fn anonymous_session() -> anyhow::Result<YtMusic<NoAuthToken>> {
    // HTTP/1.1: over HTTP/2 the `h2` crate rejects YouTube's page response
    // for a browser user agent ("unspecific protocol error").
    let http = reqwest::Client::builder()
        .http1_only()
        .build()
        .context("building the HTTP client")?;
    let response = http
        .get(YTM_URL)
        .header("User-Agent", USER_AGENT)
        // Skips the EU cookie-consent redirect, as ytmusicapi does.
        .header("Cookie", "SOCS=CAI")
        .send()
        .await
        .context("fetching music.youtube.com")?;
    let url = response.url();
    if url.path().starts_with("/sorry") {
        bail!("YouTube is rate-limiting this address (google.com/sorry); try again later");
    }
    if url.host_str() == Some("consent.youtube.com") {
        bail!("YouTube asked for cookie consent; use --ytm-cookie-file");
    }
    let status = response.status();
    let page = response.text().await.context("reading music.youtube.com")?;
    let Some(visitor_id) = visitor_id_from_page(&page) else {
        bail!("music.youtube.com answered {status} without a visitor id");
    };
    let token: NoAuthToken = serde_json::from_value(serde_json::json!({
        "create_time": chrono::Utc::now().to_rfc3339(),
        "visitor_id": visitor_id,
    }))
    .context("building the YouTube Music session")?;
    Ok(YtMusic::from_auth_token(token))
}

/// One piece of a suggestion; `bold` marks the part YouTube Music shows in bold (in practice, the text the user typed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SuggestionRun {
    pub text: String,
    pub bold: bool,
}

/// An autocomplete suggestion. `text` is the runs joined, as YouTube Music
/// sent it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub text: String,
    pub runs: Vec<SuggestionRun>,
}

/// Predictions only, in YouTube Music's order: drops history items, blank
/// ones and repeats, and keeps at most [`MAX_SUGGESTIONS`].
pub fn to_suggestions(found: &[SearchSuggestion]) -> Vec<Suggestion> {
    pick_suggestions(found.iter().map(|item| {
        let history = matches!(item.suggestion_type, SuggestionType::History);
        let runs = item
            .runs
            .iter()
            .map(|run| match run {
                TextRun::Bold(text) => SuggestionRun {
                    text: text.clone(),
                    bold: true,
                },
                TextRun::Normal(text) => SuggestionRun {
                    text: text.clone(),
                    bold: false,
                },
            })
            .collect();
        (history, runs)
    }))
}

/// [`to_suggestions`]'s rules, for `(is history, runs)` items.
fn pick_suggestions(
    items: impl IntoIterator<Item = (bool, Vec<SuggestionRun>)>,
) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = Vec::new();
    for (history, runs) in items {
        if out.len() >= MAX_SUGGESTIONS {
            break;
        }
        if history {
            continue;
        }
        let text: String = runs.iter().map(|r| r.text.as_str()).collect();
        if text.trim().is_empty() || out.iter().any(|s| s.text == text) {
            continue;
        }
        out.push(Suggestion { text, runs });
    }
    out
}

/// Reads suggestions from a raw response in either of YouTube Music's
/// layouts: `searchSuggestionsSectionRenderer` sections (the one `ytmapi-rs`
/// 0.3.3 reads), or the `musicShelfRenderer` inside a `sectionListRenderer`
/// that some visitors get since December 2026. Song and artist cards next to
/// the suggestions are skipped. `None` when the page has neither layout, so
/// the next layout change still fails loudly.
pub(crate) fn suggestions_from_page(page: &Value) -> Option<Vec<Suggestion>> {
    let sections = page.get("contents")?.as_array()?;
    let old = sections.iter().filter_map(|s| {
        s.pointer("/searchSuggestionsSectionRenderer/contents")?
            .as_array()
    });
    let new = sections
        .iter()
        .filter_map(|s| s.pointer("/sectionListRenderer/contents")?.as_array())
        .flatten()
        .filter_map(|s| s.pointer("/musicShelfRenderer/contents")?.as_array());
    let lists: Vec<&Vec<Value>> = old.chain(new).collect();
    if lists.is_empty() {
        return None;
    }
    let items = lists.into_iter().flatten().filter_map(|item| {
        let (history, renderer) = match item.get("searchSuggestionRenderer") {
            Some(r) => (false, r),
            None => (true, item.get("historySuggestionRenderer")?),
        };
        let runs = renderer
            .pointer("/suggestion/runs")?
            .as_array()?
            .iter()
            .filter_map(|run| {
                Some(SuggestionRun {
                    text: run.get("text")?.as_str()?.to_owned(),
                    bold: run.get("bold").and_then(Value::as_bool).unwrap_or(false),
                })
            })
            .collect();
        Some((history, runs))
    });
    Some(pick_suggestions(items))
}

#[async_trait]
pub trait Searcher: Send + Sync + 'static {
    async fn search(&self, query: &str) -> anyhow::Result<Vec<Song>>;
    async fn suggestions(&self, query: &str) -> anyhow::Result<Vec<Suggestion>>;
}

/// How long one YouTube Music session is used before a new one is made.
/// YouTube stops answering an anonymous session after a few days (T-829);
/// [`SessionSlot::run`] also replaces one it rejects sooner.
pub const SESSION_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// Searches YouTube Music. Connects on first use and retries after a failed
/// connect, so the server starts even when YouTube is unreachable.
pub struct YtmSearcher {
    cookie_file: Option<PathBuf>,
    sessions: SessionSlot<Client>,
}

#[derive(Clone)]
pub(crate) enum Client {
    Anonymous(YtMusic<NoAuthToken>),
    Browser(YtMusic<BrowserToken>),
}

impl YtmSearcher {
    /// Connects now, without auth.
    pub async fn new() -> anyhow::Result<Self> {
        let searcher = Self::lazy(None);
        searcher.sessions.get(|| searcher.connect()).await?;
        Ok(searcher)
    }

    /// Connects on the first search; with `cookie_file`, uses a browser
    /// cookie (for accounts where anonymous search doesn't work).
    pub fn lazy(cookie_file: Option<PathBuf>) -> Self {
        Self {
            cookie_file,
            sessions: SessionSlot::new(SESSION_MAX_AGE),
        }
    }

    async fn connect(&self) -> anyhow::Result<Client> {
        Ok(match &self.cookie_file {
            None => Client::Anonymous(anonymous_session().await?),
            Some(path) => Client::Browser(
                YtMusic::from_cookie_file(path)
                    .await
                    .with_context(|| format!("reading YouTube Music cookie {}", path.display()))?,
            ),
        })
    }

    /// Runs `call` on the current session; see [`SessionSlot::run`].
    pub(crate) async fn with_client<T, F, Fut>(&self, call: F) -> anyhow::Result<T>
    where
        F: Fn(Client) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        self.sessions.run(|| self.connect(), call).await
    }
}

#[async_trait]
impl Searcher for YtmSearcher {
    async fn search(&self, query: &str) -> anyhow::Result<Vec<Song>> {
        self.with_client(|client| async move {
            match client {
                Client::Anonymous(yt) => search_songs(&yt, query).await,
                Client::Browser(yt) => search_songs(&yt, query).await,
            }
        })
        .await
    }

    async fn suggestions(&self, query: &str) -> anyhow::Result<Vec<Suggestion>> {
        self.with_client(|client| async move {
            match client {
                Client::Anonymous(yt) => suggestions_for(&yt, query).await,
                Client::Browser(yt) => suggestions_for(&yt, query).await,
            }
        })
        .await
    }
}

/// One cached session; `id` tells sessions apart, so calls that fail together
/// on one session replace it only once.
struct Session<C> {
    client: C,
    made: Instant,
    id: u64,
}

/// The session every YouTube Music call shares, made on first use and
/// replaced when it gets older than `max_age` or YouTube rejects it.
pub(crate) struct SessionSlot<C> {
    max_age: Duration,
    state: Mutex<(Option<Session<C>>, u64)>,
}

impl<C: Clone> SessionSlot<C> {
    pub(crate) fn new(max_age: Duration) -> Self {
        Self {
            max_age,
            state: Mutex::new((None, 0)),
        }
    }

    /// The current session and its id, made with `make` when there is none
    /// or it is too old. A failed `make` leaves the slot empty, to try again
    /// on the next call.
    async fn get<M, MF>(&self, make: M) -> anyhow::Result<(C, u64)>
    where
        M: FnOnce() -> MF,
        MF: Future<Output = anyhow::Result<C>>,
    {
        let mut state = self.state.lock().await;
        if let Some(s) = &state.0
            && s.made.elapsed() < self.max_age
        {
            return Ok((s.client.clone(), s.id));
        }
        let client = make().await?;
        state.1 += 1;
        let id = state.1;
        state.0 = Some(Session {
            client: client.clone(),
            made: Instant::now(),
            id,
        });
        Ok((client, id))
    }

    /// Drops session `id`, unless another call already replaced it.
    async fn forget(&self, id: u64) {
        let mut state = self.state.lock().await;
        if state.0.as_ref().is_some_and(|s| s.id == id) {
            state.0 = None;
        }
    }

    /// Runs `call` on the session. When YouTube rejects the session
    /// ([`is_session_rejected`]), makes a new one and runs `call` once more.
    pub(crate) async fn run<T, M, MF, F, Fut>(&self, make: M, call: F) -> anyhow::Result<T>
    where
        M: Fn() -> MF,
        MF: Future<Output = anyhow::Result<C>>,
        F: Fn(C) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let (client, id) = self.get(&make).await?;
        match call(client).await {
            Err(e) if is_session_rejected(&e) => {
                tracing::warn!("YouTube Music rejected the session, retrying on a new one: {e:#}");
                self.forget(id).await;
                let (client, _) = self.get(&make).await?;
                call(client).await
            }
            other => other,
        }
    }
}

/// Whether `e` says YouTube refused the session rather than the query: an
/// answer that isn't JSON at all (an HTML page; `ytmapi-rs` reports "Response
/// is invalid json", `serde_json` "expected value at line 1 column 1"), or
/// HTTP 400, 401 or 403. A page that is JSON but laid out differently, or a
/// missing album, is the query's problem and is not retried.
pub(crate) fn is_session_rejected(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        if let Some(json) = cause.downcast_ref::<serde_json::Error>() {
            return json.is_syntax() && json.line() == 1 && json.column() == 1;
        }
        let text = cause.to_string();
        text.starts_with("Response is invalid json")
            || ["400", "401", "403"]
                .iter()
                .any(|code| text.starts_with(&format!("Http error code {code} ")))
    })
}

/// Autocomplete for `query`. `ytmapi-rs` 0.3.3 knows only one layout of the
/// answer, and YouTube Music sends some visitors another, so every query of
/// such a session failed (T-588). When `ytmapi-rs` rejects the page, read it
/// with [`suggestions_from_page`].
async fn suggestions_for<A: AuthToken>(
    yt: &YtMusic<A>,
    query: &str,
) -> anyhow::Result<Vec<Suggestion>> {
    let query = GetSearchSuggestionsQuery::new(query);
    let json = yt.raw_json_query(query.clone()).await?;
    match ytmapi_rs::process_json::<_, A>(json.clone(), query) {
        Ok(found) => Ok(to_suggestions(&found)),
        Err(e) => {
            let page: Value = parse_page(&json);
            let Some(found) = suggestions_from_page(&page) else {
                return Err(e.into());
            };
            tracing::debug!("ytmapi-rs rejected a suggestions page, read it leniently: {e}");
            Ok(found)
        }
    }
}

/// One page of song results. `ytmapi-rs` fails the whole page when one item
/// doesn't match its layout (0.3.3: an album name that isn't a link), so
/// when it does, read the page leniently and skip only the unreadable items.
async fn search_songs<A: AuthToken>(yt: &YtMusic<A>, query: &str) -> anyhow::Result<Vec<Song>> {
    let query = SearchQuery::new_filtered(query, SongsFilter);
    let json = yt.raw_json_query(query.clone()).await?;
    let songs = match ytmapi_rs::process_json::<_, A>(json.clone(), query) {
        Ok(results) => results.iter().map(song_from_result).collect(),
        Err(e) => {
            let page: Value = parse_page(&json);
            if is_no_results_page(&page) {
                return Ok(Vec::new());
            }
            let songs = songs_from_search_page(&page);
            if songs.is_empty() {
                return Err(e.into());
            }
            tracing::debug!("ytmapi-rs rejected a search page, read it leniently: {e}");
            songs
        }
    };
    Ok(songs.into_iter().take(MAX_RESULTS).collect())
}

const SEARCH_SECTIONS: &str =
    "/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents";

/// True for the page YouTube Music sends when a search finds nothing (a query
/// such as `!!!`): a "No results" message and no result shelf. `ytmapi-rs`
/// 0.3.3 calls that page a parse error; it is an empty result. A page with
/// neither a shelf nor that message is not matched, so a layout change still
/// fails loudly.
pub(crate) fn is_no_results_page(page: &Value) -> bool {
    let Some(sections) = page.pointer(SEARCH_SECTIONS).and_then(Value::as_array) else {
        return false;
    };
    let has_shelf = sections
        .iter()
        .any(|s| s.get("musicShelfRenderer").is_some());
    let says_no_results = sections
        .iter()
        .filter_map(|s| s.pointer("/itemSectionRenderer/contents")?.as_array())
        .flatten()
        .any(|item| item.pointer("/messageRenderer/text").is_some());
    !has_shelf && says_no_results
}

/// `json` read as a page, or `null` when it isn't JSON. That case is logged
/// with the answer's first 300 characters: `ytmapi-rs` reports it only as
/// "Response is invalid json" and drops the answer (T-829).
fn parse_page(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|_| {
        tracing::warn!("YouTube Music answered with a page that isn't JSON: {json:.300}");
        Value::Null
    })
}

/// Runs a search query the way `ytmapi-rs` does, except that a "No results"
/// page (see [`is_no_results_page`]) is an empty list instead of an error.
pub(crate) async fn search_or_empty<A, Q>(yt: &YtMusic<A>, query: Q) -> anyhow::Result<Q::Output>
where
    A: AuthToken,
    Q: Query<A>,
    Q::Output: Default,
{
    let json = yt.raw_json_query::<Q>(&query).await?;
    match ytmapi_rs::process_json::<Q, A>(json.clone(), &query) {
        Ok(found) => Ok(found),
        Err(e) => {
            let page: Value = parse_page(&json);
            if is_no_results_page(&page) {
                Ok(Q::Output::default())
            } else {
                Err(e.into())
            }
        }
    }
}

/// The songs of a filtered search page, skipping items without a title or
/// video id. Reads only what [`Song`] needs, so it survives layout changes
/// that trip `ytmapi-rs`.
pub fn songs_from_search_page(page: &Value) -> Vec<Song> {
    let sections = page.pointer(SEARCH_SECTIONS).and_then(Value::as_array);
    sections
        .into_iter()
        .flatten()
        .filter_map(|section| section.pointer("/musicShelfRenderer/contents")?.as_array())
        .flatten()
        .filter_map(|item| song_from_shelf_item(item.get("musicResponsiveListItemRenderer")?))
        .collect()
}

fn song_from_shelf_item(item: &Value) -> Option<Song> {
    let column_runs = |i: usize| {
        item.pointer(&format!(
            "/flexColumns/{i}/musicResponsiveListItemFlexColumnRenderer/text/runs"
        ))
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r.get("text")?.as_str())
                .collect::<String>()
        })
    };
    let title = column_runs(0).filter(|t| !t.is_empty())?;
    let video_id = item.pointer("/playlistItemData/videoId")?.as_str()?;
    // "artist • album • duration" or "artist • duration".
    let byline = column_runs(1).unwrap_or_default();
    let parts: Vec<&str> = byline.split(" • ").collect();
    let artist = parts.first().copied().unwrap_or_default();
    let duration = if parts.len() >= 2 {
        parts[parts.len() - 1]
    } else {
        ""
    };
    let album = (parts.len() >= 3).then(|| parts[1]);
    let thumbnails: Vec<Thumbnail> = item
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(|t| serde_json::from_value(t.clone()).ok())
        .unwrap_or_default();
    Some(map_fields(
        &title,
        artist,
        album,
        duration,
        video_id,
        &thumbnails,
    ))
}

pub fn song_from_result(r: &SearchResultSong) -> Song {
    map_fields(
        &r.title,
        &r.artist,
        r.album.as_ref().map(|a| a.name.as_str()),
        &r.duration,
        r.video_id.get_raw(),
        &r.thumbnails,
    )
}

pub(crate) fn map_fields(
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: &str,
    video_id: &str,
    thumbnails: &[Thumbnail],
) -> Song {
    Song {
        video_id: video_id.to_owned(),
        title: title.to_owned(),
        artists: artist.to_owned(),
        album: album.map(str::to_owned),
        duration_secs: parse_duration(duration),
        artwork_url: thumbnails
            .iter()
            .max_by_key(|t| t.width * t.height)
            .map(|t| upscale(&t.url)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// What YouTube's rejection looks like once `ytmapi-rs` has read it.
    fn not_json() -> anyhow::Error {
        let query = SearchQuery::new_filtered("daft punk", SongsFilter);
        ytmapi_rs::process_json::<_, NoAuthToken>("<html>sorry</html>".into(), query)
            .unwrap_err()
            .into()
    }

    #[test]
    fn a_page_that_is_not_json_rejects_the_session() {
        assert!(is_session_rejected(&not_json()));
        let serde = serde_json::from_str::<Value>("<html>").unwrap_err();
        assert!(is_session_rejected(
            &anyhow::Error::from(serde).context("moods")
        ));
        assert!(is_session_rejected(&anyhow::anyhow!(
            "Http error code 403 recieved in response. Message: <denied>."
        )));
    }

    #[test]
    fn query_problems_do_not_reject_the_session() {
        let truncated = serde_json::from_str::<Value>(r#"{"a": "#).unwrap_err();
        assert!(!is_session_rejected(&truncated.into()));
        assert!(!is_session_rejected(&anyhow::anyhow!(
            "Http error code 404 recieved in response. Message: <gone>."
        )));
        assert!(!is_session_rejected(&anyhow::anyhow!("key not found")));
    }

    /// A slot whose sessions are numbered 1, 2, 3… in the order they are made.
    fn numbered() -> (SessionSlot<u32>, AtomicU32) {
        (SessionSlot::new(SESSION_MAX_AGE), AtomicU32::new(0))
    }

    #[tokio::test]
    async fn a_rejected_session_is_replaced_and_the_call_retried_once() {
        let (slot, made) = numbered();
        let make = || async { Ok(made.fetch_add(1, Ordering::SeqCst) + 1) };
        let calls = AtomicU32::new(0);
        let got = slot
            .run(make, |session| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    match session {
                        1 => Err(not_json()),
                        n => Ok(n),
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(got, 2, "answered on the new session");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The new session is kept for later calls.
        let again = slot.run(make, |s| async move { Ok(s) }).await.unwrap();
        assert_eq!(again, 2);
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_second_rejection_is_returned_not_retried_again() {
        let (slot, made) = numbered();
        let make = || async { Ok(made.fetch_add(1, Ordering::SeqCst) + 1) };
        let err = slot
            .run(make, |_| async { Err::<u32, _>(not_json()) })
            .await
            .unwrap_err();
        assert!(is_session_rejected(&err));
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn other_failures_keep_the_session() {
        let (slot, made) = numbered();
        let make = || async { Ok(made.fetch_add(1, Ordering::SeqCst) + 1) };
        let calls = AtomicU32::new(0);
        let err = slot
            .run(make, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<u32, _>(anyhow::anyhow!("key not found")) }
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "key not found");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(slot.run(make, |s| async move { Ok(s) }).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_session_older_than_the_max_age_is_replaced() {
        let slot = SessionSlot::new(Duration::ZERO);
        let made = AtomicU32::new(0);
        let make = || async { Ok(made.fetch_add(1, Ordering::SeqCst) + 1) };
        assert_eq!(slot.run(make, |s| async move { Ok(s) }).await.unwrap(), 1);
        assert_eq!(slot.run(make, |s| async move { Ok(s) }).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn only_the_first_of_two_failed_calls_replaces_the_session() {
        let (slot, made) = numbered();
        let make = || async { Ok(made.fetch_add(1, Ordering::SeqCst) + 1) };
        let (_, old) = slot.get(make).await.unwrap();
        slot.forget(old).await;
        let (new, new_id) = slot.get(make).await.unwrap();
        // A late failure on the old session must not drop the new one.
        slot.forget(old).await;
        assert_eq!(slot.get(make).await.unwrap(), (new, new_id));
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failed_connect_is_tried_again_next_call() {
        let slot = SessionSlot::<u32>::new(SESSION_MAX_AGE);
        let tries = AtomicU32::new(0);
        let make = || async {
            match tries.fetch_add(1, Ordering::SeqCst) {
                0 => Err(anyhow::anyhow!("offline")),
                _ => Ok(7),
            }
        };
        assert!(slot.run(make, |s| async move { Ok(s) }).await.is_err());
        assert_eq!(slot.run(make, |s| async move { Ok(s) }).await.unwrap(), 7);
    }

    fn found(runs: &[(&str, bool)], history: bool) -> ytmapi_rs::common::SearchSuggestion {
        let runs: Vec<Value> = runs
            .iter()
            .map(|(t, bold)| serde_json::json!({ if *bold { "Bold" } else { "Normal" }: t }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "runs": runs,
            "suggestion_type": if history { "History" } else { "Prediction" },
        }))
        .unwrap()
    }

    fn plain(text: &str) -> ytmapi_rs::common::SearchSuggestion {
        found(&[(text, false)], false)
    }

    #[test]
    fn suggestions_keep_bold_runs() {
        let got = to_suggestions(&[found(&[("daft pu", true), ("nk", false)], false)]);
        let run = |text: &str, bold| SuggestionRun {
            text: text.into(),
            bold,
        };
        assert_eq!(
            got,
            vec![Suggestion {
                text: "daft punk".into(),
                runs: vec![run("daft pu", true), run("nk", false)],
            }]
        );
    }

    #[test]
    fn suggestions_drop_history_blank_and_repeats() {
        let got = to_suggestions(&[
            plain("a"),
            found(&[("b", false)], true),
            plain(" "),
            plain("a"),
            plain("c"),
        ]);
        let texts: Vec<&str> = got.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["a", "c"]);
    }

    #[test]
    fn suggestions_stop_at_five() {
        let many: Vec<_> = (0..8).map(|i| plain(&format!("s{i}"))).collect();
        let got = to_suggestions(&many);
        let texts: Vec<&str> = got.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["s0", "s1", "s2", "s3", "s4"]);
    }

    #[test]
    fn suggestions_keep_text_verbatim() {
        let raw = "AC/DC & <b>\"x\"";
        let got = to_suggestions(&[plain(raw)]);
        assert_eq!(got[0].text, raw);
    }

    /// A `searchSuggestionRenderer` item, as YouTube Music sends it.
    fn suggestion_item(kind: &str, typed: &str, rest: &str) -> Value {
        serde_json::json!({ kind: {
            "suggestion": { "runs": [{ "text": typed, "bold": true }, { "text": rest }] },
            "navigationEndpoint": { "searchEndpoint": { "query": format!("{typed}{rest}") } },
            "icon": { "iconType": "SEARCH" },
        }})
    }

    /// A song card, as YouTube Music puts them after the suggestions.
    fn card() -> Value {
        serde_json::json!({ "musicResponsiveListItemRenderer": { "flexColumns": [] } })
    }

    fn predictions(typed: &str, rests: &[&str]) -> Vec<Value> {
        rests
            .iter()
            .map(|rest| suggestion_item("searchSuggestionRenderer", typed, rest))
            .collect()
    }

    /// The layout `ytmapi-rs` 0.3.3 reads: suggestions in the first
    /// `searchSuggestionsSectionRenderer`, cards in the second.
    fn old_layout_page(items: Vec<Value>) -> Value {
        serde_json::json!({
            "responseContext": {},
            "contents": [
                { "searchSuggestionsSectionRenderer": { "contents": items } },
                { "searchSuggestionsSectionRenderer": { "contents": [card(), card()] } },
            ],
        })
    }

    /// The layout some visitors get since December 2026 (T-588): one
    /// `sectionListRenderer` whose shelf holds the suggestions, then cards.
    fn new_layout_page(items: Vec<Value>) -> Value {
        let mut shelf = items;
        shelf.extend([card(), card()]);
        serde_json::json!({
            "responseContext": {},
            "contents": [{ "sectionListRenderer": { "contents": [
                { "musicShelfRenderer": {
                    "contents": shelf,
                    "shelfDivider": { "musicShelfDividerRenderer": {} },
                }},
            ]}}],
        })
    }

    fn texts(got: &[Suggestion]) -> Vec<&str> {
        got.iter().map(|s| s.text.as_str()).collect()
    }

    const EDDY: [&str; 6] = [
        " pretto",
        " pretto sous influence",
        " pretto kid",
        " pretto fete de trop",
        " pretto yseult",
        " pretto album",
    ];

    #[test]
    fn ytmapi_rejects_the_new_suggestions_layout() {
        // The reason for `suggestions_from_page`: drop it once this fails.
        let page = new_layout_page(predictions("eddy de", &EDDY)).to_string();
        let query = GetSearchSuggestionsQuery::new("eddy de");
        let parsed = ytmapi_rs::process_json::<_, NoAuthToken>(page, query);
        assert!(parsed.is_err(), "{parsed:?}");
    }

    #[test]
    fn suggestions_are_read_from_the_new_layout() {
        let got = suggestions_from_page(&new_layout_page(predictions("eddy de", &EDDY)))
            .expect("new layout");
        assert_eq!(
            texts(&got),
            [
                "eddy de pretto",
                "eddy de pretto sous influence",
                "eddy de pretto kid",
                "eddy de pretto fete de trop",
                "eddy de pretto yseult",
            ]
        );
        assert_eq!(
            got[0].runs,
            vec![
                SuggestionRun {
                    text: "eddy de".into(),
                    bold: true
                },
                SuggestionRun {
                    text: " pretto".into(),
                    bold: false
                },
            ]
        );
    }

    #[test]
    fn suggestions_are_read_from_the_old_layout() {
        let mut items = vec![suggestion_item(
            "historySuggestionRenderer",
            "e",
            "arlier search",
        )];
        items.extend(predictions("e", &["minem", "d sheeran"]));
        let got = suggestions_from_page(&old_layout_page(items)).expect("old layout");
        assert_eq!(texts(&got), ["eminem", "ed sheeran"]);
    }

    #[test]
    fn suggestions_page_drops_history_in_the_new_layout() {
        let mut items = predictions("da", &["ft punk"]);
        items.insert(
            0,
            suggestion_item("historySuggestionRenderer", "da", "lida"),
        );
        let got = suggestions_from_page(&new_layout_page(items)).expect("new layout");
        assert_eq!(texts(&got), ["daft punk"]);
    }

    #[test]
    fn suggestions_page_with_no_suggestions_is_empty() {
        let got = suggestions_from_page(&new_layout_page(Vec::new())).expect("new layout");
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn unknown_suggestions_layout_is_not_read() {
        // Neither layout: the caller keeps the `ytmapi-rs` error.
        assert_eq!(suggestions_from_page(&serde_json::json!({})), None);
        let other = serde_json::json!({ "contents": [{ "somethingNew": { "contents": [] } }] });
        assert_eq!(suggestions_from_page(&other), None);
        let no_shelf = serde_json::json!({ "contents": [{ "sectionListRenderer": {
            "contents": [{ "itemSectionRenderer": {} }],
        }}]});
        assert_eq!(suggestions_from_page(&no_shelf), None);
    }

    #[tokio::test]
    #[ignore = "hits YouTube Music"]
    async fn live_suggestions_return_predictions() {
        let searcher = YtmSearcher::new().await.expect("connect");
        let got = searcher.suggestions("daft pu").await.unwrap();
        assert!((1..=5).contains(&got.len()), "{got:?}");
        assert!(got.iter().all(|s| !s.text.trim().is_empty()), "{got:?}");
        assert!(got.iter().any(|s| s.runs.iter().any(|r| r.bold)), "{got:?}");
    }

    #[test]
    fn visitor_id_is_read_from_the_page() {
        let page = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","VISITOR_DATA":"CgtYYz1fUjVfRGxkayi1","GL":"FR"});</script>"#;
        assert_eq!(
            visitor_id_from_page(page).as_deref(),
            Some("CgtYYz1fUjVfRGxkayi1")
        );
        assert_eq!(visitor_id_from_page("<html>consent</html>"), None);
        assert_eq!(visitor_id_from_page(r#""VISITOR_DATA":"""#), None);
    }

    fn thumb(w: u64, url: &str) -> Thumbnail {
        Thumbnail {
            height: w,
            width: w,
            url: url.into(),
        }
    }

    #[test]
    fn maps_search_result_song() {
        let thumbs = [
            thumb(60, "small"),
            thumb(
                544,
                "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj",
            ),
            thumb(120, "mid"),
        ];
        let song = map_fields(
            "One More Time",
            "Daft Punk",
            Some("Discovery"),
            "5:21",
            "FGBhQbmPwH8",
            &thumbs,
        );
        assert_eq!(
            song,
            Song {
                video_id: "FGBhQbmPwH8".into(),
                title: "One More Time".into(),
                artists: "Daft Punk".into(),
                album: Some("Discovery".into()),
                duration_secs: Some(321),
                artwork_url: Some(
                    "https://lh3.googleusercontent.com/abc=w1200-h1200-l90-rj".into()
                ),
            }
        );
    }

    #[test]
    fn maps_missing_fields_to_none() {
        let song = map_fields("T", "A", None, "", "id", &[]);
        assert_eq!(song.album, None);
        assert_eq!(song.duration_secs, None);
        assert_eq!(song.artwork_url, None);
    }

    fn run(text: &str, browse_id: Option<&str>) -> serde_json::Value {
        match browse_id {
            Some(id) => serde_json::json!({
                "text": text,
                "navigationEndpoint": {"browseEndpoint": {"browseId": id}},
            }),
            None => serde_json::json!({"text": text}),
        }
    }

    fn song_item(
        title: &str,
        byline: Vec<serde_json::Value>,
        video_id: Option<&str>,
    ) -> serde_json::Value {
        let column = |runs: serde_json::Value| serde_json::json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        let mut item = serde_json::json!({
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://lh3.googleusercontent.com/x=w120-h120-l90-rj", "width": 120, "height": 120},
            ]}}},
            "flexColumns": [
                column(serde_json::json!([{"text": title}])),
                column(serde_json::Value::Array(byline)),
                column(serde_json::json!([{"text": "1.2M plays"}])),
            ],
        });
        if let Some(id) = video_id {
            item["playlistItemData"] = serde_json::json!({"videoId": id});
        }
        serde_json::json!({"musicResponsiveListItemRenderer": item})
    }

    /// A filtered song search page; the second song's album isn't a link,
    /// which `ytmapi-rs` 0.3.3 rejects for the whole page.
    fn page_with_unlinked_album() -> serde_json::Value {
        let sep = || run(" • ", None);
        serde_json::json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer": {
            "content": {"sectionListRenderer": {"contents": [
                {"itemSectionRenderer": {"contents": []}},
                {"musicShelfRenderer": {"contents": [
                    song_item(
                        "One More Time",
                        vec![run("Daft Punk", Some("UCdaft")), sep(), run("Discovery", Some("MPREb_disc")), sep(), run("5:21", None)],
                        Some("FGBhQbmPwH8"),
                    ),
                    song_item(
                        "Get Lucky",
                        vec![run("Daft Punk", Some("UCdaft")), run(" & ", None), run("Pharrell", Some("UCphar")), sep(), run("Live Session", None), sep(), run("6:09", None)],
                        Some("5NV6Rdv1a3I"),
                    ),
                    song_item("Unavailable", vec![run("Nobody", None), sep(), run("1:00", None)], None),
                ]}},
            ]}},
        }}]}}})
    }

    #[test]
    fn ytmapi_rejects_a_page_with_an_unlinked_album() {
        let query = SearchQuery::new_filtered("daft punk", SongsFilter);
        let err = ytmapi_rs::process_json::<_, NoAuthToken>(
            page_with_unlinked_album().to_string(),
            query,
        )
        .expect_err("ytmapi-rs 0.3.3 fails on this page; drop the fallback once it doesn't");
        assert!(err.to_string().contains("2 or 3 string fields"), "{err}");
    }

    #[test]
    fn lenient_parse_keeps_songs_with_an_unlinked_album() {
        let songs = songs_from_search_page(&page_with_unlinked_album());
        let ids: Vec<_> = songs.iter().map(|s| s.video_id.as_str()).collect();
        assert_eq!(
            ids,
            ["FGBhQbmPwH8", "5NV6Rdv1a3I"],
            "skips the item without a video id"
        );
        assert_eq!(songs[0].album.as_deref(), Some("Discovery"));
        let lucky = &songs[1];
        assert_eq!(lucky.title, "Get Lucky");
        assert_eq!(lucky.artists, "Daft Punk & Pharrell");
        assert_eq!(lucky.album.as_deref(), Some("Live Session"));
        assert_eq!(lucky.duration_secs, Some(369));
        assert_eq!(
            lucky.artwork_url.as_deref(),
            Some("https://lh3.googleusercontent.com/x=w1200-h1200-l90-rj")
        );
    }

    /// What YouTube Music answers for a query such as `!!!`: an info panel
    /// and a "No results" message, but no shelf, which `ytmapi-rs` rejects.
    fn no_results_page() -> serde_json::Value {
        serde_json::json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer": {
            "content": {"sectionListRenderer": {"contents": [
                {"itemSectionRenderer": {"contents": [{"messageRenderer": {
                    "button": {"buttonRenderer": {"text": {"simpleText": "About these results"}}},
                    "style": {"value": "RENDER_STYLE_PANEL"},
                }}]}},
                {"itemSectionRenderer": {"contents": [{"messageRenderer": {
                    "icon": {"iconType": "SEARCH"},
                    "subtext": {"messageSubtextRenderer": {"text": {"runs": [{"text": "Try different keywords"}]}}},
                    "text": {"runs": [{"text": "No results for "}, {"bold": true, "text": "!!!"}, {"text": "."}]},
                }}]}},
            ]}},
        }}]}}})
    }

    #[test]
    fn ytmapi_rejects_a_no_results_page() {
        let query = SearchQuery::new_filtered("!!!", SongsFilter);
        let err = ytmapi_rs::process_json::<_, NoAuthToken>(no_results_page().to_string(), query)
            .expect_err("ytmapi-rs 0.3.3 fails on this page; drop the check once it doesn't");
        assert!(err.to_string().contains("musicShelfRenderer"), "{err}");
    }

    #[test]
    fn a_no_results_page_is_recognised() {
        assert!(is_no_results_page(&no_results_page()));
    }

    #[test]
    fn a_page_with_songs_is_not_a_no_results_page() {
        assert!(!is_no_results_page(&page_with_unlinked_album()));
    }

    #[test]
    fn an_unknown_page_is_not_a_no_results_page() {
        assert!(!is_no_results_page(&serde_json::json!({"error": "nope"})));
        let only_the_panel = serde_json::json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer": {
            "content": {"sectionListRenderer": {"contents": [
                {"itemSectionRenderer": {"contents": [{"messageRenderer": {
                    "button": {"buttonRenderer": {"text": {"simpleText": "About these results"}}},
                }}]}},
            ]}},
        }}]}}});
        assert!(
            !is_no_results_page(&only_the_panel),
            "a changed layout must still fail loudly"
        );
    }

    #[tokio::test]
    #[ignore = "hits YouTube Music"]
    async fn live_search_with_no_results_is_empty() {
        let searcher = YtmSearcher::new().await.expect("connect to YouTube Music");
        let songs = searcher.search("!!!").await.expect("search");
        assert!(songs.is_empty(), "{songs:#?}");
    }

    #[test]
    fn lenient_parse_of_an_unknown_page_is_empty() {
        assert!(songs_from_search_page(&serde_json::json!({"error": "nope"})).is_empty());
    }

    #[tokio::test]
    #[ignore = "hits YouTube Music"]
    async fn live_search_returns_songs() {
        let searcher = YtmSearcher::new().await.expect("connect to YouTube Music");
        let songs = searcher.search("daft punk").await.expect("search");
        assert!(!songs.is_empty());
        assert!(songs.len() <= MAX_RESULTS);
        assert!(songs.iter().all(|s| !s.video_id.is_empty()));
        eprintln!("{:#?}", songs[0]);
    }
}
