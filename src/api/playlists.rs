//! Playlist routes.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use super::queue::check_songs;
use super::{ApiResult, Services, json_body, song_payload};
use crate::playlists::{AddSongsOutcome, PlaylistError, PlaylistSummary};
use crate::song::Song;

#[derive(Deserialize)]
pub(super) struct CreatePlaylistBody {
    name: String,
    #[serde(default)]
    songs: Vec<Song>,
}

#[derive(Deserialize)]
pub(super) struct NameBody {
    name: String,
}

#[derive(Deserialize)]
pub(super) struct SongsBody {
    songs: Vec<Song>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrderBody {
    pub(super) video_ids: Vec<String>,
}

pub(super) async fn playlists_list(State(app): State<Services>) -> Json<Vec<PlaylistSummary>> {
    Json(app.playlists.list())
}

pub(super) async fn playlist_create(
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

pub(super) async fn playlist_get(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    app.playlists
        .get(&id)
        .map(|playlist| Json(song_payload(&app.offline, playlist)))
        .ok_or_else(|| PlaylistError::NotFound(id).into())
}

pub(super) async fn playlist_rename(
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

pub(super) async fn playlist_delete(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    app.playlists.delete(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn playlist_add_songs(
    State(app): State<Services>,
    Path(id): Path<String>,
    body: Result<Json<SongsBody>, JsonRejection>,
) -> ApiResult<Json<AddSongsOutcome>> {
    let body = json_body(body)?;
    check_songs(&body.songs)?;
    Ok(Json(app.playlists.add_songs(&id, body.songs)?))
}

pub(super) async fn playlist_remove_song(
    State(app): State<Services>,
    Path((id, video_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    app.playlists.remove_song(&id, &video_id)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn playlist_reorder(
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
