//! Search and recent-search routes.

use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use super::{ApiError, ApiResult, Services, song_payload};
use crate::catalog::{CollectionKind, CollectionSummary};
use crate::lyric_search::StoredLyrics;
use crate::search::Suggestion;
use crate::search_history::{self, RecentSearch, SearchHistory};
use crate::song::Song;

#[derive(Deserialize)]
pub(super) struct SearchParams {
    q: Option<String>,
    kind: Option<String>,
}

/// How long `GET /api/search/suggestions` waits for YouTube Music.
pub const SUGGEST_TIMEOUT: Duration = Duration::from_secs(3);

/// `GET /api/search/suggestions`: autocomplete for the search box.
pub(super) async fn search_suggestions(
    State(app): State<Services>,
    Query(params): Query<SearchParams>,
) -> ApiResult<Json<Vec<Suggestion>>> {
    let q = params.q.unwrap_or_default();
    let q = q.trim();
    if q.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "q must not be blank".into(),
        ));
    }
    let found = tokio::time::timeout(SUGGEST_TIMEOUT, app.searcher.suggestions(q))
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT, "suggestions timed out".into()))?
        .map_err(|e| {
            // Debug, not warn: this fires while the user types.
            tracing::debug!("suggestions for {q:?} failed: {e:#}");
            ApiError(
                StatusCode::BAD_GATEWAY,
                format!("suggestions failed: {e:#}"),
            )
        })?;
    Ok(Json(found))
}

enum SearchKind {
    Songs,
    Collections(CollectionKind),
    Artists,
}

/// `GET /api/search`: songs by default, or albums / playlists / artists with `kind`.
pub(super) async fn search(
    State(app): State<Services>,
    Query(params): Query<SearchParams>,
) -> ApiResult<Response> {
    let kind = match params.kind.as_deref().unwrap_or("songs") {
        "songs" => SearchKind::Songs,
        "albums" => SearchKind::Collections(CollectionKind::Album),
        "playlists" => SearchKind::Collections(CollectionKind::Playlist),
        "artists" => SearchKind::Artists,
        other => {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("unknown kind {other:?}: use songs, albums, playlists or artists"),
            ));
        }
    };
    let q = params.q.unwrap_or_default();
    let q = q.trim();
    if q.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "q must not be blank".into(),
        ));
    }
    let failed = |e: anyhow::Error| {
        tracing::warn!("search {q:?} failed: {e:#}");
        ApiError(StatusCode::BAD_GATEWAY, format!("search failed: {e:#}"))
    };
    match kind {
        SearchKind::Songs => {
            let songs: Vec<Song> = app.searcher.search(q).await.map_err(failed)?;
            Ok(Json(song_payload(&app.offline, songs)).into_response())
        }
        SearchKind::Artists => {
            let found = app.catalog.search_artists(q).await.map_err(failed)?;
            Ok(Json(found).into_response())
        }
        SearchKind::Collections(kind) => {
            let found: Vec<CollectionSummary> = app
                .catalog
                .search_collections(q, kind)
                .await
                .map_err(failed)?;
            Ok(Json(found).into_response())
        }
    }
}

/// `GET /api/search/lyrics`: songs of the library (played or favorited) whose stored lyrics
/// have a line the query matches. Never asks YouTube Music, so it answers when that is down;
/// a query of fewer than 3 words is not a lyric search and finds nothing.
pub(super) async fn search_lyrics(
    State(app): State<Services>,
    Query(params): Query<SearchParams>,
) -> ApiResult<Json<Value>> {
    let q = params.q.unwrap_or_default();
    if q.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "q must not be blank".into(),
        ));
    }
    let store = StoredLyrics::new(app.db.clone());
    let hits = tokio::task::spawn_blocking(move || store.search(&q))
        .await
        .map_err(|e| anyhow::anyhow!("lyric search task: {e}"))??;
    Ok(Json(song_payload(&app.offline, hits)))
}

/// Recent searches live in the shared database.
fn search_history(app: &Services) -> SearchHistory {
    SearchHistory::new(app.db.clone())
}

/// `GET /api/search/history`: recent searches, newest first.
pub(super) async fn search_history_list(
    State(app): State<Services>,
) -> ApiResult<Json<Vec<RecentSearch>>> {
    Ok(Json(search_history(&app).list()?))
}

#[derive(Deserialize)]
pub(super) struct RecentSearchBody {
    query: String,
}

/// `POST /api/search/history`: remembers a search the user acted on.
pub(super) async fn search_history_add(
    State(app): State<Services>,
    body: Result<Json<RecentSearchBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(RecentSearchBody { query }) =
        body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let query = search_history::tidy(&query);
    if query.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "query must not be blank".into(),
        ));
    }
    if query.chars().count() > search_history::MAX_CHARS {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!(
                "query must be at most {} characters",
                search_history::MAX_CHARS
            ),
        ));
    }
    search_history(&app).record(&query)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/search/history/{query}`: forgets one search.
pub(super) async fn search_history_remove(
    State(app): State<Services>,
    Path(query): Path<String>,
) -> ApiResult<StatusCode> {
    if !search_history(&app).remove(&query)? {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("{query:?} is not a recent search"),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/search/history`: forgets every search.
pub(super) async fn search_history_clear(State(app): State<Services>) -> ApiResult<StatusCode> {
    search_history(&app).clear()?;
    Ok(StatusCode::NO_CONTENT)
}
