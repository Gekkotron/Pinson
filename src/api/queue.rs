//! Player state and queue routes.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{ApiError, ApiResult, MAX_QUEUE_SONGS, Services, song_payload};
use crate::queue::{AddAt, EntryId};
use crate::song::Song;

pub(super) async fn state(State(app): State<Services>) -> Json<Value> {
    Json(song_payload(
        &app.offline,
        app.player.state().view(Instant::now()),
    ))
}

#[derive(Serialize)]
pub(super) struct PlayNextResponse {
    id: EntryId,
    started: bool,
}

pub(super) async fn queue_next(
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
pub(super) fn check_songs(songs: &[Song]) -> ApiResult<()> {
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
pub(super) struct QueuePlayBody {
    songs: Vec<Song>,
    start_index: Option<usize>,
    #[serde(default)]
    shuffle: bool,
}

pub(super) async fn queue_play(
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
pub(super) struct QueueAddBody {
    songs: Vec<Song>,
    at: AddAt,
}

pub(super) async fn queue_add(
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

pub(super) async fn queue_remove(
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
pub(super) struct QueueMoveBody {
    /// The upcoming entry to land after; `None` (or missing) for the top.
    after: Option<EntryId>,
}

pub(super) async fn queue_move(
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
