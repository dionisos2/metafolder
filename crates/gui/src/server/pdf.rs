//! `GET /__pdf/{file}` — the frame PDF.js draws a PDF's pages in, where the
//! web view decodes (doc "Decoding media in the web view").
//!
//! The panel never loads a PDF as a document: it reads the bytes from `/fsraw`
//! and hands them to `frame.html`, which runs PDF.js and hands back pictures.
//! That page is sandboxed by its own header — scripts, and an opaque origin —
//! whoever loads it, holds no token, and can fetch nothing but its own code
//! here: a flaw in PDF.js gets the bytes it was given, and nothing of the GUI
//! (doc "Why /fsraw never serves a document").

use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

const FRAME_HTML: &str = "<!doctype html><meta charset=\"utf-8\">\
<script type=\"module\" src=\"/__pdf/frame.js\"></script>\n";
const FRAME_JS: &str = include_str!("../../panel-shim/pdf-frame.js");
const PDF_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/pdf.mjs"));
const WORKER_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/pdf.worker.mjs"));

/// This server's origin as the request names it, `http://127.0.0.1:<port>` —
/// `None` for a `Host` that is not a loopback name and a port. (The
/// authenticated router has already refused any other host.)
fn own_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let (name, port) = host.rsplit_once(':')?;
    (matches!(name, "127.0.0.1" | "localhost") && port.parse::<u16>().is_ok())
        .then(|| format!("http://{name}:{port}"))
}

pub async fn serve(Path(file): Path<String>, headers: HeaderMap) -> Response {
    let script = match file.as_str() {
        "frame.html" => return frame(&headers),
        "frame.js" => FRAME_JS,
        "pdf.mjs" => PDF_JS,
        "worker.mjs" => WORKER_JS,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            // Read from the frame's opaque origin (`Origin: null`): public
            // code, the same for everyone, sent without credentials.
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        script,
    )
        .into_response()
}

/// The frame's page. Its sources name this server's origin: in an opaque
/// origin `'self'` matches nothing in WebKit.
fn frame(headers: &HeaderMap) -> Response {
    let Some(origin) = own_origin(headers) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let csp = format!(
        "sandbox allow-scripts; default-src 'none'; script-src {origin}/__pdf/; \
         connect-src {origin}/__pdf/; worker-src blob:; base-uri 'none'; form-action 'none'"
    );
    let Ok(csp) = HeaderValue::from_str(&csp) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8")),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        FRAME_HTML,
    )
        .into_response()
}
