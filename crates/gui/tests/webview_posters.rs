//! Posters drawn by the web view (doc "Decoding media in the web view"): off
//! Linux — and on Linux under `--decode-in-webview` — no helper decodes a
//! file. `GET /thumbnail` then serves only what is cached, and the panel draws
//! a missing poster itself and hands it back with `POST /thumbnail`, which
//! keeps it in the same cache, under the same key.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Json;
use http_body_util::BodyExt;
use metafolder_gui::config::ConfigDir;
use metafolder_gui::daemon_proxy::DaemonProxy;
use metafolder_gui::notifier::RecordingNotifier;
use metafolder_gui::server::{self, ServerState};
use metafolder_gui::state::GuiState;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use tower::util::ServiceExt;

mod common;

/// The head of an MP4: enough for the content sniffing to call it a video,
/// and nothing any decoder could draw a frame from.
const MP4: &[u8] = b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00isommp42";

/// A PNG signature and a little more: what the route checks is the signature.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDRposter";

/// A daemon stub whose `GET /repos` reports one repository rooted at `root`.
async fn spawn_repo_stub(root: &Path) -> String {
    let internal = root.join(".metafolder").join("internal");
    let body = json!([{
        "uuid": "0".repeat(32),
        "name": "test",
        "root": root.to_string_lossy(),
        "internal_dir": internal.to_string_lossy(),
    }]);
    let router = axum::Router::new().route(
        "/repos",
        get(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://127.0.0.1:{port}")
}

fn router_for(daemon_url: String, config_dir: &Path, decode_in_webview: bool) -> axum::Router {
    let config = Arc::new(ConfigDir::at(config_dir.join("gui")));
    common::install_defaults(&config);
    let state = ServerState {
        config: config.clone(),
        gui: Arc::new(GuiState::new(Arc::new(RecordingNotifier::new()))),
        daemon: Arc::new(DaemonProxy::new(daemon_url)),
        keybindings: Arc::new(std::sync::Mutex::new(config.load_keybindings().unwrap())),
        input: Arc::new(server::input_wait::InputWait::new()),
        commands: Arc::new(server::command_wait::CommandWait::new()),
        bench: Arc::new(server::bench::BenchBuffer::new()),
        // The repository-list cache is process-wide: with a TTL these tests
        // would read each other's stub daemons.
        repo_list_cache_ttl: std::time::Duration::ZERO,
        video_thumbnail_percent: 10.0,
        decode_in_webview,
    };
    server::build_router(state)
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let request = Request::builder().method(method).uri(uri).body(Body::from(body)).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, bytes)
}

fn thumbnails_dir(root: &Path) -> std::path::PathBuf {
    root.join(".metafolder").join("internal").join("thumbnails")
}

fn cached_files(root: &Path) -> usize {
    std::fs::read_dir(thumbnails_dir(root)).map(|dir| dir.count()).unwrap_or(0)
}

/// Nothing cached: the answer is "none", and no helper ran to make one — a
/// helper would have failed on these bytes (500), not answered 404.
#[tokio::test]
async fn test_a_missing_poster_is_not_made_by_a_helper() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), true);

    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(send(&router, "GET", &uri, vec![]).await.0, StatusCode::NOT_FOUND);
    assert_eq!(cached_files(guard.path()), 0);
}

/// A poster handed back is kept, and served from then on.
#[tokio::test]
async fn test_a_poster_handed_back_is_served() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), true);

    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(send(&router, "POST", &uri, PNG.to_vec()).await.0, StatusCode::NO_CONTENT);
    let (status, body) = send(&router, "GET", &uri, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, PNG);
    assert_eq!(cached_files(guard.path()), 1);
}

/// The key is the file's identity, as for a helper's poster: once the file
/// changes, the old poster is no longer served.
#[tokio::test]
async fn test_a_changed_file_does_not_get_its_old_poster() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), true);

    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(send(&router, "POST", &uri, PNG.to_vec()).await.0, StatusCode::NO_CONTENT);
    std::fs::write(&video, [MP4, b"more"].concat()).unwrap();
    assert_eq!(send(&router, "GET", &uri, vec![]).await.0, StatusCode::NOT_FOUND);
}

/// What is kept is a picture: anything else, or a picture too large to be a
/// poster, is refused and nothing is written.
#[tokio::test]
async fn test_only_a_png_of_poster_size_is_kept() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), true);
    let uri = format!("/thumbnail?path={}", video.display());

    let not_png = b"<svg onload=alert(1)>".to_vec();
    assert_eq!(send(&router, "POST", &uri, not_png).await.0, StatusCode::BAD_REQUEST);
    let mut huge = PNG.to_vec();
    huge.resize(5 * 1024 * 1024, 0);
    assert_eq!(send(&router, "POST", &uri, huge).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(cached_files(guard.path()), 0);
}

/// Only a file that gets a poster takes one, and only inside a repository —
/// the one place a poster is kept.
#[tokio::test]
async fn test_a_poster_is_refused_for_a_file_without_one() {
    let guard = common::TempDir::new("webview-posters");
    let text = guard.path().join("notes.txt");
    std::fs::write(&text, "plain text").unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), true);
    let uri = format!("/thumbnail?path={}", text.display());
    assert_eq!(
        send(&router, "POST", &uri, PNG.to_vec()).await.0,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let outside = common::TempDir::new("webview-posters-outside");
    let video = outside.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(send(&router, "POST", &uri, PNG.to_vec()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(cached_files(guard.path()), 0);
}

/// Where the helpers make the posters, they are the only ones that do.
#[tokio::test]
async fn test_with_helpers_no_poster_is_taken_from_the_web_view() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for(spawn_repo_stub(guard.path()).await, guard.path(), false);

    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(send(&router, "POST", &uri, PNG.to_vec()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(cached_files(guard.path()), 0);
}

/// The panels ask who decodes, and where a video's poster is taken.
#[tokio::test]
async fn test_the_panels_learn_who_decodes() {
    let guard = common::TempDir::new("webview-posters");
    for in_webview in [true, false] {
        let router = router_for("http://127.0.0.1:1".into(), guard.path(), in_webview);
        let (status, body) = send(&router, "GET", "/__decoding", vec![]).await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer, json!({ "in_webview": in_webview, "video_percent": 10.0 }));
    }
}

/// Where the web view decodes, GStreamer is not what plays: the sink check
/// and the per-file probe have nothing to say, and the element itself reports
/// a file it cannot play.
#[tokio::test]
async fn test_in_the_web_view_no_gstreamer_check_stands_in_the_way() {
    let guard = common::TempDir::new("webview-posters");
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, MP4).unwrap();
    let router = router_for("http://127.0.0.1:1".into(), guard.path(), true);

    let (status, body) = send(&router, "GET", "/__media-support", vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let support: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(support, json!({ "audio": true, "video": true, "missing": [] }));

    let uri = format!("/__media-probe?path={}", video.display());
    let (status, body) = send(&router, "GET", &uri, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let probe: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(probe, json!({ "missing": [], "slow": null }));
}
