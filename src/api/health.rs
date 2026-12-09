//! Health report, playback check and yt-dlp update routes.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::{ApiError, Services};

/// `GET /api/health`: versions, the last playback check, the yt-dlp update state and
/// the recent problems.
pub(super) async fn health_get(State(app): State<Services>) -> Json<crate::health::Report> {
    let output = app
        .outputs
        .view()
        .current
        .map(|c| crate::health::OutputSummary {
            name: c.info.name,
            kind: json!(c.info.kind).as_str().unwrap_or_default().to_owned(),
        });
    Json(app.health.report(output, app.offline.storage()).await)
}

/// `POST /api/health/check`: resolves one song with yt-dlp and answers the result.
pub(super) async fn health_check(State(app): State<Services>) -> Json<crate::health::CheckResult> {
    Json(app.health.check(&app.history).await)
}

/// `POST /api/health/yt-dlp/update`: starts an update (202), or 409 if one is running.
pub(super) async fn health_update(State(app): State<Services>) -> Response {
    match app.health.ytdlp().start_update() {
        Ok(state) => (StatusCode::ACCEPTED, Json(state)).into_response(),
        Err(_) => ApiError(
            StatusCode::CONFLICT,
            "a yt-dlp update is already running".into(),
        )
        .into_response(),
    }
}
