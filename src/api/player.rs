//! Playback control and playback setting routes.

use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::Deserialize;

use super::{ApiError, ApiResult, Services, json_body};
use crate::autoplay::{Repeat, set_autoplay_enabled, set_crossfade_secs, set_repeat_mode};
use crate::equaliser::{EqSettings, set_eq_settings};
use crate::offline::OfflineStatus;
use crate::player::SleepRequest;
use crate::queue::EntryId;

pub(super) async fn pause(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.pause().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn resume(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.resume().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/offline`: the "keep favorites on the server" status.
pub(super) async fn offline_get(State(app): State<Services>) -> Json<OfflineStatus> {
    Json(app.offline.status())
}

/// `PUT /api/offline`: switch it on or off (off deletes the saved files); returns the status.
pub(super) async fn offline_set(
    State(app): State<Services>,
    body: Result<Json<AutoplayBody>, JsonRejection>,
) -> ApiResult<Json<OfflineStatus>> {
    let body = json_body(body)?;
    app.offline.set_enabled(body.enabled).await?;
    Ok(Json(app.offline.status()))
}

#[derive(Deserialize)]
pub(super) struct AutoplayBody {
    enabled: bool,
}

/// `PUT /api/autoplay`: store the switch, then apply it to the player.
pub(super) async fn autoplay_set(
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
pub(super) struct SleepBody {
    minutes: Option<u32>,
    end_of_song: Option<bool>,
}

/// Longest sleep timer, in minutes.
const MAX_SLEEP_MINUTES: u32 = 600;

/// `PUT /api/sleep`: `{"minutes": n}` (1 to 600) or `{"endOfSong": true}`.
pub(super) async fn sleep_set(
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
pub(super) async fn sleep_cancel(State(app): State<Services>) -> ApiResult<StatusCode> {
    app.player.set_sleep(None).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct CrossfadeBody {
    seconds: u32,
}

/// `PUT /api/crossfade`: store the length (0, 3, 6 or 12 s), then apply it to the player.
pub(super) async fn crossfade_set(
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
pub(super) async fn equaliser_set(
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
pub(super) struct RepeatBody {
    mode: Repeat,
}

/// `PUT /api/repeat`: store the mode ("off", "all" or "one"), then apply it to the player.
pub(super) async fn repeat_set(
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
pub(super) struct SuggestionBody {
    video_id: String,
}

/// `POST /api/autoplay/play`: play one of the current suggestions now.
pub(super) async fn autoplay_play(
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
pub(super) struct Expected {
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

pub(super) async fn skip(
    State(app): State<Services>,
    Query(q): Query<Expected>,
) -> ApiResult<StatusCode> {
    acted(app.player.skip(q.entry_id).await?, q.entry_id)
}

pub(super) async fn previous(
    State(app): State<Services>,
    Query(q): Query<Expected>,
) -> ApiResult<StatusCode> {
    acted(app.player.previous(q.entry_id).await?, q.entry_id)
}

/// `?positionMs=&entryId=`: where to jump in the current song.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SeekTo {
    position_ms: u64,
    entry_id: Option<EntryId>,
}

pub(super) async fn seek(
    State(app): State<Services>,
    Query(q): Query<SeekTo>,
) -> ApiResult<StatusCode> {
    let position = std::time::Duration::from_millis(q.position_ms);
    acted(app.player.seek(position, q.entry_id).await?, q.entry_id)
}
