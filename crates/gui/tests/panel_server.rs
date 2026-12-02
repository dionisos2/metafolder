//! GUI HTTP server, panel-asset side: serves panel-type directories from
//! the config dir (verbatim — the shell mounts them into Shadow DOM) and raw
//! local files for the `viewer` panel type (`/fsraw`, with Range support).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use metafolder_gui::config::ConfigDir;
use metafolder_gui::daemon_proxy::DaemonProxy;
use metafolder_gui::notifier::RecordingNotifier;
use metafolder_gui::server::{self, ServerState};
use metafolder_gui::state::GuiState;
use std::sync::Arc;
use tower::util::ServiceExt;

mod common;

fn setup() -> (tempfile::TempDir, Arc<ConfigDir>, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(ConfigDir::at(dir.path().join("gui")));
    common::install_defaults(&config);
    let state = ServerState {
        config: config.clone(),
        gui: Arc::new(GuiState::new(Arc::new(RecordingNotifier::new()))),
        daemon: Arc::new(DaemonProxy::new("http://127.0.0.1:1".into())),
        keybindings: Arc::new(std::sync::Mutex::new(config.load_keybindings().unwrap())),
        input: Arc::new(server::input_wait::InputWait::new()),
        commands: Arc::new(server::command_wait::CommandWait::new()),
        bench: Arc::new(server::bench::BenchBuffer::new()),
        repo_list_cache_ttl: std::time::Duration::from_secs(3),
        video_thumbnail_percent: 10.0,
        decode_in_webview: false,
    };
    let router = server::build_router(state);
    (dir, config, router)
}

async fn get(router: &axum::Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, content_type, body)
}

#[tokio::test]
async fn test_panel_html_served_verbatim() {
    let (_guard, _config, router) = setup();
    let (status, content_type, body) = get(&router, "/panel/message/index.html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/html"));

    let html = String::from_utf8(body).unwrap();
    // The shell mounts panels into Shadow DOM and injects the API/stylesheet
    // itself: the served HTML is verbatim, no shim/style tags injected.
    assert!(!html.contains("/__shim.js"));
    assert!(!html.contains(r#"<link rel="stylesheet" href="/__style.css">"#));
    assert!(html.contains("<title>message</title>"));
}

#[tokio::test]
async fn test_the_stylesheet_is_not_served_over_http() {
    // Panels adopt the sheet the shell holds (the initial state, then
    // `style-changed`). A route re-reading the file handed out an empty sheet
    // when it could not be read — a second, silent way to load the style.
    let (_guard, config, router) = setup();
    std::fs::write(config.style_css_path(), "body { color: teal }").unwrap();

    let (status, _, _) = get(&router, "/__style.css").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The command modules are served like the stylesheet: files of the gui config
/// directory, handed out verbatim so the shell can `import()` them. Both under
/// one directory whose first segment is the load's generation, so that
/// `user-commands.js` importing `./commands.js` gets the very module the shell
/// imported — and, after a reload, the new one rather than a cached copy.
#[tokio::test]
async fn test_the_command_modules_are_served_side_by_side() {
    let (_guard, config, router) = setup();
    std::fs::write(config.commands_js_path(), "export default {};\n").unwrap();
    std::fs::write(config.user_commands_js_path(), "export default { a: 1 };\n").unwrap();

    let (status, content_type, body) = get(&router, "/__commands/3/commands.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/javascript"), "{content_type}");
    assert_eq!(String::from_utf8(body).unwrap(), "export default {};\n");

    let (status, _, body) = get(&router, "/__commands/4/user-commands.js").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(String::from_utf8(body).unwrap(), "export default { a: 1 };\n");
}

/// Only those two files: the route is not a window onto the config directory.
#[tokio::test]
async fn test_the_command_route_serves_no_other_file() {
    let (_guard, config, router) = setup();
    std::fs::write(config.root().join("other.js"), "x").unwrap();

    let (status, _, _) = get(&router, "/__commands/1/other.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&router, "/__commands/1/style.css").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A missing file is a 404 rather than an empty module: the shell imports it
/// during boot and the rejection is what stops the GUI, so serving "" would
/// turn a broken installation into a silently command-less GUI.
#[tokio::test]
async fn test_a_missing_command_module_is_404() {
    let (_guard, config, router) = setup();
    let _ = std::fs::remove_file(config.commands_js_path());
    let _ = std::fs::remove_file(config.user_commands_js_path());

    let (status, _, _) = get(&router, "/__commands/1/commands.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&router, "/__commands/1/user-commands.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_panel_non_html_asset_served_verbatim() {
    let (_guard, config, router) = setup();
    let js_path = config.root().join("panel-types/message/main.js");
    std::fs::write(&js_path, "console.log('x');").unwrap();

    let (status, content_type, body) = get(&router, "/panel/message/main.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/javascript"));
    assert_eq!(body, b"console.log('x');");
}

#[tokio::test]
async fn test_unknown_panel_or_file_is_404() {
    let (_guard, _config, router) = setup();
    assert_eq!(get(&router, "/panel/nope/index.html").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&router, "/panel/message/missing.js").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_thumbnail_for_file_in_no_repo_is_404() {
    // The stub daemon is unreachable, so `GET /repos` yields no repository for
    // the path: the file is "in no repo", the thumbnail is refused (404) and
    // the panel falls back to a glyph. No ffmpeg runs, nothing is written.
    let (guard, _config, router) = setup();
    let video = guard.path().join("clip.mp4");
    std::fs::write(&video, b"x").unwrap();
    let uri = format!("/thumbnail?path={}", video.display());
    assert_eq!(get(&router, &uri).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_path_traversal_is_rejected() {
    let (_guard, config, router) = setup();
    // A real file outside the panel dir that traversal would reach.
    assert!(config.root().join("keybindings.toml").exists());
    let (status, _, _) = get(&router, "/panel/message/..%2F..%2Fkeybindings.toml").await;
    assert_ne!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/panel/..%2Fescape/index.html").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_docs_are_served_from_the_config_docs_dir() {
    let (_guard, config, router) = setup();
    // The rendered documentation lives beside the crates' config dirs
    // (`~/.config/metafolder/docs/`), not inside a panel.
    let docs = config.docs_dir();
    assert_eq!(docs, config.root().parent().unwrap().join("docs"));
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("index.json"), "[]").unwrap();
    std::fs::write(docs.join("trash.html"), "<p>bin</p>").unwrap();

    let (status, content_type, body) = get(&router, "/docs/index.json").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("application/json"));
    assert_eq!(body, b"[]");
    let (status, content_type, body) = get(&router, "/docs/trash.html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/html"));
    assert_eq!(body, b"<p>bin</p>");
}

#[tokio::test]
async fn test_a_missing_doc_page_is_a_404() {
    let (_guard, _config, router) = setup();
    assert_eq!(get(&router, "/docs/index.json").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_docs_path_traversal_is_rejected() {
    let (_guard, config, router) = setup();
    std::fs::create_dir_all(config.docs_dir()).unwrap();
    assert!(config.root().join("keybindings.toml").exists());
    let (status, _, _) = get(&router, "/docs/..%2Fgui%2Fkeybindings.toml").await;
    assert_ne!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/docs/%2Fetc%2Fhostname").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_panel_helper_modules_are_served() {
    let (_guard, _config, router) = setup();
    // Helpers panels import; the shim's own modules are no longer served.
    let (status, content_type, _) = get(&router, "/__ui.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("text/javascript"));
    let (status, _, _) = get(&router, "/__menu.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__orphan.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__paged-list.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__value-widget.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__columns.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__completions.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&router, "/__file-actions.js").await;
    assert_eq!(status, StatusCode::OK);
    // Removed with the iframe shim.
    assert_eq!(get(&router, "/__shim.js").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&router, "/__keymatch.js").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_panel_helper_modules_are_not_cached() {
    // Panel `main.js` is cache-busted (?v=…) but its static `import '/__ui.js'`
    // is not, so a stale shim in the WebView's HTTP cache would silently mask a
    // rebuilt helper (e.g. a panel importing a newly added export). The shim
    // routes must therefore forbid caching.
    let (_guard, _config, router) = setup();
    for uri in [
        "/__ui.js",
        "/__menu.js",
        "/__orphan.js",
        "/__paged-list.js",
        "/__value-widget.js",
        "/__columns.js",
        "/__completions.js",
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let cache_control = response
            .headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        assert!(
            cache_control.contains("no-cache"),
            "{uri} must send a no-cache header, got {cache_control:?}"
        );
    }
}

#[tokio::test]
async fn test_fsraw_serves_local_files() {
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, "0123456789").unwrap();

    let uri = format!("/fsraw?path={}", file.display());
    let (status, _, body) = get(&router, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"0123456789");
}

#[tokio::test]
async fn test_fsraw_serves_a_file_whose_name_contains_an_ampersand() {
    // The `&` is percent-encoded in the URL and the token follows it as a
    // second parameter: decoding the whole query before splitting on `&` cut
    // the path in half, the file 404'd, and the `viewer` panel reported the
    // video as "unsupported or corrupt media".
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Bill & Ted.mp4");
    std::fs::write(&file, "0123456789").unwrap();

    let encoded = file.display().to_string().replace(' ', "%20").replace('&', "%26");
    let (status, _, body) = get(&router, &format!("/fsraw?path={encoded}&token=deadbeef")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"0123456789");
}

#[cfg(unix)]
/// JavaScript's `encodeURIComponent`: everything but the unreserved set is
/// percent-encoded. The shipped panels build every `?path=` this way, so a test
/// URL must be built the same way to exercise the real contract.
fn encode_uri_component(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(unix)] // those names are not allowed on Windows
#[tokio::test]
async fn test_fsraw_serves_files_with_hostile_names() {
    // Every character a POSIX file name may hold but a URL, a query string or a
    // shell would read as syntax. `&` was the one that broke in the field (the
    // whole query was decoded before being split on it); the rest are here so
    // the next one is caught by this test rather than by an unplayable video.
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let names = [
        "amp & sand.mp4",
        "plus+sign.mp4",
        "percent%20literal.mp4",
        "hash#tag.mp4",
        "question?mark.mp4",
        "equals=sign.mp4",
        "semi;colon.mp4",
        "single'quote.mp4",
        "double\"quote.mp4",
        "back\\slash.mp4",
        "new\nline.mp4",
        "accents été.mp4",
        "-leading-dash.mp4",
        " leading space.mp4",
        "emoji 🎬.mp4",
    ];
    for (index, name) in names.iter().enumerate() {
        let file = dir.path().join(name);
        let body = format!("content-{index}");
        std::fs::write(&file, &body).unwrap();
        let uri = format!(
            "/fsraw?path={}&token=deadbeef",
            encode_uri_component(&file.display().to_string())
        );
        let (status, _, got) = get(&router, &uri).await;
        assert_eq!(status, StatusCode::OK, "{name:?} should be served");
        assert_eq!(got, body.as_bytes(), "{name:?} served the wrong file");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_fsraw_serves_a_file_whose_name_is_not_utf8() {
    // A path that is not text travels as its bytes (`path_bytes`, hex): the
    // escaped text it shows as (`caf%E9.mp4`) names another file — here a
    // sibling really so named, which must not be served instead.
    use std::os::unix::ffi::OsStrExt;
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9.mp4"));
    std::fs::write(&file, "movie").unwrap();
    std::fs::write(dir.path().join("caf%E9.mp4"), "literal").unwrap();

    let handle = metafolder_gui::fs_path::to_handle(&file);
    assert!(handle.display().ends_with("caf%E9.mp4"), "shown escaped: {handle}");
    let hex = metafolder_core::hex::encode(handle.as_bytes());
    let (status, _, body) = get(&router, &format!("/fsraw?path_bytes={hex}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"movie");

    // The text is the literal file's name, and names it alone.
    let text = encode_uri_component(&handle.display());
    let (status, _, body) = get(&router, &format!("/fsraw?path={text}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"literal");
}

#[tokio::test]
async fn test_fsraw_supports_range_requests() {
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("media.bin");
    std::fs::write(&file, "0123456789").unwrap();

    let request = Request::builder()
        .uri(format!("/fsraw?path={}", file.display()))
        .header("range", "bytes=2-5")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"2345");
}

#[tokio::test]
async fn test_fsraw_missing_file_and_missing_param() {
    let (_guard, _config, router) = setup();
    let (status, _, _) = get(&router, "/fsraw?path=/definitely/not/here").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&router, "/fsraw").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// What a response serving untrusted bytes must carry, whatever loads it.
///
/// `/fsraw` is safe as media and fatal as a document (doc "Why /fsraw never serves a document"),
/// and the shipped panels keep to media. These
/// headers make the rule hold for any loader: rendered as a document, the
/// response gets an opaque origin with scripts off (`sandbox`), loads nothing
/// (`default-src 'none'`), and is never re-sniffed into HTML. `/thumbnail` and
/// `/document` serve what a (sandboxed, but possibly compromised) decoder
/// wrote: the same rule.
fn assert_untrusted_headers(response: &axum::response::Response, what: &str) {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_else(|| panic!("{what}: no {name} header"))
    };
    let csp = header("content-security-policy");
    assert!(csp.split(';').any(|d| d.trim() == "sandbox"), "{what}: CSP without sandbox: {csp}");
    assert!(csp.contains("default-src 'none'"), "{what}: CSP without default-src 'none': {csp}");
    assert_eq!(header("x-content-type-options"), "nosniff", "{what}");
}

#[tokio::test]
async fn test_untrusted_content_is_inert_even_as_a_document() {
    let (_guard, _config, router) = setup();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("page.html");
    std::fs::write(&file, "<script>alert(location.search)</script>").unwrap();

    let uris = [
        format!("/fsraw?path={}", file.display()),
        format!("/fsraw?path={}", dir.path().join("missing").display()),
        format!("/thumbnail?path={}", file.display()),
        format!("/document?path={}&page=1", file.display()),
    ];
    for uri in uris {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_untrusted_headers(&response, &uri);
    }
}
