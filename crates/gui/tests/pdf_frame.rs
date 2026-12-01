//! The frame PDF.js renders in (doc "Decoding media in the web view"): where
//! the web view decodes, a PDF's pages are drawn by PDF.js inside an iframe of
//! opaque origin, which holds no token and can reach nothing but its own code.
//! A flaw in PDF.js then gets what a compromised poppler in `bwrap` gets: the
//! bytes it was handed, and a picture to hand back.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use metafolder_gui::config::ConfigDir;
use metafolder_gui::daemon_proxy::DaemonProxy;
use metafolder_gui::notifier::RecordingNotifier;
use metafolder_gui::server::{self, ServerState};
use metafolder_gui::state::GuiState;
use std::sync::Arc;
use tower::util::ServiceExt;

mod common;

fn router() -> (axum::Router, common::TempDir) {
    let guard = common::TempDir::new("pdf-frame");
    let config = Arc::new(ConfigDir::at(guard.path().join("gui")));
    common::install_defaults(&config);
    let state = ServerState {
        config: config.clone(),
        gui: Arc::new(GuiState::new(Arc::new(RecordingNotifier::new()))),
        daemon: Arc::new(DaemonProxy::new("http://127.0.0.1:1".into())),
        keybindings: Arc::new(std::sync::Mutex::new(config.load_keybindings().unwrap())),
        input: Arc::new(server::input_wait::InputWait::new()),
        commands: Arc::new(server::command_wait::CommandWait::new()),
        bench: Arc::new(server::bench::BenchBuffer::new()),
        repo_list_cache_ttl: std::time::Duration::ZERO,
        video_thumbnail_percent: 10.0,
        decode_in_webview: true,
    };
    // The token layer is on: none of these may need one — the frame has none.
    (server::build_router_authenticated(state, Arc::from("secret-token"), 7524), guard)
}

/// A GET from the frame: `Origin: null`, the opaque origin it runs in.
async fn get(router: &axum::Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .uri(uri)
        .header("host", "127.0.0.1:7524")
        .header("origin", "null")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or("")
}

/// The frame's page runs sandboxed whoever loads it — the header says so, not
/// only the `<iframe>` attribute — with scripts, and nothing else: no origin of
/// its own, no form, no navigation of the top window, and nothing to load but
/// the frame's code from this server.
#[tokio::test]
async fn test_the_frame_is_sandboxed_by_its_own_header() {
    let (router, _guard) = router();
    let (status, headers, body) = get(&router, "/__pdf/frame.html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(header(&headers, "content-type").starts_with("text/html"));
    assert!(body.contains("/__pdf/frame.js"), "{body}");

    let csp = header(&headers, "content-security-policy");
    let directives: Vec<&str> = csp.split(';').map(str::trim).collect();
    assert!(directives.contains(&"sandbox allow-scripts"), "{csp}");
    assert!(directives.contains(&"default-src 'none'"), "{csp}");
    assert!(directives.contains(&"script-src http://127.0.0.1:7524/__pdf/"), "{csp}");
    assert!(directives.contains(&"connect-src http://127.0.0.1:7524/__pdf/"), "{csp}");
    assert!(directives.contains(&"worker-src blob:"), "{csp}");
    assert!(!csp.contains("allow-same-origin"), "{csp}");
    assert!(!csp.contains("'unsafe-"), "{csp}");
    assert_eq!(header(&headers, "x-content-type-options"), "nosniff");
}

/// The frame loads its code from an opaque origin, so each script is served to
/// any origin: it is the same public code for everyone, and carries nothing.
#[tokio::test]
async fn test_the_frame_code_is_readable_from_its_opaque_origin() {
    let (router, _guard) = router();
    for file in ["frame.js", "pdf.mjs", "worker.mjs"] {
        let (status, headers, body) = get(&router, &format!("/__pdf/{file}")).await;
        assert_eq!(status, StatusCode::OK, "{file}");
        assert!(header(&headers, "content-type").starts_with("text/javascript"), "{file}");
        assert_eq!(header(&headers, "access-control-allow-origin"), "*", "{file}");
        assert_eq!(header(&headers, "x-content-type-options"), "nosniff", "{file}");
        assert!(!body.is_empty(), "{file}");
    }
}

/// Nothing else is served there.
#[tokio::test]
async fn test_only_the_frame_files_are_served() {
    let (router, _guard) = router();
    for uri in ["/__pdf/other.js", "/__pdf/", "/__pdf/../fsraw"] {
        assert_eq!(get(&router, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
}
