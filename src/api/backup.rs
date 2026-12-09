//! Backup download and restore routes.

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::{ApiError, ApiResult, MAX_BACKUP_BYTES, Services};
use crate::backup::{Backup, RestoreError, RestoreReport};

pub(super) async fn backup_get(State(app): State<Services>) -> ApiResult<Response> {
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

pub(super) async fn backup_restore(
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
