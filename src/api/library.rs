//! Browsing routes: albums, artists, follows, history, stats and the Home rows.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use super::{ApiError, ApiResult, Services, song_payload};
use crate::catalog::Collection;
use crate::follows::{FollowedArtist, MAX_NEW_RELEASES, Release};
use crate::offline::Offline;

/// Answers a collection lookup: 404 when unknown, 502 on an upstream error.
fn collection_response(
    offline: &Offline,
    what: &str,
    id: &str,
    found: anyhow::Result<Option<Collection>>,
) -> ApiResult<Json<Value>> {
    match found {
        Ok(Some(c)) => Ok(Json(song_payload(offline, c))),
        Ok(None) => Err(ApiError(StatusCode::NOT_FOUND, format!("no {what} {id}"))),
        Err(e) => {
            tracing::warn!("{what} {id:?} failed: {e:#}");
            Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!("{what} failed: {e:#}"),
            ))
        }
    }
}

pub(super) async fn album_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    collection_response(&app.offline, "album", &id, app.catalog.album(&id).await)
}

/// `GET /api/artists/{id}`: the artist page, plus whether the artist is followed.
pub(super) async fn artist_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    match app.catalog.artist(&id).await {
        Ok(Some(artist)) => {
            let following = app.follows.is_following(&artist.id)?;
            let mut page = song_payload(&app.offline, artist);
            page["following"] = following.into();
            Ok(Json(page))
        }
        Ok(None) => Err(ApiError(StatusCode::NOT_FOUND, format!("no artist {id}"))),
        Err(e) => {
            tracing::warn!("artist {id:?} failed: {e:#}");
            Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!("artist failed: {e:#}"),
            ))
        }
    }
}

/// `GET /api/follows`: the followed artists, most recently followed first.
pub(super) async fn follows_list(
    State(app): State<Services>,
) -> ApiResult<Json<serde_json::Value>> {
    let artists: Vec<FollowedArtist> = app.follows.list()?;
    Ok(Json(serde_json::json!({ "artists": artists })))
}

/// `GET /api/follows/releases`: new releases of followed artists, for Home.
pub(super) async fn follows_releases(
    State(app): State<Services>,
) -> ApiResult<Json<serde_json::Value>> {
    let releases: Vec<Release> = app.follows.new_releases(MAX_NEW_RELEASES)?;
    Ok(Json(serde_json::json!({ "releases": releases })))
}

/// `PUT /api/follows/{artist_id}`: follow an artist (idempotent).
pub(super) async fn follow_put(
    State(app): State<Services>,
    Path(artist_id): Path<String>,
) -> ApiResult<Json<FollowedArtist>> {
    match app.follows.follow(&artist_id).await {
        Ok(Some(artist)) => Ok(Json(artist)),
        Ok(None) => Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no artist {artist_id}"),
        )),
        Err(e) => {
            tracing::warn!("follow {artist_id:?} failed: {e:#}");
            Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!("follow failed: {e:#}"),
            ))
        }
    }
}

/// `DELETE /api/follows/{artist_id}`: unfollow an artist.
pub(super) async fn follow_delete(
    State(app): State<Services>,
    Path(artist_id): Path<String>,
) -> ApiResult<StatusCode> {
    if app.follows.unfollow(&artist_id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("not following {artist_id}"),
        ))
    }
}

#[derive(Deserialize)]
pub(super) struct ArtistLookupParams {
    name: Option<String>,
}

/// Longest `name` accepted by `GET /api/artists/lookup`.
const ARTIST_NAME_MAX: usize = 300;

/// `GET /api/artists/lookup?name=`: the channel id of a credited artist.
pub(super) async fn artist_lookup(
    State(app): State<Services>,
    Query(params): Query<ArtistLookupParams>,
) -> ApiResult<Json<serde_json::Value>> {
    let name = params.name.unwrap_or_default();
    let name = name.trim();
    if name.is_empty() || name.chars().count() > ARTIST_NAME_MAX {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("name must be 1 to {ARTIST_NAME_MAX} characters"),
        ));
    }
    match app.catalog.find_artist(name).await {
        Ok(Some(id)) => Ok(Json(serde_json::json!({ "id": id }))),
        Ok(None) => Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no artist named {name}"),
        )),
        Err(e) => {
            tracing::warn!("artist lookup {name:?} failed: {e:#}");
            Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!("artist lookup failed: {e:#}"),
            ))
        }
    }
}

pub(super) async fn ytplaylist_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    collection_response(
        &app.offline,
        "playlist",
        &id,
        app.catalog.playlist(&id).await,
    )
}

#[derive(Deserialize)]
pub(super) struct HistoryParams {
    q: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

/// Page size of `GET /api/history` when `limit` is not given.
const HISTORY_PAGE: usize = 50;
/// Largest page `GET /api/history` returns.
const HISTORY_PAGE_MAX: usize = 200;

/// `GET /api/history`: recorded plays, newest first, cursor-paged with `before`.
pub(super) async fn history_list(
    State(app): State<Services>,
    params: Result<Query<HistoryParams>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(params) = params.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let limit = params
        .limit
        .unwrap_or(HISTORY_PAGE)
        .clamp(1, HISTORY_PAGE_MAX);
    let history = app.history.clone();
    let plays = tokio::task::spawn_blocking(move || {
        history.page(params.q.as_deref(), params.before, limit)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r)
    .map_err(|e| {
        tracing::warn!("history failed: {e:#}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("history failed: {e:#}"),
        )
    })?;
    Ok(Json(song_payload(&app.offline, plays)))
}

#[derive(Deserialize)]
pub(super) struct StatsParams {
    period: Option<String>,
    tz: Option<String>,
}

/// `GET /api/stats`: listening stats over a rolling `period` (default month), with the
/// hour-of-day chart in the browser's `tz` (UTC when missing or unknown).
pub(super) async fn stats_get(
    State(app): State<Services>,
    params: Result<Query<StatsParams>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(params) = params.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let period = match params.period.as_deref() {
        None => crate::stats::Period::Month,
        Some(p) => crate::stats::Period::parse(p).ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "period must be week, month, year or all".into(),
            )
        })?,
    };
    let tz = params
        .tz
        .as_deref()
        .and_then(|t| t.parse::<chrono_tz::Tz>().ok())
        .unwrap_or(chrono_tz::Tz::UTC);
    let cutoff = period.cutoff(chrono::Utc::now());
    let history = app.history.clone();
    let stats = tokio::task::spawn_blocking(move || {
        history
            .since(cutoff)
            .map(|plays| crate::stats::compute(&plays, tz, period))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r)
    .map_err(|e| {
        tracing::warn!("stats failed: {e:#}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("stats failed: {e:#}"),
        )
    })?;
    Ok(Json(song_payload(&app.offline, stats)))
}

#[derive(Deserialize)]
pub(super) struct MomentsParams {
    hour: Option<String>,
    day: Option<String>,
}

/// `GET /api/moments`: the "Right now" playlists for the caller's local hour and day.
pub(super) async fn moments_get(
    State(app): State<Services>,
    params: Result<Query<MomentsParams>, QueryRejection>,
) -> ApiResult<Json<crate::moments::Moments>> {
    let Query(params) = params.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let bad = |m: &str| ApiError(StatusCode::BAD_REQUEST, m.to_owned());
    let hour = params
        .hour
        .and_then(|h| h.parse::<u8>().ok())
        .filter(|h| *h <= 23)
        .ok_or_else(|| bad("hour must be 0-23"))?;
    let day = params
        .day
        .filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
        .ok_or_else(|| bad("day must be YYYY-MM-DD"))?;
    Ok(Json(
        crate::moments::moments(app.moods.clone(), &day, hour).await,
    ))
}

/// `GET /api/mixes`: the Home mixes. Failed radios are left out.
pub(super) async fn mixes_list(State(app): State<Services>) -> ApiResult<Json<Value>> {
    let mixes = crate::mixes::home_mixes(
        app.radio.clone(),
        app.history.clone(),
        app.favorites.list(),
        app.hidden.snapshot(),
    )
    .await
    .map_err(|e| {
        tracing::warn!("mixes failed: {e:#}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("mixes failed: {e:#}"),
        )
    })?;
    Ok(Json(song_payload(&app.offline, mixes)))
}

/// `GET /api/mixes/{id}`: one mix, seeded by the song with that video id.
pub(super) async fn mix_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let found = crate::mixes::mix(
        app.radio.clone(),
        app.history.clone(),
        app.favorites.list(),
        &id,
        &app.hidden.snapshot(),
    )
    .await;
    collection_response(&app.offline, "mix", &id, found)
}

/// `GET /api/smart`: the smart playlists that have enough songs right now.
pub(super) async fn smart_list(State(app): State<Services>) -> ApiResult<Json<serde_json::Value>> {
    let favorites = app.favorites.list();
    let lists = tokio::task::spawn_blocking(move || {
        crate::smart::summaries(&app.db, &favorites, chrono::Utc::now())
    })
    .await
    .map_err(smart_error)?
    .map_err(smart_error)?;
    Ok(Json(serde_json::json!({ "lists": lists })))
}

/// `GET /api/smart/{id}`: one smart playlist; 404 for an unknown id or a list that is too short.
pub(super) async fn smart_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let favorites = app.favorites.list();
    let wanted = id.clone();
    let db = app.db.clone();
    let found = tokio::task::spawn_blocking(move || {
        crate::smart::get(&wanted, &db, &favorites, chrono::Utc::now())
    })
    .await
    .map_err(smart_error)?
    .map_err(smart_error)?;
    found
        .map(|list| Json(song_payload(&app.offline, list)))
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no smart list {id}")))
}

fn smart_error(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!("smart lists failed: {e}");
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("smart lists failed: {e}"),
    )
}
