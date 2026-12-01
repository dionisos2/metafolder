//! The GUI HTTP server (default 127.0.0.1:7524). Serves panel-type
//! directories from the config dir (shim injected into HTML), raw local
//! files for the `viewer` panel type, and the `/gui/*` scripting API.
//! Built as a plain `axum::Router` so tests can drive it with
//! `tower::ServiceExt::oneshot`.

pub mod bench;
pub mod command_wait;
mod docs;
mod document;
mod fsraw;
pub mod gui_api;
pub mod input_wait;
mod panel_assets;
mod pdf;
mod repo_dirs;
mod thumbnail;

use crate::config::ConfigDir;
use crate::daemon_proxy::DaemonProxy;
use crate::keybindings::KeybindingSet;
use crate::state::GuiState;
use axum::middleware::map_response;
use axum::routing::{delete, get, post};
use axum::Router;
use bench::BenchBuffer;
use command_wait::CommandWait;
use input_wait::InputWait;
use std::sync::{Arc, Mutex};

// Helper modules imported by panels (the shell bundles its own copies of
// keymatch/menu/resolve/visibility from panel-shim/).
const UI_JS: &str = include_str!("../../panel-shim/ui.js");
const MENU_JS: &str = include_str!("../../panel-shim/menu.js");
const MOUNTS_JS: &str = include_str!("../../panel-shim/mounts.js");
const ORPHAN_JS: &str = include_str!("../../panel-shim/orphan.js");
const PAGED_LIST_JS: &str = include_str!("../../panel-shim/paged-list.js");
const VALUE_WIDGET_JS: &str = include_str!("../../panel-shim/value-widget.js");
const SCHEMA_TEMPLATE_JS: &str = include_str!("../../panel-shim/schema-template.js");
const COLUMNS_JS: &str = include_str!("../../panel-shim/columns.js");
const COMPLETIONS_JS: &str = include_str!("../../panel-shim/completions.js");
const FINDER_JS: &str = include_str!("../../panel-shim/finder.js");
const HISTORY_JS: &str = include_str!("../../panel-shim/history.js");
const HELP_JS: &str = include_str!("../../panel-shim/help.js");
const COALESCE_JS: &str = include_str!("../../panel-shim/coalesce.js");
const LIST_CURSOR_JS: &str = include_str!("../../panel-shim/list-cursor.js");
const SELECT_JS: &str = include_str!("../../panel-shim/select.js");
const MULTI_SELECT_JS: &str = include_str!("../../panel-shim/multi-select.js");
const FILE_ACTIONS_JS: &str = include_str!("../../panel-shim/file-actions.js");
const IGNORE_JS: &str = include_str!("../../panel-shim/ignore.js");
const WATCHED_JS: &str = include_str!("../../panel-shim/watched.js");
const ACTIVITY_JS: &str = include_str!("../../panel-shim/activity.js");
const WATCHER_SETTLE_JS: &str = include_str!("../../panel-shim/watcher-settle.js");
const KEYHINTS_JS: &str = include_str!("../../panel-shim/keyhints.js");

#[derive(Clone)]
pub struct ServerState {
    pub config: Arc<ConfigDir>,
    pub gui: Arc<GuiState>,
    pub daemon: Arc<DaemonProxy>,
    pub keybindings: Arc<Mutex<KeybindingSet>>,
    pub input: Arc<InputWait>,
    pub commands: Arc<CommandWait>,
    pub bench: Arc<BenchBuffer>,
    /// How long the thumbnail server reuses the fetched repository list before
    /// re-querying the daemon (config.toml `[settings]`).
    pub repo_list_cache_ttl: std::time::Duration,
    /// Where a video's poster frame is taken, in percent of its duration
    /// (config.toml `[settings] video-thumbnail-percent`).
    pub video_thumbnail_percent: f64,
    /// Whether the web view decodes media itself rather than the sandboxed
    /// helpers (doc "Decoding media in the web view"): always off Linux, and on
    /// Linux under `--decode-in-webview`.
    pub decode_in_webview: bool,
}

pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/__ui.js", get(|| async { javascript(UI_JS) }))
        .route("/__ignore.js", get(|| async { javascript(IGNORE_JS) }))
        .route("/__watched.js", get(|| async { javascript(WATCHED_JS) }))
        .route("/__activity.js", get(|| async { javascript(ACTIVITY_JS) }))
        .route("/__watcher-settle.js", get(|| async { javascript(WATCHER_SETTLE_JS) }))
        .route("/__menu.js", get(|| async { javascript(MENU_JS) }))
        .route("/__mounts.js", get(|| async { javascript(MOUNTS_JS) }))
        .route("/__orphan.js", get(|| async { javascript(ORPHAN_JS) }))
        .route("/__paged-list.js", get(|| async { javascript(PAGED_LIST_JS) }))
        .route("/__value-widget.js", get(|| async { javascript(VALUE_WIDGET_JS) }))
        .route("/__schema-template.js", get(|| async { javascript(SCHEMA_TEMPLATE_JS) }))
        .route("/__columns.js", get(|| async { javascript(COLUMNS_JS) }))
        .route("/__completions.js", get(|| async { javascript(COMPLETIONS_JS) }))
        .route("/__finder.js", get(|| async { javascript(FINDER_JS) }))
        .route("/__keyhints.js", get(|| async { javascript(KEYHINTS_JS) }))
        .route("/__history.js", get(|| async { javascript(HISTORY_JS) }))
        .route("/__help.js", get(|| async { javascript(HELP_JS) }))
        .route("/__coalesce.js", get(|| async { javascript(COALESCE_JS) }))
        .route("/__list-cursor.js", get(|| async { javascript(LIST_CURSOR_JS) }))
        .route("/__select.js", get(|| async { javascript(SELECT_JS) }))
        .route("/__multi-select.js", get(|| async { javascript(MULTI_SELECT_JS) }))
        .route("/__file-actions.js", get(|| async { javascript(FILE_ACTIONS_JS) }))
        // The command modules (doc "User commands"), files of the gui config
        // directory: the shipped `commands.js` and the user's
        // `user-commands.js`, side by side so the second imports the first as
        // `./commands.js`. The first segment is the shell's load generation,
        // ignored here: a reload imports a new URL for both, and the relative
        // import follows. Unprotected on purpose: `import()` cannot send an
        // Authorization header, which is why panel assets are exempt too.
        .route(
            "/__commands/{generation}/{file}",
            get(
                |axum::extract::State(state): axum::extract::State<ServerState>,
                 axum::extract::Path((_generation, file)): axum::extract::Path<(
                    String,
                    String,
                )>| async move {
                    use axum::response::IntoResponse;
                    let source = match file.as_str() {
                        "commands.js" => state.config.load_commands_js(),
                        "user-commands.js" => state.config.load_user_commands_js(),
                        "macros.js" => state.config.load_macros_js(),
                        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
                    };
                    match source {
                        Ok(source) => {
                            ([("content-type", "text/javascript")], source).into_response()
                        }
                        Err(_) => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/__media-support",
            get(|axum::extract::State(state): axum::extract::State<ServerState>| async move {
                use axum::response::IntoResponse;
                // The web view's own player needs no GStreamer sink of ours.
                let support = if state.decode_in_webview {
                    crate::media_support::MediaSupport::complete()
                } else {
                    crate::media_support::system().clone()
                };
                axum::Json(support).into_response()
            }),
        )
        .route("/__media-probe", get(media_probe))
        .route("/__pdf/{file}", get(pdf::serve))
        .route(
            "/__decoding",
            get(|axum::extract::State(state): axum::extract::State<ServerState>| async move {
                axum::Json(serde_json::json!({
                    "in_webview": state.decode_in_webview,
                    "video_percent": state.video_thumbnail_percent,
                }))
            }),
        )
        .route("/panel/{name}/{*path}", get(panel_assets::serve))
        .route("/docs/{*path}", get(docs::serve))
        .route("/fsraw", get(fsraw::serve).layer(map_response(fsraw::inert)))
        .route(
            "/thumbnail",
            get(thumbnail::serve).post(thumbnail::keep).layer(map_response(fsraw::inert)),
        )
        .route("/document", get(document::page).layer(map_response(fsraw::inert)))
        .route("/document/info", get(document::info))
        .route("/gui/workspaces", get(gui_api::list_workspaces).post(gui_api::create_workspace))
        .route("/gui/workspaces/{id}", delete(gui_api::delete_workspace))
        .route("/gui/workspaces/{id}/vars/{key}", get(gui_api::get_workspace_var))
        .route("/gui/vars", get(gui_api::list_global_vars))
        .route("/gui/vars/{key}", get(gui_api::get_global_var))
        .route("/gui/workspaces/{id}/messages", get(gui_api::get_workspace_messages))
        .route("/gui/layout", get(gui_api::get_layout).put(gui_api::put_layout))
        .route("/gui/panels/{slot}/view", get(gui_api::get_panel_view))
        .route("/gui/command", post(gui_api::post_command))
        .route("/gui/bench", get(gui_api::get_bench))
        .route("/gui/bench/clear", post(gui_api::clear_bench))
        .route("/gui/message", post(gui_api::post_message))
        .route("/gui/progress", post(gui_api::post_progress))
        .route("/gui/input", post(gui_api::post_input))
        .route("/gui/prompt", post(gui_api::post_prompt))
        .route("/gui/status", get(gui_api::get_status))
        // Panels run in the Svelte shell's (Tauri) origin but fetch their
        // HTML and `import()` their modules from this server's origin, so the
        // panel assets and helper modules must be CORS-readable — by the
        // shell, and by no one else: the open routes include the user's own
        // `user-commands.js` and `macros.js`, which a web page in the user's
        // browser has no business reading (doc "Session tokens").
        .layer(shell_cors())
        .with_state(state)
}

/// The router with the session-token authentication layer (doc "Session tokens"). Only
/// the sensitive routes are gated; the static panel assets and helper modules
/// stay open because they are loaded via `import()`/`<link>` which cannot
/// carry an `Authorization` header (and they serve no private data).
///
/// Used by the GUI binary; tests drive [`build_router`] directly (no token).
///
/// `port` is the one this server listens on: a request naming any other host
/// is refused (see [`require_loopback_host`]).
pub fn build_router_authenticated(state: ServerState, token: Arc<str>, port: u16) -> Router {
    build_router(state)
        .layer(axum::middleware::from_fn_with_state(token, require_token))
        .layer(axum::middleware::from_fn_with_state(port, require_loopback_host))
}

/// The origins of the Svelte shell: Tauri's custom protocol (`tauri://localhost`
/// on Linux and macOS, `http://tauri.localhost` on Windows).
const SHELL_ORIGINS: [&str; 2] = ["tauri://localhost", "http://tauri.localhost"];

/// CORS for the shell's origin only. Methods and request headers are mirrored
/// (the `Authorization` header is never covered by a `*`).
fn shell_cors() -> tower_http::cors::CorsLayer {
    use axum::http::HeaderValue;
    use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, Any, CorsLayer};
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(SHELL_ORIGINS.map(HeaderValue::from_static)))
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers(Any)
}

/// Refuses a request whose `Host` is not this server on loopback
/// (`127.0.0.1:<port>`, `localhost:<port>`). CORS cannot stop DNS rebinding —
/// a page of `evil.example`, its name re-pointed at `127.0.0.1`, is
/// same-origin with itself — but the `Host` it sends still names
/// `evil.example`.
async fn require_loopback_host(
    axum::extract::State(port): axum::extract::State<u16>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let host = request.headers().get(axum::http::header::HOST).and_then(|v| v.to_str().ok());
    let local = host.is_some_and(|host| {
        host.rsplit_once(':').is_some_and(|(name, p)| {
            matches!(name, "127.0.0.1" | "localhost") && p.parse::<u16>().ok() == Some(port)
        })
    });
    if local {
        next.run(request).await
    } else {
        (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "error": "not a request for this server" })),
        )
            .into_response()
    }
}

/// Routes that expose file contents or drive the GUI, and so require the
/// session token. Everything else (panel code, styles, sink availability) is
/// open. `/fsraw`, `/thumbnail`, `/document*` and `/__media-probe` accept the token as a
/// `?token=` query parameter on a read (they are loaded as `<img>/<video>` `src`
/// or via a simple GET that cannot set a header); the rest, and every write,
/// require the header.
fn is_protected(path: &str) -> bool {
    matches!(path, "/fsraw" | "/thumbnail" | "/document" | "/document/info" | "/__media-probe")
        || path.starts_with("/gui/")
}

fn accepts_query_token(path: &str) -> bool {
    matches!(path, "/fsraw" | "/thumbnail" | "/document" | "/document/info" | "/__media-probe")
}

async fn require_token(
    axum::extract::State(token): axum::extract::State<Arc<str>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let path = request.uri().path();
    // CORS preflight carries no Authorization header; let the CORS layer answer
    // it. Open routes pass straight through.
    if request.method() == axum::http::Method::OPTIONS || !is_protected(path) {
        return next.run(request).await;
    }

    let header = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let mut authorized = metafolder_core::auth::bearer_token(header)
        .map(|provided| metafolder_core::auth::constant_time_eq(provided, &token))
        .unwrap_or(false);

    // Only a read takes the token from the URL (an `<img>` cannot send a
    // header); a write comes from a fetch, which can.
    let read = matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD);
    if !authorized && read && accepts_query_token(path) {
        authorized = request
            .uri()
            .query()
            .and_then(query_token)
            .map(|provided| metafolder_core::auth::constant_time_eq(provided, &token))
            .unwrap_or(false);
    }

    if authorized {
        next.run(request).await
    } else {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({ "error": "missing or invalid session token" })),
        )
            .into_response()
    }
}

/// The `token` parameter from a raw query string (tokens are hex, so no
/// percent-decoding is needed).
fn query_token(query: &str) -> Option<&str> {
    query.split('&').find_map(|pair| pair.strip_prefix("token="))
}

fn javascript(source: &'static str) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Panel `main.js` is cache-busted per session, but its static
    // `import '/__ui.js'` (and the other shim modules) is not, so the WebView
    // must always revalidate these or a rebuilt helper would be masked by a
    // stale cached copy.
    ([("content-type", "text/javascript"), ("cache-control", "no-cache")], source).into_response()
}

#[derive(serde::Deserialize)]
struct MediaProbeParams {
    path: Option<String>,
    /// The path's bytes in hex, for one that is not text (`fs_path::from_query`).
    path_bytes: Option<String>,
}

/// `GET /__media-probe?path=…` — per-file codec probe for the `viewer` panel,
/// requested before a media element is created: it reports the decoders this
/// file needs and lacks, and whether the decoder GStreamer would pick is too
/// slow for the stream. `gst-discoverer-1.0` runs out of process, so off the
/// async runtime via `spawn_blocking`. Where the web view decodes, nothing is
/// run and nothing is reported: the element says when it cannot play.
async fn media_probe(
    axum::extract::State(state): axum::extract::State<ServerState>,
    axum::extract::Query(params): axum::extract::Query<MediaProbeParams>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(path) =
        crate::fs_path::from_query(params.path.as_deref(), params.path_bytes.as_deref())
    else {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    };
    if state.decode_in_webview {
        return axum::Json(crate::media_support::MediaProbe { missing: vec![], slow: None })
            .into_response();
    }
    let probe = tokio::task::spawn_blocking(move || crate::media_support::probe_file(&path)).await;
    match probe {
        Ok(probe) => axum::Json(probe).into_response(),
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod doc_gen {
    //! The GUI's half of the `HTTP endpoint` catalog of the documentation wiki:
    //! one generated note per method and route of [`super::build_router`], read
    //! from this file's source (`metafolder_core::doc_gen::routes`; rewritten by
    //! `scripts/dev/doc gen`, checked here otherwise).

    use metafolder_core::doc_gen::{endpoint_notes, generated_dir, routes, sync_generated, Route};

    /// The source of `build_router`.
    fn router_source() -> &'static str {
        let src = include_str!("mod.rs");
        let start = src.find("pub fn build_router(").unwrap();
        let end = src.find("pub fn build_router_authenticated(").unwrap();
        &src[start..end]
    }

    /// The routes, the JavaScript modules served at `/__<name>.js` counted as
    /// one endpoint: they are a family, documented together.
    fn endpoints() -> Vec<Route> {
        let mut out: Vec<Route> = Vec::new();
        for r in routes(router_source()) {
            let module = r.path.starts_with("/__") && r.path.ends_with(".js");
            let r = if module {
                Route { path: "/__*.js".into(), handler: "a closure".into(), ..r }
            } else {
                r
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    }

    #[test]
    fn every_route_is_read() {
        let src = router_source();
        let found = routes(src);
        let mut paths: Vec<&str> = found.iter().map(|r| r.path.as_str()).collect();
        paths.dedup();
        assert_eq!(paths.len(), src.matches(".route(").count(), "{paths:#?}");
        let family = endpoints().into_iter().filter(|r| r.path == "/__*.js").count();
        assert_eq!(family, 1);
    }

    #[test]
    fn the_wiki_catalog_matches_the_code() {
        let found = endpoints();
        let notes = endpoint_notes("GUI", &found);
        assert_eq!(notes.len(), found.len(), "two endpoints share a file name");
        let dir = generated_dir(env!("CARGO_MANIFEST_DIR"), "HTTP endpoint").join("gui");
        sync_generated(&dir, &notes).unwrap();
    }
}
