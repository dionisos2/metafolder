//! `POST /repos/:repo/activity`: the GUI says the user is at work, which holds
//! the folding of what writes left pending back (doc "Folding in idle time").

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use metafolder_daemon::routes;
use metafolder_daemon::state::AppState;
use serde_json::{json, Value};
use tower::util::ServiceExt;

mod common;
use common::TempDir;

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(v) => builder
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

#[tokio::test]
async fn activity_is_noted_for_a_loaded_repository() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = TempDir::new("activity_http");
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    let uuid = uuid::Uuid::parse_str(&repo).unwrap();

    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/activity"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Noted just now: not idle for a minute.
    let repo_state = state.repo(uuid).unwrap();
    assert_eq!(
        metafolder_daemon::folding::step(&repo_state, std::time::Duration::from_secs(60)).unwrap(),
        None
    );

    let unknown = "0".repeat(32);
    let (status, _) = request(&app, "POST", &format!("/repos/{unknown}/activity"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A GET with the header that says it is not activity, or without.
async fn get_wear(app: &Router, repo: &str, header: Option<&str>) {
    let mut builder = Request::builder().method("GET").uri(format!("/repos/{repo}/wear"));
    if let Some(value) = header {
        builder = builder.header(metafolder_core::context::ACTIVITY_HEADER, value);
    }
    let response = app.clone().oneshot(builder.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_operation_is_activity_unless_it_says_it_is_not() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = TempDir::new("activity_http_ops");
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    let repo_state = state.repo(uuid::Uuid::parse_str(&repo).unwrap()).unwrap();
    // A minute back: a Windows clock counts from boot, which may be under an hour.
    let a_while = std::time::Duration::from_secs(60);
    let long_ago = std::time::Instant::now() - a_while;

    repo_state.activity.note_at(long_ago);
    get_wear(&app, &repo, Some("off")).await;
    assert!(repo_state.activity.idle_for() >= a_while, "said it was not activity");

    get_wear(&app, &repo, None).await;
    assert!(repo_state.activity.idle_for() < a_while, "an operation counts by default");

    // Another repository's route, or none, touches nothing.
    repo_state.activity.note_at(long_ago);
    let (status, _) = request(&app, "GET", "/repos", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(repo_state.activity.idle_for() >= a_while);
}
