//! Audio stream routes for browser players, Cast and UPnP renderers.

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::{ApiError, ApiResult, Services};
use crate::output::browser::byte_offset;
use crate::output::valid_device_id;

#[derive(Deserialize)]
pub(super) struct DeviceStreamQuery {
    device: Option<String>,
    #[serde(rename = "fromMs")]
    from_ms: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DeviceNextQuery {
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
pub(super) async fn device_stream(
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
pub(super) struct SongStreamQuery {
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
pub(super) async fn song_stream(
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
pub(super) async fn device_next(
    State(app): State<Services>,
    Query(q): Query<DeviceNextQuery>,
) -> Response {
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
pub(super) async fn stream_mp3(State(app): State<Services>) -> ApiResult<Response> {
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

#[cfg(test)]
mod tests {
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
