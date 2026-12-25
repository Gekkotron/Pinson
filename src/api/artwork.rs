//! Cover art and lyrics routes.

use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, Services, check_video_id, json_body};
use crate::artwork::ArtworkError;
use crate::lyrics::{Lyrics, LyricsQuery, SourceList, SourcesUpdate};

#[derive(Deserialize)]
pub(super) struct ArtworkParams {
    url: Option<String>,
    size: Option<u32>,
}

pub(super) async fn artwork(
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
pub(super) struct AnimatedArtworkParams {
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
pub(super) async fn animated_artwork(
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

pub(super) async fn artwork_color(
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
pub(super) struct LyricsParams {
    video_id: Option<String>,
    title: Option<String>,
    artists: Option<String>,
    album: Option<String>,
    /// Text, so a bad value answers a JSON error instead of axum's plain text.
    duration_secs: Option<String>,
}

/// `GET /api/lyrics`: synced or plain lyrics of a song.
pub(super) async fn lyrics(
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
    let video_id = required(p.video_id, "videoId")?;
    check_video_id(&video_id)?;
    let query = LyricsQuery {
        video_id,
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

/// `GET /api/lyrics/sources`: the lyrics sources in the order they are asked.
pub(super) async fn lyrics_sources(State(app): State<Services>) -> Json<SourceList> {
    Json(app.lyrics.sources())
}

/// `PUT /api/lyrics/sources`: save the order, the switches and "Prefer word-by-word", and forget
/// the lyrics remembered under the old ones. Answers the new list.
pub(super) async fn lyrics_sources_set(
    State(app): State<Services>,
    body: Result<Json<SourcesUpdate>, JsonRejection>,
) -> ApiResult<Json<SourceList>> {
    let update = json_body(body)?;
    app.lyrics
        .check_sources(&update)
        .map_err(|why| ApiError(StatusCode::BAD_REQUEST, why))?;
    let lyrics = app.lyrics.clone();
    let list = tokio::task::spawn_blocking(move || lyrics.save_sources(&update))
        .await
        .map_err(|e| anyhow::anyhow!("lyrics sources task failed: {e}"))??;
    Ok(Json(list))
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
}
