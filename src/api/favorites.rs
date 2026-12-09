//! Favorites and hidden songs/artists routes.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rand::seq::SliceRandom;
use serde::Deserialize;
use serde_json::{Value, json};

use super::playlists::OrderBody;
use super::{ApiError, ApiResult, Services, json_body, song_payload};
use crate::song::Song;

pub(super) async fn favorites_list(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(&app.offline, app.favorites.list()))
}

pub(super) async fn favorite_add(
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

pub(super) async fn favorite_remove(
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
pub(super) async fn hidden_list(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(&app.offline, app.hidden.list()))
}

#[derive(Deserialize)]
pub(super) struct HideSongBody {
    song: Song,
}

#[derive(Deserialize)]
pub(super) struct HideArtistBody {
    name: String,
}

/// `POST /api/hidden/songs`: hides a song; skips it when it is playing.
pub(super) async fn hidden_song_add(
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
pub(super) async fn hidden_artist_add(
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
pub(super) async fn hidden_song_remove(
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
pub(super) async fn hidden_artist_remove(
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

pub(super) async fn favorites_reorder(
    State(app): State<Services>,
    body: Result<Json<OrderBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let body = json_body(body)?;
    app.favorites.reorder(body.video_ids)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn favorites_shuffle(State(app): State<Services>) -> ApiResult<Json<Value>> {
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
