//! HTTP-level tests for `GET /repos/:repo/watch` and its pause/resume pair
//! (doc "Watcher endpoints").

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

async fn init_repo(app: &Router, root: &TempDir) -> String {
    common::seed_config(root);
    let (status, body) =
        request(app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    body["repo_uuid"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn watch_reports_running_and_pause_resume_flip_it() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_http");
    let repo = init_repo(&app, &root).await;

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/watch"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paused"], json!(false), "a freshly loaded repository ingests");
    assert_eq!(body["pending_events"], json!(0));
    // How long the executor waits before applying what it buffered: what a
    // client needs to know to re-read once the watcher has recorded a change
    // it just made on disk.
    assert_eq!(body["quiet_period_ms"], json!(common::settings().watch_quiet_period_ms));

    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/pause"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paused"], json!(true));

    // Idempotent: pausing a paused repository is not an error.
    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/pause"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paused"], json!(true));

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/watch"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paused"], json!(true), "the pause is visible to a later reader");

    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/resume"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["paused"], json!(false));
}

/// A sync run holds the path of a file it is replacing, and releases it once
/// the new one has its name (doc "Running a sync"); the held paths show in the
/// watch status, and a release naming nothing clears them all — what a run
/// that died before its release leaves to `mf watch release`.
#[tokio::test]
async fn hold_and_release_show_in_the_watch_status() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_hold");
    let repo = init_repo(&app, &root).await;

    let (_, body) = request(&app, "GET", &format!("/repos/{repo}/watch"), None).await;
    assert_eq!(body["held_paths"], json!([]));

    let hold = json!({"paths": ["/b/doc.txt", "/a.txt"]});
    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/hold"), Some(hold)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["held_paths"], json!(["/a.txt", "/b/doc.txt"]));

    let release = json!({"paths": ["/a.txt"]});
    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/release"), Some(release)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["held_paths"], json!(["/b/doc.txt"]));

    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/release"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["held_paths"], json!([]));

    let bad = json!({"paths": ["a.txt"]});
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/watch/hold"), Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a path is repo-root-relative, with its slash");
}

#[tokio::test]
async fn watch_on_an_unknown_repository_is_404() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let unknown = uuid::Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "GET", &format!("/repos/{unknown}/watch"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Watch check (doc "Checking whether a path is watched") ───────────────────────────

async fn check_paths(app: &Router, repo: &str, paths: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/repos/{repo}/watch/check"), Some(paths)).await
}

/// The result for one requested path, in the order given.
fn result_for<'a>(body: &'a Value, path: &str) -> &'a Value {
    body["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == path)
        .unwrap_or_else(|| panic!("no result for {path}"))
}

/// The repository's filesystem root metarecord (the one carrying `mf_watch`).
async fn root_metarecord(app: &Router, repo: &str) -> String {
    let (_, roots) = request(
        app,
        "POST",
        &format!("/repos/{repo}/query"),
        Some(json!({"query": {"type": "is_present", "field": "mf_watch"}})),
    )
    .await;
    roots[0].as_str().expect("the filesystem root metarecord").to_string()
}

async fn put_field(app: &Router, repo: &str, uuid: &str, name: &str, value: Value) {
    let (status, body) = request(
        app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/{name}"),
        Some(json!({ "value": value })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "setting {name} failed: {body}");
}

// Navigation restores `mf_watch`/`mf_ignore` rows like any other: rolling a
// deletion back brings the tracking it took with it. The live watch set has to
// follow — a write refreshes it because it touched `mf_watch` (spec-file-
// tracking "Upkeep after a write"), and navigation is a write through another
// door. Without the refresh the repository that just came back watches
// nothing until something else touches those fields.
#[tokio::test]
async fn a_revert_that_restores_tracking_watches_again() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_revert");
    std::fs::create_dir_all(root.join("docs/notes")).unwrap();
    std::fs::write(root.join("docs/notes/todo.txt"), b"todo").unwrap();
    let repo = init_repo(&app, &root).await;
    let root_uuid = root_metarecord(&app, &repo).await;

    // A tracked directory: `mf_watch = true` on /docs, its whole subtree
    // eligible. `mfr_path` is the daemon's own field, hence the force.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({
            "force": true,
            "fields": [
                {"name": "mfr_path", "value": {"type": "tree_ref",
                 "value": {"parent": root_uuid, "name": "docs"}}},
                {"name": "mf_watch", "value": {"type": "bool", "value": true}}
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    let docs = body["uuid"].as_str().unwrap().to_string();

    let paths = json!({"paths": ["/docs", "/docs/notes/todo.txt"]});
    let (status, body) = check_paths(&app, &repo, paths.clone()).await;
    assert_eq!(status, StatusCode::OK);
    for path in ["/docs", "/docs/notes/todo.txt"] {
        let r = result_for(&body, path);
        assert_eq!(r["watched"], json!(true), "{path}: {r}");
    }

    // Deleting the record takes the tracking with it: nothing is watched.
    let (status, _) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{docs}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = check_paths(&app, &repo, paths.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result_for(&body, "/docs")["watched"], json!(false));

    // Revert the deletion: the record returns with its `mf_watch = true`.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/revert"),
        Some(json!({"target": {"log_context_id": "head"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");

    // The watch set follows the state the revert wrote.
    let (status, body) = check_paths(&app, &repo, paths).await;
    assert_eq!(status, StatusCode::OK);
    for path in ["/docs", "/docs/notes/todo.txt"] {
        let r = result_for(&body, path);
        assert_eq!(
            r["watched"],
            json!(true),
            "a revert that restores tracking watches again ({path}): {r}"
        );
    }
}

#[tokio::test]
async fn watch_check_on_a_fresh_repo_reports_nothing_watched() {
    // A fresh repository is opt-in: `mf_watch = false` on the root decides for
    // everything, and the check says so rather than blaming the budget.
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_check_fresh");
    let repo = init_repo(&app, &root).await;
    std::fs::write(root.join("a.txt"), b"x").unwrap();

    let (status, body) = check_paths(&app, &repo, json!({"paths": ["", "/a.txt"]})).await;
    assert_eq!(status, StatusCode::OK);
    for path in ["", "/a.txt"] {
        let r = result_for(&body, path);
        assert_eq!(r["watched"], json!(false), "{path}");
        assert_eq!(r["reason"], json!("untracked"), "{path}");
        assert_eq!(r["eligibility_reason"], json!("watch_false"), "{path}");
        assert_eq!(r["eligible"], json!(false), "{path}");
    }
}

#[tokio::test]
async fn watch_check_reports_the_live_watch_set() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_check_live");
    std::fs::create_dir_all(root.join("docs/notes")).unwrap();
    std::fs::write(root.join("docs/notes/todo.txt"), b"todo").unwrap();
    std::fs::create_dir_all(root.join("hidden")).unwrap();
    std::fs::write(root.join("hidden/x.txt"), b"x").unwrap();
    let repo = init_repo(&app, &root).await;
    let root_uuid = root_metarecord(&app, &repo).await;

    // Nothing is watched yet. Enabling tracking on the root re-places the
    // watches synchronously (the write touches mf_watch), so the check answers
    // from the live set at once.
    put_field(&app, &repo, &root_uuid, "mf_watch", json!({"type": "bool", "value": true})).await;

    // The root and an existing file are watched; the file is reported through
    // its containing directory's watch, the root through its own.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({"paths": ["", "/docs/notes/todo.txt", "/docs"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let root_result = result_for(&body, "");
    assert_eq!(root_result["watched"], json!(true));
    assert_eq!(root_result["reason"], json!("watched"));
    assert_eq!(root_result["watched_dir"], json!(""));
    let file = result_for(&body, "/docs/notes/todo.txt");
    assert_eq!(file["watched"], json!(true));
    assert_eq!(file["watched_dir"], json!("/docs/notes"));
    let dir = result_for(&body, "/docs");
    assert_eq!(dir["watched"], json!(true));
    assert_eq!(dir["watched_dir"], json!("/docs"), "a directory is covered by its own watch");

    // A pattern matching a subtree: the file and its directory are untracked,
    // not merely unwatched, and the response says which pattern.
    let (status, body) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{root_uuid}/fields/mf_ignore"),
        Some(json!({"values": [{"type": "string", "value": r"hidden(/.*)?$"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "setting mf_ignore failed: {body}");
    let (_, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({"paths": ["/hidden/x.txt", "/hidden"]})),
    )
    .await;
    let file = result_for(&body, "/hidden/x.txt");
    assert_eq!(file["watched"], json!(false));
    assert_eq!(file["reason"], json!("untracked"));
    assert_eq!(file["eligibility_reason"], json!("ignored"));
    assert_eq!(file["pattern"], json!(r"hidden(/.*)?$"));

    // An exclusion (`mf watch exceeded set`): still tracked, no longer watched.
    // The subtree must be a *tracked* directory for the set to apply (the
    // endpoint refuses a path with no metarecord), so reconcile first.
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/reconcile"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "reconcile start failed: {body}");
    let task_id = body["task_id"].as_str().unwrap().to_string();
    let mut task = Value::Null;
    for _ in 0..400 {
        let (_, body) = request(&app, "GET", &format!("/repos/{repo}/tasks/{task_id}"), None).await;
        if body["status"] == "done" || body["status"] == "failed" {
            task = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(task["status"], "done", "reconcile did not finish: {task}");
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/exceeded"),
        Some(json!({"path": "/docs", "exceeded": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({"paths": ["/docs/notes/todo.txt", "/docs"]})),
    )
    .await;
    let file = result_for(&body, "/docs/notes/todo.txt");
    assert_eq!(file["watched"], json!(false));
    assert_eq!(file["reason"], json!("excluded"));
    assert_eq!(file["excluded_by"], json!("/docs"));
    assert_eq!(file["eligible"], json!(true), "tracking is untouched by the exclusion");
    let dir = result_for(&body, "/docs");
    assert_eq!(dir["watched"], json!(false));
    assert_eq!(dir["reason"], json!("excluded"));

    // The daemon's own runtime directory is never watched, whatever the fields
    // say — the hard skip of the placement walk, not a decision to explain by
    // budget or pattern.
    let (_, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({"paths": ["/.metafolder/internal"]})),
    )
    .await;
    let internal = result_for(&body, "/.metafolder/internal");
    assert_eq!(internal["watched"], json!(false));
    assert_eq!(internal["reason"], json!("internal"));
}

#[tokio::test]
async fn watch_check_validates_its_input() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_check_validation");
    let repo = init_repo(&app, &root).await;

    // Paths are repo-root-relative with a leading slash ("" is the root).
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({"paths": ["relative/path"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A batch is a directory listing, not a bulk dump.
    let many: Vec<String> = (0..1001).map(|i| format!("/{i}")).collect();
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/check"),
        Some(json!({ "paths": many })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{}/watch/check", uuid::Uuid::new_v4().as_simple()),
        Some(json!({"paths": []})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Watch activity (doc "Watch activity") ────────────────────

/// Feeds events to the repository's activity counter as the watcher would.
fn deliver(state: &AppState, repo: &str, paths: &[&str]) {
    use metafolder_daemon::executor::FsEvent;
    use metafolder_daemon::relpath::RelPath;
    let repo_state = state.repo(uuid::Uuid::parse_str(repo).unwrap()).unwrap();
    let events: Vec<(FsEvent, Option<i64>)> =
        paths.iter().map(|p| (FsEvent::ModifyData(RelPath::from_display(p)), None)).collect();
    repo_state.watch_activity.lock().unwrap().record(&events);
}

#[tokio::test]
async fn watch_activity_counts_recursively_per_path() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = TempDir::new("watch_activity");
    let repo = init_repo(&app, &root).await;

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/activity"),
        Some(json!({"paths": ["", "/a"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(0));
    assert!(body["since_ms"].as_i64().unwrap() > 0);

    deliver(&state, &repo, &["/a/b/x", "/a/b/y", "/a/c", "/d"]);

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/activity"),
        Some(json!({"paths": ["", "/a", "/a/b", "/d", "/nowhere"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(4));
    assert_eq!(
        body["results"],
        json!([
            {"path": "", "events": 4, "operations": 0},
            {"path": "/a", "events": 3, "operations": 0},
            {"path": "/a/b", "events": 2, "operations": 0},
            {"path": "/d", "events": 1, "operations": 0},
            {"path": "/nowhere", "events": 0, "operations": 0},
        ])
    );
}

#[tokio::test]
async fn watch_activity_lists_the_busiest_children_and_resets() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = TempDir::new("watch_activity_children");
    let repo = init_repo(&app, &root).await;
    deliver(&state, &repo, &["/a/b/x", "/a/b/y", "/a/c", "/d"]);

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/watch/activity"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["path"], json!(""));
    assert_eq!(body["events"], json!(4));
    assert_eq!(body["total"], json!(4));
    assert_eq!(
        body["children"],
        json!([
            {"path": "/a", "events": 3, "operations": 0},
            {"path": "/d", "events": 1, "operations": 0},
        ])
    );

    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/watch/activity?path=/a&limit=1"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"], json!(3));
    assert_eq!(body["children"], json!([{"path": "/a/b", "events": 2, "operations": 0}]));

    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/activity/reset"), Some(json!({})))
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(0));
    let (_, body) = request(&app, "GET", &format!("/repos/{repo}/watch/activity"), None).await;
    assert_eq!(body["children"], json!([]));
}

/// Counts written operations against paths, as a flush would.
fn wrote(state: &AppState, repo: &str, written: &[(&str, u64)]) {
    use metafolder_daemon::relpath::RelPath;
    let repo_state = state.repo(uuid::Uuid::parse_str(repo).unwrap()).unwrap();
    let written: Vec<(Vec<RelPath>, u64)> =
        written.iter().map(|(p, n)| (vec![RelPath::from_display(p)], *n)).collect();
    repo_state.watch_activity.lock().unwrap().record_operations(&written);
}

#[tokio::test]
async fn watch_activity_reports_operations_and_ranks_by_them_on_request() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = TempDir::new("watch_activity_operations");
    let repo = init_repo(&app, &root).await;
    deliver(&state, &repo, &["/noisy/x", "/noisy/x", "/noisy/x", "/costly/y"]);
    wrote(&state, &repo, &[("/noisy/x", 1), ("/costly/y", 7)]);

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/activity"),
        Some(json!({"paths": ["/costly"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(4));
    assert_eq!(body["total_operations"], json!(8));
    assert_eq!(body["results"], json!([{"path": "/costly", "events": 1, "operations": 7}]));

    // Events by default.
    let (_, body) = request(&app, "GET", &format!("/repos/{repo}/watch/activity"), None).await;
    assert_eq!(body["operations"], json!(8));
    assert_eq!(body["total_operations"], json!(8));
    assert_eq!(body["children"][0]["path"], json!("/noisy"));

    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/watch/activity?sort=operations"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["children"],
        json!([
            {"path": "/costly", "events": 1, "operations": 7},
            {"path": "/noisy", "events": 3, "operations": 1},
        ])
    );

    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/watch/activity?sort=size"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, body) =
        request(&app, "POST", &format!("/repos/{repo}/watch/activity/reset"), Some(json!({})))
            .await;
    assert_eq!(body["total_operations"], json!(0));
}

#[tokio::test]
async fn watch_activity_validates_its_input() {
    let app = routes::build(std::sync::Arc::new(AppState::new(common::settings())));
    let root = TempDir::new("watch_activity_validate");
    let repo = init_repo(&app, &root).await;
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/activity"),
        Some(json!({"paths": ["relative"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let too_many: Vec<String> = (0..1001).map(|i| format!("/{i}")).collect();
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/activity"),
        Some(json!({ "paths": too_many })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/watch/activity?path=relative"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// When the watch budget runs out, the subtrees the placement could not afford
// are recorded as `mfr_watch_exceeded = true` on their roots (doc "The watch
// budget"), so `mf watch exceeded` lists them and the user can choose what to
// give up. A share of 0 floors the budget at one watch: the root takes it, and
// its sub-directories are the frontier. Neither is tracked yet, so the
// mark has to create their metarecords too.
#[cfg(target_os = "linux")] // the budget is inotify's; elsewhere the tree source has none
#[tokio::test]
async fn an_exhausted_watch_budget_marks_the_subtrees_it_left_out() {
    let settings = metafolder_daemon::daemon_config::DaemonSettings {
        watch_budget_share: 0,
        // The budget is the inotify regime's: no broker, whatever this host runs.
        watchd_socket: common::tests_root().join("no-broker-here.sock"),
        ..common::settings()
    };
    let app = routes::build(std::sync::Arc::new(AppState::new(settings)));
    let root = TempDir::new("watch_budget");
    std::fs::create_dir_all(root.join("music/jazz")).unwrap();
    std::fs::create_dir_all(root.join("photos")).unwrap();
    let repo = init_repo(&app, &root).await;
    let root_uuid = root_metarecord(&app, &repo).await;

    put_field(&app, &repo, &root_uuid, "mf_watch", json!({"type": "bool", "value": true})).await;

    let marked = json!({
        "query": {"type": "eq", "field": "mfr_watch_exceeded",
                  "value": {"type": "bool", "value": true}},
        "field": "mfr_path",
    });
    // The mark is written once the write that moved the rule has let go of the
    // store: the placement runs under its lock, and writing from there was a
    // deadlock of the whole repository.
    let mut paths: Vec<String> = Vec::new();
    for _ in 0..500 {
        let (status, body) = request(
            &app,
            "POST",
            &format!("/repos/{repo}/query/fields/resolve-tree"),
            Some(marked.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        paths = body
            .as_object()
            .unwrap()
            .values()
            .flat_map(|p| p.as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()))
            .collect();
        if !paths.is_empty() {
            break; // one revision records the whole frontier
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    paths.sort_unstable();
    // `.metafolder/` is a directory of the root like any other (only its
    // `internal/` is never tracked nor watched).
    assert_eq!(paths, vec!["/.metafolder", "/music", "/photos"], "the frontier, and only it");

    // What the mark does: the subtree is no longer watched, and says why.
    let (_, body) = check_paths(&app, &repo, json!({"paths": ["/music/jazz"]})).await;
    let jazz = result_for(&body, "/music/jazz");
    assert_eq!(jazz["watched"], json!(false), "{jazz}");
    assert_eq!(jazz["excluded_by"], json!("/music"), "{jazz}");

    // And the status counts what was marked: the mark's write settles like any
    // other, so the count is not the one the placement saw before it.
    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/watch"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["watch_budget"]["exceeded_dirs"], json!(3), "{body}");
}

/// Starts a reconcile and waits for it to finish.
async fn reconcile(app: &Router, repo: &str) {
    let (status, body) = request(app, "POST", &format!("/repos/{repo}/reconcile"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "reconcile start failed: {body}");
    let task_id = body["task_id"].as_str().unwrap().to_string();
    for _ in 0..400 {
        let (_, body) = request(app, "GET", &format!("/repos/{repo}/tasks/{task_id}"), None).await;
        if body["status"] == "done" {
            return;
        }
        assert_ne!(body["status"], "failed", "reconcile failed: {body}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("reconcile did not finish");
}

/// A directory carrying a rule keeps it when moved, and the watches placed for
/// its arrival follow the rule it carries — not the rules of the path it
/// arrived at, which knew nothing of it yet.
#[tokio::test]
async fn a_moved_directory_is_watched_by_the_rules_it_carries() {
    let app =
        routes::build(std::sync::Arc::new(common::watching_state_on(common::Regime::Inotify)));
    let root = TempDir::new("watch_moved_rule");
    std::fs::create_dir_all(root.join("big/inner")).unwrap();
    std::fs::create_dir_all(root.join("private/inner")).unwrap();
    let repo = init_repo(&app, &root).await;
    let root_uuid = root_metarecord(&app, &repo).await;
    put_field(&app, &repo, &root_uuid, "mf_watch", json!({"type": "bool", "value": true})).await;
    reconcile(&app, &repo).await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/watch/exceeded"),
        Some(json!({"path": "/big", "exceeded": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, private) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/tree/resolve-path"),
        Some(json!({"field": "mfr_path", "path": "/private"})),
    )
    .await;
    let private = private["uuid"].as_str().expect("/private is tracked").to_string();
    put_field(&app, &repo, &private, "mf_watch", json!({"type": "bool", "value": false})).await;

    std::fs::rename(root.join("big"), root.join("big2")).unwrap();
    std::fs::rename(root.join("private"), root.join("private2")).unwrap();

    // Once the moves are recorded, each rule is at its new path.
    let mut body = Value::Null;
    for _ in 0..200 {
        (_, body) = check_paths(&app, &repo, json!({"paths": ["/big2", "/private2"]})).await;
        if result_for(&body, "/big2")["reason"] == "excluded"
            && result_for(&body, "/private2")["reason"] == "untracked"
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(result_for(&body, "/big2")["reason"], json!("excluded"), "{body}");
    assert_eq!(result_for(&body, "/private2")["reason"], json!("untracked"), "{body}");

    let (_, body) = check_paths(
        &app,
        &repo,
        json!({"paths": ["/big2", "/big2/inner", "/private2", "/private2/inner"]}),
    )
    .await;
    for path in ["/big2", "/big2/inner", "/private2", "/private2/inner"] {
        assert_eq!(result_for(&body, path)["watched"], json!(false), "{path}: {body}");
    }
}
