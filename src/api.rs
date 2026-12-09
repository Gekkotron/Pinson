//! HTTP API and WebSocket (see `docs/api.md`).

use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use crate::artwork::{ArtworkError, ArtworkProxy};
use crate::autoplay::{Repeat, set_autoplay_enabled, set_crossfade_secs, set_repeat_mode};
use crate::backup::{Backup, RestoreError, RestoreReport};
use crate::catalog::{Catalog, Collection, CollectionKind, CollectionSummary};
use crate::cover_color::CoverColors;
use crate::db::Db;
use crate::equaliser::{EqSettings, set_eq_settings};
use crate::favorites::{Favorites, FavoritesOrderError};
use crate::follows::{FollowedArtist, Follows, MAX_NEW_RELEASES, Release};
use crate::hidden::Hidden;
use crate::history::History;
use crate::lyrics::{Lyrics, LyricsQuery, LyricsService};
use crate::moods::Moods;
use crate::offline::{Offline, OfflineStatus};
use crate::output::browser::{
    DeviceCommand, DeviceHub, DeviceReport, Hello, Loaded, SessionGuard, byte_offset,
};
use crate::output::renderer::SongStreams;
use crate::output::{OutputChoice, OutputView, Outputs, SetOutputError, valid_device_id};
use crate::player::{PlayerHandle, PlayerState, SleepRequest};
use crate::playlists::{AddSongsOutcome, PlaylistError, PlaylistSummary, Playlists};
use crate::queue::{AddAt, EntryId};
use crate::radio::Radio;
use crate::search::{Searcher, Suggestion};
use crate::search_history::{self, RecentSearch, SearchHistory};
use crate::song::Song;
use crate::speakers::{Speaker, SpeakerChange, SpeakerControl, SpeakerError, WaitingSpeaker};

/// Longest song list accepted by `queue/play` and `queue/add`.
pub const MAX_QUEUE_SONGS: usize = 500;

/// Largest backup file `backup/restore` accepts (years of history fit in a few MiB).
pub const MAX_BACKUP_BYTES: usize = 64 << 20;

/// Decorates serialized Song objects, including songs nested in lists, without
/// storing playback availability in the song metadata accepted from clients.
fn song_payload(offline: &Offline, payload: impl Serialize) -> Value {
    fn mark_local(offline: &Offline, value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| mark_local(offline, item)),
            Value::Object(map) => {
                if let Some(id) = map.get("videoId").and_then(Value::as_str)
                    && map.get("title").is_some_and(Value::is_string)
                    && map.get("artists").is_some_and(Value::is_string)
                {
                    let local = offline.has_local_copy(id);
                    map.insert("local".into(), local.into());
                } else {
                    map.values_mut().for_each(|item| mark_local(offline, item));
                }
            }
            _ => {}
        }
    }

    let mut value = serde_json::to_value(payload).expect("song payload serializes");
    mark_local(offline, &mut value);
    value
}

/// Everything the routes need; built once in `main` (and in tests).
#[derive(Clone)]
pub struct Services {
    pub player: PlayerHandle,
    /// Where the autoplay switch is stored.
    pub db: Db,
    pub searcher: Arc<dyn Searcher>,
    pub catalog: Arc<dyn Catalog>,
    pub favorites: Favorites,
    /// Songs and artists that automatic picks leave out.
    pub hidden: Hidden,
    pub playlists: Playlists,
    /// Followed artists and their new releases.
    pub follows: Follows,
    pub artwork: Arc<ArtworkProxy>,
    /// Optional Picore base URL for animated covers.
    pub picore_api_url: Option<String>,
    /// Dominant cover colours, shared by the web app and the MQTT state.
    pub colors: Arc<CoverColors>,
    pub lyrics: Arc<LyricsService>,
    /// What Pinson plays on; speakers and the browser player follow its current output.
    pub outputs: Outputs,
    /// The browser tabs that can play ("This device").
    pub devices: DeviceHub,
    /// The per-song stream a Chromecast or UPnP renderer fetches (shared with those outputs).
    pub streams: SongStreams,
    /// Radios for the Home mixes (the same cached one autoplay uses).
    pub radio: Arc<dyn Radio>,
    /// YouTube Music moods & genres, for the Home "Right now" row.
    pub moods: Arc<dyn Moods>,
    pub history: History,
    /// Keeps favorites on the server's disk.
    pub offline: Offline,
    /// Versions, playback check, yt-dlp updates and recent problems.
    pub health: crate::health::Health,
    /// Set to `true` when the server begins shutting down, so endless bodies
    /// such as `/stream.mp3` end instead of holding the graceful shutdown.
    pub shutdown: tokio::sync::watch::Sender<bool>,
}

pub fn router(services: Services) -> Router {
    Router::new()
        .route("/api/search", get(search))
        .route("/api/search/suggestions", get(search_suggestions))
        .route(
            "/api/search/history",
            get(search_history_list)
                .post(search_history_add)
                .delete(search_history_clear),
        )
        .route("/api/search/history/{query}", delete(search_history_remove))
        .route("/api/albums/{id}", get(album_get))
        .route("/api/artists/lookup", get(artist_lookup))
        .route("/api/artists/{id}", get(artist_get))
        .route("/api/ytplaylists/{id}", get(ytplaylist_get))
        .route("/api/history", get(history_list))
        .route("/api/backup", get(backup_get))
        .route(
            "/api/backup/restore",
            post(backup_restore).layer(DefaultBodyLimit::max(MAX_BACKUP_BYTES)),
        )
        .route("/api/stats", get(stats_get))
        .route("/api/follows", get(follows_list))
        .route("/api/follows/releases", get(follows_releases))
        .route(
            "/api/follows/{artist_id}",
            put(follow_put).delete(follow_delete),
        )
        .route("/healthz", get(crate::healthz::healthz))
        .route("/api/health", get(health_get))
        .route("/api/health/check", post(health_check))
        .route("/api/health/yt-dlp/update", post(health_update))
        .route("/api/moments", get(moments_get))
        .route("/api/mixes", get(mixes_list))
        .route("/api/mixes/{id}", get(mix_get))
        .route("/api/smart", get(smart_list))
        .route("/api/smart/{id}", get(smart_get))
        .route("/api/artwork", get(artwork))
        .route("/api/artwork/color", get(artwork_color))
        .route("/api/artwork/animated", get(animated_artwork))
        .route("/api/lyrics", get(lyrics))
        .route("/api/state", get(state))
        .route("/api/queue/next", post(queue_next))
        .route("/api/queue/play", post(queue_play))
        .route("/api/queue/add", post(queue_add))
        .route("/api/queue/{entry_id}", delete(queue_remove))
        .route("/api/queue/{entry_id}/move", post(queue_move))
        .route("/api/player/pause", post(pause))
        .route("/api/player/resume", post(resume))
        .route("/api/player/skip", post(skip))
        .route("/api/player/previous", post(previous))
        .route("/api/player/seek", post(seek))
        .route("/api/autoplay", put(autoplay_set))
        .route("/api/autoplay/play", post(autoplay_play))
        .route("/api/sleep", put(sleep_set).delete(sleep_cancel))
        .route("/api/crossfade", put(crossfade_set))
        .route("/api/equaliser", put(equaliser_set))
        .route("/api/repeat", put(repeat_set))
        .route("/api/offline", get(offline_get).put(offline_set))
        .route("/api/favorites", get(favorites_list))
        .route("/api/favorites/shuffle", post(favorites_shuffle))
        .route("/api/favorites/order", put(favorites_reorder))
        .route(
            "/api/favorites/{video_id}",
            put(favorite_add).delete(favorite_remove),
        )
        .route("/api/hidden", get(hidden_list))
        .route("/api/hidden/songs", post(hidden_song_add))
        .route("/api/hidden/songs/{video_id}", delete(hidden_song_remove))
        .route("/api/hidden/artists", post(hidden_artist_add))
        .route("/api/hidden/artists/{name}", delete(hidden_artist_remove))
        .route("/api/playlists", get(playlists_list).post(playlist_create))
        .route(
            "/api/playlists/{id}",
            get(playlist_get)
                .patch(playlist_rename)
                .delete(playlist_delete),
        )
        .route("/api/playlists/{id}/songs", post(playlist_add_songs))
        .route(
            "/api/playlists/{id}/songs/{video_id}",
            delete(playlist_remove_song),
        )
        .route("/api/playlists/{id}/order", put(playlist_reorder))
        .route("/api/output", get(output_get).put(output_put))
        .route("/api/speakers", get(speakers_list))
        .route("/api/speakers/waiting", get(speakers_waiting))
        .route("/api/speakers/{id}/allow", post(speaker_allow))
        .route(
            "/api/speakers/{id}",
            put(speaker_change).delete(speaker_forget),
        )
        .route("/api/browser-player", get(browser_player))
        .route("/api/device/stream/{generation}", get(device_stream))
        .route("/api/device/next", get(device_next))
        .route("/api/cast/stream/{generation}", get(song_stream))
        .route("/api/upnp/stream/{generation}/song.mp3", get(song_stream))
        .route("/stream.mp3", get(stream_mp3))
        .route("/api/ws", get(ws))
        .with_state(services)
}

/// An error answered as `{"error": "..."}`.
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl From<PlaylistError> for ApiError {
    fn from(e: PlaylistError) -> Self {
        let status = match &e {
            PlaylistError::NotFound(_) | PlaylistError::SongNotFound(_) => StatusCode::NOT_FOUND,
            PlaylistError::BadName(_) | PlaylistError::BadOrder(_) => StatusCode::BAD_REQUEST,
            PlaylistError::OrderMismatch => StatusCode::CONFLICT,
            PlaylistError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError(status, e.to_string())
    }
}

impl From<FavoritesOrderError> for ApiError {
    fn from(e: FavoritesOrderError) -> Self {
        let status = match &e {
            FavoritesOrderError::Repeat => StatusCode::BAD_REQUEST,
            FavoritesOrderError::Mismatch => StatusCode::CONFLICT,
            FavoritesOrderError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError(status, e.to_string())
    }
}

type ApiResult<T> = Result<T, ApiError>;

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    kind: Option<String>,
}

/// How long `GET /api/search/suggestions` waits for YouTube Music.
pub const SUGGEST_TIMEOUT: Duration = Duration::from_secs(3);

/// `GET /api/search/suggestions`: autocomplete for the search box.
async fn search_suggestions(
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
async fn search(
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

/// Recent searches live in the shared database.
fn search_history(app: &Services) -> SearchHistory {
    SearchHistory::new(app.db.clone())
}

/// `GET /api/search/history`: recent searches, newest first.
async fn search_history_list(State(app): State<Services>) -> ApiResult<Json<Vec<RecentSearch>>> {
    Ok(Json(search_history(&app).list()?))
}

#[derive(Deserialize)]
struct RecentSearchBody {
    query: String,
}

/// `POST /api/search/history`: remembers a search the user acted on.
async fn search_history_add(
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
async fn search_history_remove(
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
async fn search_history_clear(State(app): State<Services>) -> ApiResult<StatusCode> {
    search_history(&app).clear()?;
    Ok(StatusCode::NO_CONTENT)
}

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

async fn album_get(State(app): State<Services>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    collection_response(&app.offline, "album", &id, app.catalog.album(&id).await)
}

/// `GET /api/artists/{id}`: the artist page, plus whether the artist is followed.
async fn artist_get(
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
async fn follows_list(State(app): State<Services>) -> ApiResult<Json<serde_json::Value>> {
    let artists: Vec<FollowedArtist> = app.follows.list()?;
    Ok(Json(serde_json::json!({ "artists": artists })))
}

/// `GET /api/follows/releases`: new releases of followed artists, for Home.
async fn follows_releases(State(app): State<Services>) -> ApiResult<Json<serde_json::Value>> {
    let releases: Vec<Release> = app.follows.new_releases(MAX_NEW_RELEASES)?;
    Ok(Json(serde_json::json!({ "releases": releases })))
}

/// `PUT /api/follows/{artist_id}`: follow an artist (idempotent).
async fn follow_put(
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
async fn follow_delete(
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
struct ArtistLookupParams {
    name: Option<String>,
}

/// Longest `name` accepted by `GET /api/artists/lookup`.
const ARTIST_NAME_MAX: usize = 300;

/// `GET /api/artists/lookup?name=`: the channel id of a credited artist.
async fn artist_lookup(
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

async fn ytplaylist_get(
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
struct HistoryParams {
    q: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

/// Page size of `GET /api/history` when `limit` is not given.
const HISTORY_PAGE: usize = 50;
/// Largest page `GET /api/history` returns.
const HISTORY_PAGE_MAX: usize = 200;

/// `GET /api/history`: recorded plays, newest first, cursor-paged with `before`.
async fn backup_get(State(app): State<Services>) -> ApiResult<Response> {
    let (favorites, playlists, history) = (app.favorites, app.playlists, app.history);
    let backup = tokio::task::spawn_blocking(move || {
        crate::backup::export(&favorites, &playlists, &history)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r)?;
    let filename = format!(
        "pinson-backup-{}.json",
        chrono::Local::now().format("%Y-%m-%d")
    );
    Ok((
        [(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )],
        Json(backup),
    )
        .into_response())
}

async fn backup_restore(
    State(app): State<Services>,
    body: Result<Json<Backup>, JsonRejection>,
) -> ApiResult<Json<RestoreReport>> {
    let Json(backup) = body.map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the file is bigger than {} MiB", MAX_BACKUP_BYTES >> 20),
        ),
        _ => ApiError(
            StatusCode::BAD_REQUEST,
            format!("this is not a Pinson backup ({})", e.body_text()),
        ),
    })?;
    let (favorites, playlists, history) = (app.favorites, app.playlists, app.history);
    let report = tokio::task::spawn_blocking(move || {
        crate::backup::restore(backup, &favorites, &playlists, &history)
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|e| match e {
        RestoreError::Invalid(m) => ApiError(StatusCode::BAD_REQUEST, m),
        RestoreError::Io(e) => {
            tracing::warn!("restoring a backup failed: {e:#}");
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("restoring failed: {e:#}"),
            )
        }
    })?;
    tracing::info!(
        "restored a backup: {} favorites, {} playlists, {} plays added",
        report.favorites,
        report.playlists,
        report.plays
    );
    Ok(Json(report))
}

async fn history_list(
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
struct StatsParams {
    period: Option<String>,
    tz: Option<String>,
}

/// `GET /api/health`: versions, the last playback check, the yt-dlp update state and
/// the recent problems.
async fn health_get(State(app): State<Services>) -> Json<crate::health::Report> {
    let output = app
        .outputs
        .view()
        .current
        .map(|c| crate::health::OutputSummary {
            name: c.info.name,
            kind: json!(c.info.kind).as_str().unwrap_or_default().to_owned(),
        });
    Json(app.health.report(output).await)
}

/// `POST /api/health/check`: resolves one song with yt-dlp and answers the result.
async fn health_check(State(app): State<Services>) -> Json<crate::health::CheckResult> {
    Json(app.health.check(&app.history).await)
}

/// `POST /api/health/yt-dlp/update`: starts an update (202), or 409 if one is running.
async fn health_update(State(app): State<Services>) -> Response {
    match app.health.ytdlp().start_update() {
        Ok(state) => (StatusCode::ACCEPTED, Json(state)).into_response(),
        Err(_) => ApiError(
            StatusCode::CONFLICT,
            "a yt-dlp update is already running".into(),
        )
        .into_response(),
    }
}

/// `GET /api/stats`: listening stats over a rolling `period` (default month), with the
/// hour-of-day chart in the browser's `tz` (UTC when missing or unknown).
async fn stats_get(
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
struct MomentsParams {
    hour: Option<String>,
    day: Option<String>,
}

/// `GET /api/moments`: the "Right now" playlists for the caller's local hour and day.
async fn moments_get(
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
async fn mixes_list(State(app): State<Services>) -> ApiResult<Json<Value>> {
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
async fn mix_get(State(app): State<Services>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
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
async fn smart_list(State(app): State<Services>) -> ApiResult<Json<serde_json::Value>> {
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
async fn smart_get(State(app): State<Services>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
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

#[derive(Deserialize)]
struct ArtworkParams {
    url: Option<String>,
    size: Option<u32>,
}

async fn artwork(
    State(app): State<Services>,
    Query(params): Query<ArtworkParams>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let url = params.url.unwrap_or_default();
    if params.size.is_some_and(|size| !(1..=512).contains(&size)) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "size must be between 1 and 512".into(),
        ));
    }
    let result = match params.size {
        Some(size) => app.artwork.fetch_resized(&url, size).await,
        None => app.artwork.fetch(&url).await,
    };
    match result {
        Ok(art) => {
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &art.bytes);
            let etag = format!(
                "\"{}\"",
                hash.as_ref()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            );
            let matches = headers
                .get_all(header::IF_NONE_MATCH)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag);
            let common = [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "public, max-age=86400".to_owned()),
            ];
            if matches {
                Ok((StatusCode::NOT_MODIFIED, common).into_response())
            } else {
                Ok((
                    common,
                    [(header::CONTENT_TYPE, art.content_type)],
                    art.bytes,
                )
                    .into_response())
            }
        }
        Err(e) => {
            let status = match e {
                ArtworkError::NotAllowed => StatusCode::BAD_REQUEST,
                _ => StatusCode::BAD_GATEWAY,
            };
            Err(ApiError(status, e.to_string()))
        }
    }
}

#[derive(Deserialize)]
struct AnimatedArtworkParams {
    artist: String,
    album: String,
}

// Apple labels single releases with this suffix even when YouTube Music omits it.
fn matching_album(a: &str, b: &str) -> bool {
    fn normalize(name: &str) -> String {
        let name = name.trim().to_lowercase();
        name.strip_suffix(" - single")
            .unwrap_or(&name)
            .trim()
            .to_owned()
    }
    let a = normalize(a);
    !a.is_empty() && a == normalize(b)
}

/// Look up a configured Picore service without exposing browser clients to its CORS policy.
async fn animated_artwork(
    State(app): State<Services>,
    Query(params): Query<AnimatedArtworkParams>,
) -> impl IntoResponse {
    if params.artist.trim().is_empty()
        || params.album.trim().is_empty()
        || params.artist.len() > 300
        || params.album.len() > 300
    {
        return (StatusCode::BAD_REQUEST, Json(json!({ "url": null })));
    }
    let Some(base_url) = app.picore_api_url.as_deref() else {
        return (StatusCode::OK, Json(json!({ "url": null })));
    };
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .expect("HTTP client")
    });
    let result = async {
        let response = CLIENT
            .get(format!(
                "{}/api/v1/artwork/search",
                base_url.trim_end_matches('/')
            ))
            .query(&[("artist", &params.artist), ("album", &params.album)])
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let data: Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
        // The upstream service does fuzzy matching; avoid displaying a different artist or edition.
        if data.get("artist")?.as_str()?.trim().to_lowercase()
            != params.artist.trim().to_lowercase()
            || !matching_album(data.get("album")?.as_str()?, &params.album)
        {
            return None;
        }
        let url = data.get("url")?.as_str()?;
        let parsed = reqwest::Url::parse(url).ok()?;
        if parsed.scheme() != "https" || parsed.host_str() != Some("mvod.itunes.apple.com") {
            return None;
        }
        Some(url.to_owned())
    }
    .await;
    (StatusCode::OK, Json(json!({ "url": result })))
}

async fn artwork_color(
    State(app): State<Services>,
    Query(params): Query<ArtworkParams>,
) -> Result<Response, ApiError> {
    let url = params.url.unwrap_or_default();
    if !app.artwork.allows(&url) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            ArtworkError::NotAllowed.to_string(),
        ));
    }
    let color = app.colors.get(&url).await;
    // No colour and nothing remembered: the fetch failed upstream, so let the client retry.
    let transient = color.is_none() && app.colors.cached(&url).is_none();
    let cache_control = if transient {
        "no-store"
    } else {
        "public, max-age=86400"
    };
    let body = json!({
        "color": color.as_ref().map(|c| &c.color),
        "glow": color.as_ref().map(|c| &c.glow),
    });
    Ok(([(header::CACHE_CONTROL, cache_control)], Json(body)).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsParams {
    video_id: Option<String>,
    title: Option<String>,
    artists: Option<String>,
    album: Option<String>,
    /// Text, so a bad value answers a JSON error instead of axum's plain text.
    duration_secs: Option<String>,
}

/// `GET /api/lyrics`: synced or plain lyrics of a song.
async fn lyrics(
    State(app): State<Services>,
    Query(p): Query<LyricsParams>,
) -> ApiResult<Json<Lyrics>> {
    let required = |v: Option<String>, name: &str| {
        v.filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, format!("{name} is required")))
    };
    let duration_secs = match p.duration_secs.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) => Some(v.parse::<u32>().map_err(|_| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "durationSecs must be a whole number of seconds".into(),
            )
        })?),
    };
    let query = LyricsQuery {
        video_id: required(p.video_id, "videoId")?,
        title: required(p.title, "title")?,
        artists: required(p.artists, "artists")?,
        album: p.album.filter(|s| !s.trim().is_empty()),
        duration_secs,
    };
    match app.lyrics.lyrics(&query).await {
        Ok(Some(found)) => Ok(Json(found)),
        Ok(None) => Err(ApiError(StatusCode::NOT_FOUND, "no lyrics".into())),
        Err(e) => Err(ApiError(
            StatusCode::BAD_GATEWAY,
            format!("lyrics failed: {e:#}"),
        )),
    }
}

async fn state(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(
        &app.offline,
        app.player.state().view(Instant::now()),
    ))
}

#[derive(Serialize)]
struct PlayNextResponse {
    id: EntryId,
    started: bool,
}

async fn queue_next(
    State(app): State<Services>,
    body: Result<Json<Song>, JsonRejection>,
) -> ApiResult<Json<PlayNextResponse>> {
    let Json(song) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    if song.video_id.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must not be blank".into(),
        ));
    }
    let outcome = app.player.play_next(song).await?;
    Ok(Json(PlayNextResponse {
        id: outcome.id,
        started: outcome.started,
    }))
}

/// Checks a song list from a request body: 1..=500 songs, no blank videoId.
fn check_songs(songs: &[Song]) -> ApiResult<()> {
    if songs.is_empty() || songs.len() > MAX_QUEUE_SONGS {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("songs must hold 1 to {MAX_QUEUE_SONGS} songs"),
        ));
    }
    if songs.iter().any(|s| s.video_id.trim().is_empty()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must not be blank".into(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuePlayBody {
    songs: Vec<Song>,
    start_index: Option<usize>,
    #[serde(default)]
    shuffle: bool,
}

async fn queue_play(
    State(app): State<Services>,
    body: Result<Json<QueuePlayBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    let mut songs = body.songs;
    check_songs(&songs)?;
    if body.shuffle {
        songs.shuffle(&mut rand::rng());
    } else {
        let start = body.start_index.unwrap_or(0);
        if start >= songs.len() {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "startIndex out of range".into(),
            ));
        }
        songs.drain(..start);
    }
    let count = app.player.play_all(songs).await?;
    Ok(Json(json!({ "count": count })))
}

#[derive(Deserialize)]
struct QueueAddBody {
    songs: Vec<Song>,
    at: AddAt,
}

async fn queue_add(
    State(app): State<Services>,
    body: Result<Json<QueueAddBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    check_songs(&body.songs)?;
    let outcome = app.player.add(body.songs, body.at).await?;
    Ok(Json(
        json!({ "count": outcome.count, "started": outcome.started }),
    ))
}

async fn queue_remove(
    State(app): State<Services>,
    Path(entry_id): Path<EntryId>,
) -> ApiResult<StatusCode> {
    if app.player.remove(entry_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no upcoming entry {entry_id} (the playing song can't be removed)"),
        ))
    }
}

#[derive(Deserialize)]
struct QueueMoveBody {
    /// The upcoming entry to land after; `None` (or missing) for the top.
    after: Option<EntryId>,
}

async fn queue_move(
    State(app): State<Services>,
    Path(entry_id): Path<EntryId>,
    body: Result<Json<QueueMoveBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(body) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    if app.player.move_entry(entry_id, body.after).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("entry {entry_id} or the one to move it after isn't upcoming"),
        ))
    }
}

async fn pause(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.pause().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn resume(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.resume().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/offline`: the "keep favorites on the server" status.
async fn offline_get(State(app): State<Services>) -> Json<OfflineStatus> {
    Json(app.offline.status())
}

/// `PUT /api/offline`: switch it on or off (off deletes the saved files); returns the status.
async fn offline_set(
    State(app): State<Services>,
    body: Result<Json<AutoplayBody>, JsonRejection>,
) -> ApiResult<Json<OfflineStatus>> {
    let body = json_body(body)?;
    app.offline.set_enabled(body.enabled).await?;
    Ok(Json(app.offline.status()))
}

#[derive(Deserialize)]
struct AutoplayBody {
    enabled: bool,
}

/// `PUT /api/autoplay`: store the switch, then apply it to the player.
async fn autoplay_set(
    State(app): State<Services>,
    body: Result<Json<AutoplayBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    let db = app.db.clone();
    tokio::task::spawn_blocking(move || set_autoplay_enabled(&db, body.enabled))
        .await
        .map_err(|e| anyhow::anyhow!("autoplay setting task failed: {e}"))??;
    app.player.set_autoplay(body.enabled).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SleepBody {
    minutes: Option<u32>,
    end_of_song: Option<bool>,
}

/// Longest sleep timer, in minutes.
const MAX_SLEEP_MINUTES: u32 = 600;

/// `PUT /api/sleep`: `{"minutes": n}` (1 to 600) or `{"endOfSong": true}`.
async fn sleep_set(
    State(app): State<Services>,
    body: Result<Json<SleepBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    let request = match (body.minutes, body.end_of_song) {
        (Some(minutes), None) if (1..=MAX_SLEEP_MINUTES).contains(&minutes) => {
            SleepRequest::Minutes(minutes)
        }
        (None, Some(true)) => SleepRequest::EndOfSong,
        _ => {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!(
                    "send {{\"minutes\": 1 to {MAX_SLEEP_MINUTES}}} or {{\"endOfSong\": true}}"
                ),
            ));
        }
    };
    app.player.set_sleep(Some(request)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/sleep`: cancel the sleep timer.
async fn sleep_cancel(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.set_sleep(None).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct CrossfadeBody {
    seconds: u32,
}

/// `PUT /api/crossfade`: store the length (0, 3, 6 or 12 s), then apply it to the player.
async fn crossfade_set(
    State(app): State<Services>,
    body: Result<Json<CrossfadeBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    if ![0, 3, 6, 12].contains(&body.seconds) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "seconds must be 0, 3, 6 or 12".into(),
        ));
    }
    let db = app.db.clone();
    let secs = body.seconds;
    tokio::task::spawn_blocking(move || set_crossfade_secs(&db, secs))
        .await
        .map_err(|e| anyhow::anyhow!("crossfade setting task failed: {e}"))??;
    app.player
        .set_crossfade(Duration::from_secs(secs.into()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/equaliser`: store the bass and treble levels (whole dB, -6..=6),
/// then apply them to the song already playing.
async fn equaliser_set(
    State(app): State<Services>,
    body: Result<Json<EqSettings>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let settings = json_body(body)?;
    if !settings.is_valid() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "bass and treble must be whole numbers from -6 to 6".into(),
        ));
    }
    let db = app.db.clone();
    tokio::task::spawn_blocking(move || set_eq_settings(&db, settings))
        .await
        .map_err(|e| anyhow::anyhow!("equaliser setting task failed: {e}"))??;
    app.player.set_equaliser(settings).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RepeatBody {
    mode: Repeat,
}

/// `PUT /api/repeat`: store the mode ("off", "all" or "one"), then apply it to the player.
async fn repeat_set(
    State(app): State<Services>,
    body: Result<Json<RepeatBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let mode = json_body(body)?.mode;
    let db = app.db.clone();
    tokio::task::spawn_blocking(move || set_repeat_mode(&db, mode))
        .await
        .map_err(|e| anyhow::anyhow!("repeat setting task failed: {e}"))??;
    app.player.set_repeat(mode).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SuggestionBody {
    video_id: String,
}

/// `POST /api/autoplay/play`: play one of the current suggestions now.
async fn autoplay_play(
    State(app): State<Services>,
    body: Result<Json<SuggestionBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    if body.video_id.trim().is_empty() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "videoId is blank".into()));
    }
    if app.player.play_suggestion(body.video_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::CONFLICT,
            "that song is no longer suggested".into(),
        ))
    }
}

/// `?entryId=`: act only if that entry is still current (see `docs/api.md`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expected {
    entry_id: Option<EntryId>,
}

/// 204 when it acted or nothing was named; 409 when the named entry has
/// already stopped being current.
fn acted(acted: bool, expected: Option<EntryId>) -> ApiResult<StatusCode> {
    match expected {
        Some(id) if !acted => Err(ApiError(
            StatusCode::CONFLICT,
            format!("entry {id} is no longer playing"),
        )),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}

async fn skip(State(app): State<Services>, Query(q): Query<Expected>) -> ApiResult<StatusCode> {
    acted(app.player.skip(q.entry_id).await?, q.entry_id)
}

async fn previous(State(app): State<Services>, Query(q): Query<Expected>) -> ApiResult<StatusCode> {
    acted(app.player.previous(q.entry_id).await?, q.entry_id)
}

/// `?positionMs=&entryId=`: where to jump in the current song.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeekTo {
    position_ms: u64,
    entry_id: Option<EntryId>,
}

async fn seek(State(app): State<Services>, Query(q): Query<SeekTo>) -> ApiResult<StatusCode> {
    let position = std::time::Duration::from_millis(q.position_ms);
    acted(app.player.seek(position, q.entry_id).await?, q.entry_id)
}

async fn favorites_list(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(&app.offline, app.favorites.list()))
}

async fn favorite_add(
    State(app): State<Services>,
    Path(video_id): Path<String>,
    body: Result<Json<Song>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(song) = body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    if song.video_id.trim().is_empty() || video_id.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must not be blank".into(),
        ));
    }
    if song.video_id != video_id {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId in the body must match the one in the path".into(),
        ));
    }
    app.favorites.add(song)?;
    app.playlists.refresh_metadata();
    Ok(StatusCode::NO_CONTENT)
}

async fn favorite_remove(
    State(app): State<Services>,
    Path(video_id): Path<String>,
) -> ApiResult<StatusCode> {
    if app.favorites.remove(&video_id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("{video_id} is not a favorite"),
        ))
    }
}

/// `GET /api/hidden`: what is hidden, newest first.
async fn hidden_list(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(&app.offline, app.hidden.list()))
}

#[derive(Deserialize)]
struct HideSongBody {
    song: Song,
}

#[derive(Deserialize)]
struct HideArtistBody {
    name: String,
}

/// `POST /api/hidden/songs`: hides a song; skips it when it is playing.
async fn hidden_song_add(
    State(app): State<Services>,
    body: Result<Json<HideSongBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(HideSongBody { song }) =
        body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    if song.video_id.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must not be blank".into(),
        ));
    }
    app.hidden.hide_song(song)?;
    hidden_changed(&app).await
}

/// `POST /api/hidden/artists`: hides an artist; skips the song when it is theirs.
async fn hidden_artist_add(
    State(app): State<Services>,
    body: Result<Json<HideArtistBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(HideArtistBody { name }) =
        body.map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))?;
    if name.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "name must not be blank".into(),
        ));
    }
    app.hidden.hide_artist(&name)?;
    hidden_changed(&app).await
}

/// Updates the suggestions after a hide and skips the current song if it is
/// now hidden. Answers `{"skipped": bool}`.
async fn hidden_changed(app: &Services) -> ApiResult<Json<Value>> {
    let set = app.hidden.snapshot();
    let current = app.player.state().current;
    let skipped = match current {
        Some(entry) if set.hides(&entry.song) => app.player.skip(Some(entry.id)).await?,
        _ => false,
    };
    app.player.refresh_suggestions().await?;
    Ok(Json(json!({ "skipped": skipped })))
}

/// `DELETE /api/hidden/songs/{videoId}`: shows a song again.
async fn hidden_song_remove(
    State(app): State<Services>,
    Path(video_id): Path<String>,
) -> ApiResult<StatusCode> {
    if !app.hidden.unhide_song(&video_id)? {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("{video_id} is not hidden"),
        ));
    }
    app.player.refresh_suggestions().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/hidden/artists/{name}`: shows an artist again.
async fn hidden_artist_remove(
    State(app): State<Services>,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    if !app.hidden.unhide_artist(&name)? {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("{name} is not hidden"),
        ));
    }
    app.player.refresh_suggestions().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn favorites_reorder(
    State(app): State<Services>,
    body: Result<Json<OrderBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    app.favorites.reorder(body.video_ids)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn favorites_shuffle(State(app): State<Services>) -> ApiResult<Json<Value>> {
    match shuffle_favorites(&app).await? {
        0 => Err(ApiError(StatusCode::CONFLICT, "no favorites".into())),
        count => Ok(Json(json!({ "count": count }))),
    }
}

/// Plays the favourites shuffled; 0 when there are none (nothing changes).
pub async fn shuffle_favorites(app: &Services) -> anyhow::Result<usize> {
    let mut songs = app.favorites.list();
    if songs.is_empty() {
        return Ok(0);
    }
    songs.shuffle(&mut rand::rng());
    app.player.play_all(songs).await
}

/// "Play something": the favourites shuffled, else the first Home mix.
/// `false` when there is nothing to play or the mixes can't be fetched.
pub async fn play_something(app: &Services) -> anyhow::Result<bool> {
    if shuffle_favorites(app).await? > 0 {
        return Ok(true);
    }
    let mixes = match crate::mixes::home_mixes(
        app.radio.clone(),
        app.history.clone(),
        app.favorites.list(),
        app.hidden.snapshot(),
    )
    .await
    {
        Ok(mixes) => mixes,
        Err(e) => {
            tracing::warn!("mixes failed: {e:#}");
            return Ok(false);
        }
    };
    match mixes.into_iter().find(|m| !m.songs.is_empty()) {
        Some(mix) => Ok(app.player.play_all(mix.songs).await? > 0),
        None => Ok(false),
    }
}

#[derive(Deserialize)]
struct CreatePlaylistBody {
    name: String,
    #[serde(default)]
    songs: Vec<Song>,
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

#[derive(Deserialize)]
struct SongsBody {
    songs: Vec<Song>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderBody {
    video_ids: Vec<String>,
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> ApiResult<T> {
    body.map(|Json(v)| v)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))
}

async fn playlists_list(State(app): State<Services>) -> Json<Vec<PlaylistSummary>> {
    Json(app.playlists.list())
}

async fn playlist_create(
    State(app): State<Services>,
    body: Result<Json<CreatePlaylistBody>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let body = json_body(body)?;
    if !body.songs.is_empty() {
        check_songs(&body.songs)?;
    }
    let playlist = app.playlists.create(&body.name, body.songs)?;
    Ok((
        StatusCode::CREATED,
        Json(song_payload(&app.offline, playlist)),
    ))
}

async fn playlist_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    app.playlists
        .get(&id)
        .map(|playlist| Json(song_payload(&app.offline, playlist)))
        .ok_or_else(|| PlaylistError::NotFound(id).into())
}

async fn playlist_rename(
    State(app): State<Services>,
    Path(id): Path<String>,
    body: Result<Json<NameBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let body = json_body(body)?;
    Ok(Json(song_payload(
        &app.offline,
        app.playlists.rename(&id, &body.name)?,
    )))
}

async fn playlist_delete(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    app.playlists.delete(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn playlist_add_songs(
    State(app): State<Services>,
    Path(id): Path<String>,
    body: Result<Json<SongsBody>, JsonRejection>,
) -> ApiResult<Json<AddSongsOutcome>> {
    let body = json_body(body)?;
    check_songs(&body.songs)?;
    Ok(Json(app.playlists.add_songs(&id, body.songs)?))
}

async fn playlist_remove_song(
    State(app): State<Services>,
    Path((id, video_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    app.playlists.remove_song(&id, &video_id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn playlist_reorder(
    State(app): State<Services>,
    Path(id): Path<String>,
    body: Result<Json<OrderBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let body = json_body(body)?;
    Ok(Json(song_payload(
        &app.offline,
        app.playlists.reorder(&id, body.video_ids)?,
    )))
}

impl From<SpeakerError> for ApiError {
    fn from(e: SpeakerError) -> Self {
        match e {
            SpeakerError::Rejected(status, message) => ApiError(status, message),
            SpeakerError::Unreachable(message) => ApiError(StatusCode::BAD_GATEWAY, message),
        }
    }
}

fn speaker_control(app: &Services) -> ApiResult<Arc<dyn SpeakerControl>> {
    app.outputs.speakers().ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "no speaker control for this output".into(),
        )
    })
}

/// `GET /api/output`: the output in use and the ones a client may pick.
async fn output_get(State(app): State<Services>) -> Json<OutputView> {
    Json(app.outputs.view())
}

/// `PUT /api/output`: switch the output.
async fn output_put(
    State(app): State<Services>,
    body: Result<Json<OutputChoice>, JsonRejection>,
) -> ApiResult<Json<OutputView>> {
    let choice = json_body(body)?;
    match app.outputs.set(choice).await {
        Ok(view) => Ok(Json(view)),
        Err(SetOutputError::Invalid(message)) => Err(ApiError(StatusCode::BAD_REQUEST, message)),
        Err(SetOutputError::Failed(e)) => {
            tracing::error!("switching the output failed: {e:#}");
            Err(ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "couldn't switch the output".into(),
            ))
        }
    }
}

#[derive(Serialize)]
struct BrowserPlayer {
    url: String,
}

/// `GET /api/browser-player`: where a browser joins nidoo-sound as a speaker.
async fn browser_player(State(app): State<Services>) -> ApiResult<Json<BrowserPlayer>> {
    let url = app.outputs.browser_player().ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "no browser player for this output".into(),
        )
    })?;
    Ok(Json(BrowserPlayer { url }))
}

/// `GET /api/speakers`: the output's speakers with volume and mute.
async fn speakers_list(State(app): State<Services>) -> ApiResult<Json<Vec<Speaker>>> {
    Ok(Json(speaker_control(&app)?.list().await?))
}

/// `PUT /api/speakers/{id}`: set a speaker's volume and/or mute.
async fn speaker_change(
    State(app): State<Services>,
    Path(id): Path<String>,
    body: Result<Json<SpeakerChange>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let control = speaker_control(&app)?;
    if id.is_empty() {
        return Err(ApiError(StatusCode::NOT_FOUND, "unknown speaker".into()));
    }
    let change = json_body(body)?;
    control.set(&id, &change).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/speakers/waiting`: speakers waiting to be allowed.
async fn speakers_waiting(State(app): State<Services>) -> ApiResult<Json<Vec<WaitingSpeaker>>> {
    Ok(Json(speaker_control(&app)?.waiting().await?))
}

/// `POST /api/speakers/{id}/allow`: let a waiting speaker play.
async fn speaker_allow(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    speaker_control(&app)?.allow(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/speakers/{id}`: forget a speaker.
async fn speaker_forget(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    speaker_control(&app)?.forget(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DeviceStreamQuery {
    device: Option<String>,
    #[serde(rename = "fromMs")]
    from_ms: Option<String>,
}

#[derive(Deserialize)]
struct DeviceNextQuery {
    device: Option<String>,
    after: Option<u64>,
}

/// The MP3 bytes of a stream from `offset`, with no length: the server seeks. The body
/// ends when Pinson shuts down, so a device that reads slowly or not at all (a paused
/// Chromecast) doesn't hold up the graceful shutdown.
fn mp3_response(
    app: &Services,
    stream: &crate::output::browser::Stream,
    offset: usize,
) -> Response {
    mp3_body(&app.shutdown, stream, offset)
}

/// `mp3_response` with only the shutdown signal it needs.
fn mp3_body(
    shutdown: &tokio::sync::watch::Sender<bool>,
    stream: &crate::output::browser::Stream,
    offset: usize,
) -> Response {
    use futures_util::StreamExt;
    let mut down = shutdown.subscribe();
    // Also ends if the sender is gone.
    let stop = async move {
        let _ = down.wait_for(|stop| *stop).await;
    };
    let body = stream
        .buf
        .body_from(offset)
        .into_data_stream()
        .take_until(stop);
    (
        [
            (header::CONTENT_TYPE, "audio/mpeg"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(body),
    )
        .into_response()
}

/// `GET /api/device/stream/{generation}?device=<id>&fromMs=<ms>`: the MP3 of the
/// device's current song from `fromMs` (a missing or invalid one means the
/// stream's start).
async fn device_stream(
    State(app): State<Services>,
    Path(generation): Path<u64>,
    Query(q): Query<DeviceStreamQuery>,
) -> ApiResult<Response> {
    let stream = q
        .device
        .filter(|device| valid_device_id(device))
        .and_then(|device| app.devices.stream(&device, generation))
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such stream".into()))?;
    let from_ms = q
        .from_ms
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or_else(|| stream.start.as_millis() as u64);
    let start_ms = stream.start.as_millis() as u64;
    Ok(mp3_response(
        &app,
        &stream,
        byte_offset(from_ms.saturating_sub(start_ms)),
    ))
}

#[derive(Deserialize)]
struct SongStreamQuery {
    #[serde(rename = "fromMs")]
    from_ms: Option<String>,
}

/// The `N` of a `Range: bytes=N-` header; any other range is ignored.
fn open_range_start(headers: &axum::http::HeaderMap) -> Option<usize> {
    let v = headers.get(header::RANGE)?.to_str().ok()?;
    v.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok()
}

/// `GET /api/cast/stream/{generation}?fromMs=<ms>` and
/// `GET /api/upnp/stream/{generation}/song.mp3?fromMs=<ms>`: the MP3 of the renderer's
/// current song from `fromMs`. Once the song is fully encoded it sends `Accept-Ranges:
/// bytes` and answers `Range: bytes=N-` with `206` (or `416` past the end), because the
/// device may seek inside what it was sent. While the song is still encoding, `Range`
/// is ignored and the answer is a `200` from `fromMs`: its length isn't known yet, and
/// encoding is usually far ahead of what the device has read. Every `200` and `206` also
/// carries the DLNA headers, and a `200` of a fully encoded song its `Content-Length`.
async fn song_stream(
    State(app): State<Services>,
    Path(generation): Path<u64>,
    Query(q): Query<SongStreamQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    let stream = app
        .streams
        .get(generation)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such stream".into()))?;
    let start_ms = stream.start.as_millis() as u64;
    let from_ms = q
        .from_ms
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(start_ms);
    let offset = byte_offset(from_ms.saturating_sub(start_ms));
    // Read once: the body and its DLNA flags must agree even if encoding ends right now.
    let done = stream.buf.is_done();
    Ok(song_reply(&app.shutdown, &stream, offset, &headers, done))
}

/// The answer of `song_stream` for a stream that was (`done`) or wasn't fully encoded.
fn song_reply(
    shutdown: &tokio::sync::watch::Sender<bool>,
    stream: &crate::output::browser::Stream,
    offset: usize,
    headers: &axum::http::HeaderMap,
    done: bool,
) -> Response {
    let mut res = song_response(shutdown, stream, offset, headers, done);
    if matches!(res.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        let h = res.headers_mut();
        h.insert(
            "transferMode.dlna.org",
            axum::http::HeaderValue::from_static("Streaming"),
        );
        h.insert(
            "contentFeatures.dlna.org",
            axum::http::HeaderValue::from_static(if done {
                "DLNA.ORG_PN=MP3;DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
            } else {
                "DLNA.ORG_PN=MP3;DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
            }),
        );
    }
    res
}

/// The answer of `song_stream` before the DLNA headers.
fn song_response(
    shutdown: &tokio::sync::watch::Sender<bool>,
    stream: &crate::output::browser::Stream,
    offset: usize,
    headers: &axum::http::HeaderMap,
    done: bool,
) -> Response {
    if !done {
        return mp3_body(shutdown, stream, offset);
    }
    let bytes = stream.buf.snapshot();
    let body = bytes.get(offset..).unwrap_or_default();
    let len = body.len();
    if let Some(n) = open_range_start(headers) {
        if n >= len {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (header::ACCEPT_RANGES, "bytes".to_string()),
                    (header::CONTENT_RANGE, format!("bytes */{len}")),
                ],
            )
                .into_response();
        }
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, "audio/mpeg".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::ACCEPT_RANGES, "bytes".to_string()),
                (
                    header::CONTENT_RANGE,
                    format!("bytes {n}-{}/{len}", len - 1),
                ),
                (header::CONTENT_LENGTH, (len - n).to_string()),
            ],
            body[n..].to_vec(),
        )
            .into_response();
    }
    let mut res = mp3_body(shutdown, stream, offset);
    res.headers_mut().insert(
        header::ACCEPT_RANGES,
        axum::http::HeaderValue::from_static("bytes"),
    );
    res.headers_mut()
        .insert(header::CONTENT_LENGTH, axum::http::HeaderValue::from(len));
    res
}

/// `GET /api/device/next?device=<id>&after=<generation>`: the stream after
/// `after` (default: the one last served to the device), from its start, or `204` when nothing follows.
async fn device_next(State(app): State<Services>, Query(q): Query<DeviceNextQuery>) -> Response {
    let Some(device) = q.device.filter(|device| valid_device_id(device)) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let next = match q.after {
        Some(after) => app.devices.next(&device, after).await,
        None => app.devices.next_after_served(&device).await,
    };
    match next {
        Some(stream) => mp3_response(&app, &stream, 0),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// `GET /stream.mp3`: the Stream URL output's endless MP3, from now on.
async fn stream_mp3(State(app): State<Services>) -> ApiResult<Response> {
    use axum::body::Body;
    use tokio::sync::broadcast::error::RecvError;
    let rx = app
        .outputs
        .stream()
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "Stream URL isn't the current output".into(),
            )
        })?
        .subscribe();
    let down = app.shutdown.subscribe();
    let chunks = futures_util::stream::unfold((rx, down), |(mut rx, mut down)| async move {
        loop {
            tokio::select! {
                got = rx.recv() => match got {
                    Ok(chunk) => {
                        return Some((Ok::<_, std::convert::Infallible>(chunk), (rx, down)));
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return None,
                },
                // Also ends if the sender is gone.
                _ = async { let _ = down.wait_for(|stop| *stop).await; } => return None,
            }
        }
    });
    Ok((
        [
            (header::CONTENT_TYPE, "audio/mpeg"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

async fn ws(State(app): State<Services>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| ws_session(socket, app))
}

/// `{"type": "youtube", "broken": {"error", "since"} | null}`.
fn youtube_message(broken: &Option<crate::health::Broken>) -> Message {
    let value = json!({ "type": "youtube", "broken": broken });
    Message::Text(value.to_string().into())
}

/// `{"type": "playlists", "playlists": [...]}`.
fn playlists_message(playlists: &[PlaylistSummary]) -> Message {
    let value = json!({ "type": "playlists", "playlists": playlists });
    Message::Text(value.to_string().into())
}

/// `{"type": "output", ...OutputView}`.
fn output_message(view: &OutputView) -> Message {
    let mut value = serde_json::to_value(view).expect("output view serializes");
    if let Value::Object(map) = &mut value {
        map.insert("type".into(), "output".into());
    }
    Message::Text(value.to_string().into())
}

/// `{"type": "favorites", "songs": [...]}`.
fn favorites_message(songs: &[Song], offline: &Offline) -> Message {
    let value = json!({ "type": "favorites", "songs": song_payload(offline, songs) });
    Message::Text(value.to_string().into())
}

/// `{"type": "state", ...StateView}`, computed at send time.
fn state_message(state: &PlayerState, offline: &Offline, initial: bool) -> Message {
    let mut value = song_payload(offline, state.view(Instant::now()));
    value["type"] = "state".into();
    if initial {
        value["localVideoIds"] = json!(offline.local_video_ids());
        value["build"] = json!(crate::build_info::info());
    }
    Message::Text(value.to_string().into())
}

/// What a browser tab sends over the WebSocket.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "hello", rename_all = "camelCase")]
    Hello {
        device_id: String,
        #[serde(default)]
        name: String,
        loaded: Option<LoadedWire>,
    },
    #[serde(rename = "device.position", rename_all = "camelCase")]
    Position { generation: u64, position_ms: u64 },
    #[serde(rename = "device.failed")]
    Failed { generation: u64, reason: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedWire {
    generation: Option<u64>,
    position_ms: u64,
    playing: bool,
}

/// A tab that said hello: its id, the session guard, and its commands.
struct Connected {
    id: String,
    _guard: SessionGuard,
    commands: tokio::sync::mpsc::UnboundedReceiver<DeviceCommand>,
}

/// The next command for the tab; never ready while there is no tab.
async fn next_command(device: &mut Option<Connected>) -> Option<DeviceCommand> {
    match device {
        Some(c) => c.commands.recv().await,
        None => std::future::pending().await,
    }
}

/// Acts on a text message from the client; anything unknown is ignored.
fn client_message(text: &str, devices: &DeviceHub, device: &mut Option<Connected>) {
    let Ok(msg) = serde_json::from_str::<ClientMessage>(text) else {
        return;
    };
    match msg {
        ClientMessage::Hello {
            device_id,
            name,
            loaded,
        } => {
            if !valid_device_id(&device_id) {
                return;
            }
            let (guard, commands) = devices.connect(Hello {
                device_id: device_id.clone(),
                name,
                loaded: loaded.map(|l| Loaded {
                    generation: l.generation,
                    position_ms: l.position_ms,
                    playing: l.playing,
                }),
            });
            // A second hello replaces the first session (the old guard drops here).
            *device = Some(Connected {
                id: device_id,
                _guard: guard,
                commands,
            });
        }
        ClientMessage::Position {
            generation,
            position_ms,
        } => {
            if let Some(c) = device {
                devices.report(
                    &c.id,
                    DeviceReport::Position {
                        generation,
                        position_ms,
                    },
                );
            }
        }
        ClientMessage::Failed { generation, reason } => {
            if let Some(c) = device {
                devices.report(&c.id, DeviceReport::Failed { generation, reason });
            }
        }
    }
}

async fn ws_session(mut socket: WebSocket, app: Services) {
    let Services {
        player,
        favorites,
        playlists,
        outputs,
        devices,
        offline,
        health,
        ..
    } = app;
    let mut device: Option<Connected> = None;
    let mut youtube = health.subscribe_broken();
    let mut states = player.subscribe();
    let mut favs = favorites.subscribe();
    let mut lists = playlists.subscribe();
    let mut output_changes = outputs.subscribe();
    let mut local_changes = offline.subscribe_local();
    let mut notices = player.notices();
    let first = state_message(&states.borrow_and_update().clone(), &offline, true);
    if socket.send(first).await.is_err() {
        return;
    }
    let first_favorites = favorites_message(&favs.borrow_and_update(), &offline);
    if socket.send(first_favorites).await.is_err() {
        return;
    }
    let first_playlists = playlists_message(&lists.borrow_and_update());
    if socket.send(first_playlists).await.is_err() {
        return;
    }
    let first_output = output_message(&output_changes.borrow_and_update());
    if socket.send(first_output).await.is_err() {
        return;
    }
    // Only while broken: a tab starts out assuming YouTube works.
    let broken = youtube.borrow_and_update().clone();
    if broken.is_some() && socket.send(youtube_message(&broken)).await.is_err() {
        return;
    }
    loop {
        let msg = tokio::select! {
            changed = states.changed() => {
                if changed.is_err() {
                    break;
                }
                let state = states.borrow_and_update().clone();
                state_message(&state, &offline, false)
            }
            changed = favs.changed() => {
                if changed.is_err() {
                    break;
                }
                favorites_message(&favs.borrow_and_update(), &offline)
            }
            changed = lists.changed() => {
                if changed.is_err() {
                    break;
                }
                playlists_message(&lists.borrow_and_update())
            }
            changed = output_changes.changed() => {
                if changed.is_err() {
                    break;
                }
                output_message(&output_changes.borrow_and_update())
            }
            changed = youtube.changed() => {
                if changed.is_err() {
                    break;
                }
                youtube_message(&youtube.borrow_and_update().clone())
            }
            changed = local_changes.changed() => {
                if changed.is_err() {
                    break;
                }
                let value = json!({ "type": "offline", "localVideoIds": offline.local_video_ids() });
                Message::Text(value.to_string().into())
            }
            notice = notices.recv() => match notice {
                Ok(n) => Message::Text(serde_json::to_string(&n).expect("notice serializes").into()),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            command = next_command(&mut device) => match command {
                Some(c) => Message::Text(serde_json::to_string(&c).expect("command serializes").into()),
                None => {
                    device = None;
                    continue;
                }
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(Message::Text(text))) => {
                    client_message(&text, &devices, &mut device);
                    continue;
                }
                Some(Ok(_)) => continue, // ignore pings and binary
            },
        };
        if socket.send(msg).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn animated_artwork_matches_single_suffix_only() {
        assert!(super::matching_album("JUMP", "JUMP - Single"));
        assert!(super::matching_album("JUMP - Single", "jump"));
        assert!(super::matching_album("Été", "ÉTÉ - Single"));
        assert!(!super::matching_album("JUMP", "JUMP - Deluxe"));
        assert!(!super::matching_album("JUMP", "JUMPING - Single"));
        assert!(!super::matching_album("", " - Single"));
    }

    use std::time::Duration;

    use super::*;
    use crate::output::browser::{Stream, StreamBuf};

    #[tokio::test]
    async fn song_reply_flags_follow_the_done_it_was_given() {
        let buf = StreamBuf::new();
        buf.push(&[1, 2, 3, 4]);
        buf.finish();
        let stream = Stream::new(1, Duration::ZERO, buf, tokio::spawn(async { Ok(()) }));
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let headers = axum::http::HeaderMap::new();
        let features = |r: &Response| {
            r.headers()["contentfeatures.dlna.org"]
                .to_str()
                .unwrap()
                .to_string()
        };
        // Encoding ended after `done` was read: still the "encoding" answer, consistently.
        let res = song_reply(&shutdown, &stream, 0, &headers, false);
        assert!(features(&res).contains("DLNA.ORG_OP=00"));
        assert!(res.headers().get(header::CONTENT_LENGTH).is_none());
        assert!(res.headers().get(header::ACCEPT_RANGES).is_none());
        let res = song_reply(&shutdown, &stream, 0, &headers, true);
        assert!(features(&res).contains("DLNA.ORG_OP=01"));
        assert_eq!(res.headers()[header::CONTENT_LENGTH], "4");
    }
}
