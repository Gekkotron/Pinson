//! Output and speaker routes.

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Serialize;

use super::{ApiError, ApiResult, Services, json_body};
use crate::output::{OutputChoice, OutputView, SetOutputError};
use crate::speakers::{Speaker, SpeakerChange, SpeakerControl, SpeakerError, WaitingSpeaker};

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
pub(super) async fn output_get(State(app): State<Services>) -> Json<OutputView> {
    Json(app.outputs.view())
}

/// `PUT /api/output`: switch the output.
pub(super) async fn output_put(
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
pub(super) struct BrowserPlayer {
    url: String,
}

/// `GET /api/browser-player`: where a browser joins nidoo-sound as a speaker.
pub(super) async fn browser_player(State(app): State<Services>) -> ApiResult<Json<BrowserPlayer>> {
    let url = app.outputs.browser_player().ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "no browser player for this output".into(),
        )
    })?;
    Ok(Json(BrowserPlayer { url }))
}

/// `GET /api/speakers`: the output's speakers with volume and mute.
pub(super) async fn speakers_list(State(app): State<Services>) -> ApiResult<Json<Vec<Speaker>>> {
    Ok(Json(speaker_control(&app)?.list().await?))
}

/// `PUT /api/speakers/{id}`: set a speaker's volume and/or mute.
pub(super) async fn speaker_change(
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
pub(super) async fn speakers_waiting(
    State(app): State<Services>,
) -> ApiResult<Json<Vec<WaitingSpeaker>>> {
    Ok(Json(speaker_control(&app)?.waiting().await?))
}

/// `POST /api/speakers/{id}/allow`: let a waiting speaker play.
pub(super) async fn speaker_allow(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    speaker_control(&app)?.allow(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/speakers/{id}`: forget a speaker.
pub(super) async fn speaker_forget(
    State(app): State<Services>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    speaker_control(&app)?.forget(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
