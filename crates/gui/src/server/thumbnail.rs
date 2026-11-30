//! `GET /thumbnail?path=/absolute/path` — a poster-frame PNG for a video or
//! GIF file, for the `file`/`metarecord-list` thumbnail grids. Videos must
//! never be served to an `<img>` directly (WebKit would decode the whole file
//! and crash), and a GIF served raw would animate in the grid; this returns a
//! small still PNG extracted with `ffmpeg`, cached inside the file's
//! repository (`<repo>/.metafolder/internal/thumbnails`).
//!
//! The owning repository is resolved from the daemon's `GET /repos` (root +
//! `internal_dir`), the authority on repository layout — no filesystem walk.
//! A file inside no repository gets no thumbnail (the panel falls back to a
//! glyph) and nothing is written. Any non-2xx maps the failure to a plain
//! status the panel's `<img>` `onerror` treats as "show a glyph".

use super::ServerState;
use crate::daemon_proxy::DaemonProxy;
use crate::thumbnails::{self, ThumbError};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::PathBuf;
use std::time::Duration;

#[derive(serde::Deserialize)]
pub struct Params {
    path: Option<String>,
    /// The path's bytes in hex, for one that is not text (`fs_path::from_query`).
    path_bytes: Option<String>,
}

pub async fn serve(State(state): State<ServerState>, Query(params): Query<Params>) -> Response {
    // The panels hand back the handle they were given, so the exact bytes
    // come back here (doc "Tree names").
    let Some(path) =
        crate::fs_path::from_query(params.path.as_deref(), params.path_bytes.as_deref())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    // Resolve the file's repository (its cache directory). A file outside any
    // repo gets no thumbnail — no ffmpeg, nothing written; the panel shows a
    // glyph.
    let Some(cache_dir) = resolve_cache_dir(&state.daemon, &path, state.repo_list_cache_ttl).await
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let percent = state.video_thumbnail_percent;
    // Where the web view decodes, no helper makes a poster: a missing one is
    // drawn by the panel and handed back (`keep`).
    let in_webview = state.decode_in_webview;
    let result = tokio::task::spawn_blocking(move || {
        if in_webview {
            thumbnails::cached(&path, &cache_dir, percent)
        } else {
            thumbnails::generate(&path, &cache_dir, percent)
        }
    })
    .await;
    match result {
        Ok(Ok(png)) => match tokio::fs::read(&png).await {
            Ok(bytes) => (
                [
                    (header::CONTENT_TYPE, "image/png"),
                    // The cache key already encodes the source's mtime/size, so
                    // a generated PNG is immutable for its URL's lifetime.
                    (header::CACHE_CONTROL, "private, max-age=86400"),
                ],
                bytes,
            )
                .into_response(),
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        },
        Ok(Err(ThumbError::Unsupported)) => StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response(),
        Ok(Err(ThumbError::NotFound)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(ThumbError::Failed)) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST /thumbnail?path=…` with a PNG body: a poster the web view drew (doc
/// "Decoding media in the web view"), kept in the cache under the key a
/// helper's poster would have. Refused where the helpers make the posters —
/// one producer per cache — and for a file in no repository (nowhere to keep
/// it). `204` once kept.
pub async fn keep(
    State(state): State<ServerState>,
    Query(params): Query<Params>,
    body: axum::body::Bytes,
) -> Response {
    use thumbnails::StoreError;
    if !state.decode_in_webview {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(path) =
        crate::fs_path::from_query(params.path.as_deref(), params.path_bytes.as_deref())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(cache_dir) = resolve_cache_dir(&state.daemon, &path, state.repo_list_cache_ttl).await
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let percent = state.video_thumbnail_percent;
    let result =
        tokio::task::spawn_blocking(move || thumbnails::store(&path, &cache_dir, percent, &body))
            .await;
    match result {
        Ok(Ok(_)) => StatusCode::NO_CONTENT,
        Ok(Err(StoreError::TooLarge)) => StatusCode::PAYLOAD_TOO_LARGE,
        Ok(Err(StoreError::NotPng)) => StatusCode::BAD_REQUEST,
        Ok(Err(StoreError::Thumb(ThumbError::Unsupported))) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        Ok(Err(StoreError::Thumb(ThumbError::NotFound))) => StatusCode::NOT_FOUND,
        Ok(Err(StoreError::Thumb(ThumbError::Failed))) | Err(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
    .into_response()
}

/// The thumbnail cache directory for `path`, or `None` when it is in no repo.
async fn resolve_cache_dir(
    daemon: &DaemonProxy,
    path: &std::path::Path,
    ttl: Duration,
) -> Option<PathBuf> {
    super::repo_dirs::internal_dir(daemon, path, ttl)
        .await
        .map(|internal| internal.join("thumbnails"))
}
