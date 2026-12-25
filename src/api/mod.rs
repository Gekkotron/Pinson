//! HTTP API and WebSocket (see `docs/api.md`).

mod artwork;
mod backup;
mod favorites;
mod guard;
mod health;
mod library;
mod outputs;
mod player;
mod playlists;
mod queue;
mod search;
mod streams;
mod ws;

pub use favorites::{play_something, shuffle_favorites};
pub use guard::AllowedHosts;
pub use search::SUGGEST_TIMEOUT;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Value, json};

use crate::artwork::ArtworkProxy;
use crate::catalog::Catalog;
use crate::cover_color::CoverColors;
use crate::db::Db;
use crate::favorites::{Favorites, FavoritesOrderError};
use crate::follows::Follows;
use crate::hidden::Hidden;
use crate::history::History;
use crate::lyrics::LyricsService;
use crate::moods::Moods;
use crate::offline::Offline;
use crate::output::Outputs;
use crate::output::browser::DeviceHub;
use crate::output::renderer::SongStreams;
use crate::player::PlayerHandle;
use crate::playlists::{PlaylistError, Playlists};
use crate::radio::Radio;
use crate::search::Searcher;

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
    /// Host names the API answers besides addresses, `localhost` and `.local` names
    /// (`MUSIC_ALLOWED_HOSTS` and the host of `MUSIC_PUBLIC_URL`).
    pub allowed_hosts: AllowedHosts,
}

/// Every route here refuses cross-site requests (see `guard`); `/mcp` has its own
/// check and the web page's static files need none.
pub fn router(services: Services) -> Router {
    let allowed_hosts = services.allowed_hosts.clone();
    Router::new()
        // Search
        .route("/api/search", get(search::search))
        .route("/api/search/suggestions", get(search::search_suggestions))
        .route("/api/search/lyrics", get(search::search_lyrics))
        .route(
            "/api/search/history",
            get(search::search_history_list)
                .post(search::search_history_add)
                .delete(search::search_history_clear),
        )
        .route(
            "/api/search/history/{query}",
            delete(search::search_history_remove),
        )
        // Library: albums, artists, follows, history, stats, Home rows
        .route("/api/albums/{id}", get(library::album_get))
        .route("/api/artists/lookup", get(library::artist_lookup))
        .route("/api/artists/{id}", get(library::artist_get))
        .route("/api/ytplaylists/{id}", get(library::ytplaylist_get))
        .route("/api/history", get(library::history_list))
        .route("/api/stats", get(library::stats_get))
        .route("/api/follows", get(library::follows_list))
        .route("/api/follows/releases", get(library::follows_releases))
        .route(
            "/api/follows/{artist_id}",
            put(library::follow_put).delete(library::follow_delete),
        )
        .route("/api/moments", get(library::moments_get))
        .route("/api/mixes", get(library::mixes_list))
        .route("/api/mixes/{id}", get(library::mix_get))
        .route("/api/smart", get(library::smart_list))
        .route("/api/smart/{id}", get(library::smart_get))
        // Backup
        .route("/api/backup", get(backup::backup_get))
        .route(
            "/api/backup/restore",
            post(backup::backup_restore).layer(DefaultBodyLimit::max(MAX_BACKUP_BYTES)),
        )
        // Health
        .route("/healthz", get(crate::healthz::healthz))
        .route("/api/health", get(health::health_get))
        .route("/api/health/check", post(health::health_check))
        .route("/api/health/yt-dlp/update", post(health::health_update))
        // Artwork and lyrics
        .route("/api/artwork", get(artwork::artwork))
        .route("/api/artwork/color", get(artwork::artwork_color))
        .route("/api/artwork/animated", get(artwork::animated_artwork))
        .route("/api/lyrics", get(artwork::lyrics))
        .route(
            "/api/lyrics/sources",
            get(artwork::lyrics_sources).put(artwork::lyrics_sources_set),
        )
        // State and queue
        .route("/api/state", get(queue::state))
        .route("/api/queue/next", post(queue::queue_next))
        .route("/api/queue/play", post(queue::queue_play))
        .route("/api/queue/add", post(queue::queue_add))
        .route("/api/queue/{entry_id}", delete(queue::queue_remove))
        .route("/api/queue/{entry_id}/move", post(queue::queue_move))
        // Playback control and settings
        .route("/api/player/pause", post(player::pause))
        .route("/api/player/resume", post(player::resume))
        .route("/api/player/skip", post(player::skip))
        .route("/api/player/previous", post(player::previous))
        .route("/api/player/seek", post(player::seek))
        .route("/api/autoplay", put(player::autoplay_set))
        .route("/api/autoplay/play", post(player::autoplay_play))
        .route(
            "/api/sleep",
            put(player::sleep_set).delete(player::sleep_cancel),
        )
        .route("/api/crossfade", put(player::crossfade_set))
        .route("/api/equaliser", put(player::equaliser_set))
        .route("/api/repeat", put(player::repeat_set))
        .route(
            "/api/offline",
            get(player::offline_get).put(player::offline_set),
        )
        // Favorites and hidden
        .route("/api/favorites", get(favorites::favorites_list))
        .route("/api/favorites/shuffle", post(favorites::favorites_shuffle))
        .route("/api/favorites/order", put(favorites::favorites_reorder))
        .route(
            "/api/favorites/{video_id}",
            put(favorites::favorite_add).delete(favorites::favorite_remove),
        )
        .route("/api/hidden", get(favorites::hidden_list))
        .route("/api/hidden/songs", post(favorites::hidden_song_add))
        .route(
            "/api/hidden/songs/{video_id}",
            delete(favorites::hidden_song_remove),
        )
        .route("/api/hidden/artists", post(favorites::hidden_artist_add))
        .route(
            "/api/hidden/artists/{name}",
            delete(favorites::hidden_artist_remove),
        )
        // Playlists
        .route(
            "/api/playlists",
            get(playlists::playlists_list).post(playlists::playlist_create),
        )
        .route(
            "/api/playlists/{id}",
            get(playlists::playlist_get)
                .patch(playlists::playlist_rename)
                .delete(playlists::playlist_delete),
        )
        .route(
            "/api/playlists/{id}/songs",
            post(playlists::playlist_add_songs),
        )
        .route(
            "/api/playlists/{id}/songs/{video_id}",
            delete(playlists::playlist_remove_song),
        )
        .route(
            "/api/playlists/{id}/order",
            put(playlists::playlist_reorder),
        )
        // Outputs and speakers
        .route(
            "/api/output",
            get(outputs::output_get).put(outputs::output_put),
        )
        .route("/api/speakers", get(outputs::speakers_list))
        .route("/api/speakers/waiting", get(outputs::speakers_waiting))
        .route("/api/speakers/{id}/allow", post(outputs::speaker_allow))
        .route(
            "/api/speakers/{id}",
            put(outputs::speaker_change).delete(outputs::speaker_forget),
        )
        .route("/api/browser-player", get(outputs::browser_player))
        // Audio streams
        .route(
            "/api/device/stream/{generation}",
            get(streams::device_stream),
        )
        .route("/api/device/next", get(streams::device_next))
        .route("/api/cast/stream/{generation}", get(streams::song_stream))
        .route(
            "/api/upnp/stream/{generation}/song.mp3",
            get(streams::song_stream),
        )
        .route("/stream.mp3", get(streams::stream_mp3))
        // WebSocket
        .route("/api/ws", get(ws::ws))
        .with_state(services)
        .layer(axum::middleware::from_fn_with_state(
            allowed_hosts,
            guard::refuse_cross_site,
        ))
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

/// 400 unless `id` is a YouTube video id (see `song::valid_video_id`): ids
/// end up in a yt-dlp URL, so `&`, `#`, `/`, spaces or odd lengths are refused.
fn check_video_id(id: &str) -> ApiResult<()> {
    if id.trim().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must not be blank".into(),
        ));
    }
    if !crate::song::valid_video_id(id) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "videoId must be a YouTube video id (11 letters, digits, - or _)".into(),
        ));
    }
    Ok(())
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> ApiResult<T> {
    body.map(|Json(v)| v)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.body_text()))
}
