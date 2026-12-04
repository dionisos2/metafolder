//! Integration tests for the task read endpoints (doc "Tasks"): per-repo and
//! global listing, single-task fetch, 404s. Tasks are seeded directly through
//! the public registry so these tests don't depend on reconcile/query wiring.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use metafolder_daemon::routes;
use metafolder_daemon::state::AppState;
use metafolder_daemon::tasks::TaskKind;
use serde_json::Value;
use tower::util::ServiceExt;
use uuid::Uuid;

mod common;
use common::TempDir;

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new(&format!("tasks_{prefix}"))
}

async fn request(app: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value =
        if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
    (status, value)
}

async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, "POST", uri, Some(body)).await
}

async fn send(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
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
    let value =
        if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
    (status, value)
}

/// Returns (router, state, repo_uuid hex, the guard keeping its root on disk —
/// a repository whose root is gone answers nothing).
fn app_with_repo(prefix: &str) -> (Router, Arc<AppState>, String, TempDir) {
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir(prefix);
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap();
    (app, state, repo.as_simple().to_string(), root)
}

#[tokio::test]
async fn list_repo_tasks_is_empty_initially() {
    let (app, _state, repo, _root) = app_with_repo("empty");
    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn list_repo_tasks_returns_seeded_task() {
    let (app, state, repo, _root) = app_with_repo("seed");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Reconcile);
    state.repo(repo_uuid).unwrap().tasks.mark_running(id);
    state.repo(repo_uuid).unwrap().tasks.set_progress(id, "fingerprint", Some(2), Some(10));

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
    assert_eq!(status, StatusCode::OK);
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let t = &arr[0];
    assert_eq!(t["id"].as_str().unwrap(), id.as_simple().to_string());
    assert_eq!(t["repo_uuid"].as_str().unwrap(), repo);
    assert_eq!(t["kind"], "reconcile");
    assert_eq!(t["status"], "running");
    assert_eq!(t["phase"], "fingerprint");
    assert_eq!(t["done"], 2);
    assert_eq!(t["total"], 10);
    assert!(t["started_at"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn get_single_task_by_id() {
    let (app, state, repo, _root) = app_with_repo("single");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Query);
    let hex = id.as_simple().to_string();

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/tasks/{hex}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"].as_str().unwrap(), hex);
    assert_eq!(body["kind"], "query");
    assert_eq!(body["status"], "pending");
}

#[tokio::test]
async fn get_unknown_task_is_404() {
    let (app, _state, repo, _root) = app_with_repo("ghost");
    let ghost = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "GET", &format!("/repos/{repo}/tasks/{ghost}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn tasks_on_unknown_repo_is_404() {
    let (app, _state, _repo, _root) = app_with_repo("norepo");
    let other = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "GET", &format!("/repos/{other}/tasks")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn query_registers_an_observable_task() {
    let (app, _state, repo, _root) = app_with_repo("queryobs");
    // A query is synchronous; its observation task is retained after completion.
    let (status, _) = post(
        &app,
        &format!("/repos/{repo}/query"),
        serde_json::json!({"query": {"type": "is_present", "field": "mfr_path"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
    assert_eq!(status, StatusCode::OK);
    let query_task = body
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "query")
        .expect("a query task is recorded");
    assert_eq!(query_task["status"], "done");
    // Observation-only: no result payload, counts unknown.
    assert!(query_task["result"].is_null());
    assert!(query_task["done"].is_null());
    assert!(query_task["total"].is_null());
}

/// The query's own phases reach its task (doc "Task status and progress"): a
/// finished query shows the last one it entered, here the assembly of the rows
/// it selected — not the "querying" it was registered with.
#[tokio::test]
async fn a_query_task_shows_the_phase_it_reached() {
    let (app, _state, repo, _root) = app_with_repo("queryphase");
    let mut seen = std::collections::HashSet::new();
    for (body, phase) in [
        (serde_json::json!({"query": {"type": "is_present", "field": "mfr_path"}}), "paging"),
        (
            serde_json::json!({"query": {"type": "is_present", "field": "mfr_path"}, "select": "*"}),
            "assembling",
        ),
    ] {
        let (status, _) = post(&app, &format!("/repos/{repo}/query"), body).await;
        assert_eq!(status, StatusCode::OK);
        let (_, tasks) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
        let latest = tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == "query" && !seen.contains(&t["id"]))
            .cloned()
            .expect("this query's task");
        seen.insert(latest["id"].clone());
        assert_eq!(latest["phase"], phase, "{latest}");
    }
}

/// Seeds a repo with a two-write log (root entry + one metarecord) and returns
/// the metarecord uuid; enough history to prune or roll back against.
async fn seed_history(app: &Router, repo: &str) -> String {
    let (status, body) = post(
        app,
        &format!("/repos/{repo}/metarecords"),
        serde_json::json!({"fields": [{"name": "s", "value": {"type": "int", "value": 1}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "seed create failed: {body}");
    let uuid = body["uuid"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/s"),
        Some(serde_json::json!({"value": {"type": "int", "value": 2}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "seed patch failed: {body}");
    uuid
}

#[tokio::test]
async fn prune_registers_an_observable_task() {
    let (app, _state, repo, _root) = app_with_repo("pruneobs");
    seed_history(&app, &repo).await;

    // Prune everything before the current HEAD (a synchronous, lock-holding
    // operation): its observation task must be recorded like a query's.
    let log = send(&app, "GET", &format!("/repos/{repo}/log"), None).await.1;
    let head = log["head"].as_i64().expect("head is set");
    let (status, body) = post(
        &app,
        &format!("/repos/{repo}/log/prune"),
        serde_json::json!({"mode": "before", "target": {"id": head}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "prune failed: {body}");

    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
    assert_eq!(status, StatusCode::OK);
    let task = body
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "prune")
        .expect("a prune task is recorded");
    assert_eq!(task["status"], "done");
    // Observation-only: the result travels with the prune response.
    assert!(task["result"].is_null());
    assert!(task["done"].is_null());
    assert!(task["total"].is_null());
}

/// Prune is a single atomic transaction with no cooperative
/// cancellation point, so its observation task is non-cancellable (400),
/// like `flush`/`load` and unlike `query`.
#[tokio::test]
async fn cancel_prune_task_is_400() {
    let (app, state, repo, _root) = app_with_repo("cancelnav");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    for kind in [TaskKind::Prune] {
        let id = state.repo(repo_uuid).unwrap().tasks.start(kind);
        state.repo(repo_uuid).unwrap().tasks.mark_running(id);
        let hex = id.as_simple().to_string();
        let (status, _) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind:?} must be non-cancellable");
    }
}

#[tokio::test]
async fn concurrent_reconcile_is_rejected_with_409() {
    let (app, state, repo, _root) = app_with_repo("dedup");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    // Occupy the reconcile slot with an active task.
    state.repo(repo_uuid).unwrap().tasks.start_unique(TaskKind::Reconcile).unwrap();

    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/reconcile")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn concurrent_duplicate_scan_is_rejected_with_409() {
    // Same rule as reconcile, and for the same reason: a second run would only
    // redo work already in progress (doc "Task concurrency").
    let (app, state, repo, _root) = app_with_repo("dupdedup");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    state.repo(repo_uuid).unwrap().tasks.start_unique(TaskKind::Duplicates).unwrap();

    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/duplicates/scan")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_duplicate_scan_task_is_cancellable() {
    // Unlike prune: hashes are committed in batches, so stopping keeps
    // the expensive work already done.
    let (app, state, repo, _root) = app_with_repo("dupcancel");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Duplicates);
    state.repo(repo_uuid).unwrap().tasks.mark_running(id);
    let hex = id.as_simple().to_string();
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(state.repo(repo_uuid).unwrap().tasks.is_cancel_requested(id));
}

#[tokio::test]
async fn cancel_active_reconcile_sets_the_flag_and_returns_the_task() {
    let (app, state, repo, _root) = app_with_repo("cancelok");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    // Seed a running reconcile (no real worker, so it stays running with the
    // flag set; the route's contract is what we assert here).
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Reconcile);
    state.repo(repo_uuid).unwrap().tasks.mark_running(id);
    let hex = id.as_simple().to_string();

    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"].as_str().unwrap(), hex);
    assert!(state.repo(repo_uuid).unwrap().tasks.is_cancel_requested(id));
}

#[tokio::test]
async fn cancel_flush_task_stops_it_and_pauses_ingestion() {
    // A flush is internal but its size is the user's doing, so it *is*
    // stoppable — and stopping it pauses the repository's tracking, or the next
    // event would start the very flush that was just stopped
    // (doc "Pausing the watcher").
    let (app, state, repo, _root) = app_with_repo("cancelflush");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Flush);
    state.repo(repo_uuid).unwrap().tasks.mark_running(id);
    let hex = id.as_simple().to_string();

    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"].as_str().unwrap(), hex);
    assert!(state.repo(repo_uuid).unwrap().tasks.is_cancel_requested(id));
    assert!(
        state.repo(repo_uuid).unwrap().is_ingestion_paused(),
        "stopping a flush pauses ingestion"
    );
}

#[tokio::test]
async fn cancel_load_task_is_400() {
    // `load` is a warmup with nothing to roll back: still not cancellable.
    let (app, state, repo, _root) = app_with_repo("cancelload");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Load);
    let hex = id.as_simple().to_string();
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cancel_terminal_task_is_409() {
    let (app, state, repo, _root) = app_with_repo("cancelterm");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Reconcile);
    state.repo(repo_uuid).unwrap().tasks.finish(id, None);
    let hex = id.as_simple().to_string();
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/tasks/{hex}/cancel")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cancel_unknown_task_is_404() {
    let (app, _state, repo, _root) = app_with_repo("cancelghost");
    let ghost = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/tasks/{ghost}/cancel")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn load_runs_an_observable_warmup_task() {
    // Loading a repository returns immediately and warms it (forest + query
    // index) in the background as an observable `load` task, so the GUI can show
    // a load progress bar (the point of the feature). Init then unload to get an
    // on-disk repo to load through the HTTP route.
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("loadwarmup");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);

    let (st, body) = post(&app, "/repos/load", serde_json::json!({ "root": root.path() })).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["repo_uuid"], repo, "load returns the uuid immediately");

    // The warmup is observable as a `load` task that reaches `done` (terminal
    // tasks are retained for a while, so polling catches it even when quick).
    let mut saw_load = false;
    for _ in 0..50 {
        let (_, tasks) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
        if let Some(t) = tasks.as_array().and_then(|a| a.iter().find(|t| t["kind"] == "load")) {
            saw_load = true;
            if t["status"] == "done" {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("did not observe a completed `load` task (saw one: {saw_load})");
}

#[tokio::test]
async fn load_response_carries_the_warmup_task_id() {
    // `mf repo load` waits for the warmup by polling its task; the load
    // response hands the task id back directly so the client does not have to
    // discover it through the task list (doc "Creating and loading a repository").
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("loadtaskid");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);

    let (st, body) = post(&app, "/repos/load", serde_json::json!({ "root": root.path() })).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let task_id = body["task_id"].as_str().expect("load returns the warmup task id");

    // The id resolves to the observable `load` task (terminal tasks are
    // retained for a while, so the fetch succeeds even when the warmup is
    // already finished).
    let (st, task) = request(&app, "GET", &format!("/repos/{repo}/tasks/{task_id}")).await;
    assert_eq!(st, StatusCode::OK, "{task}");
    assert_eq!(task["kind"], "load");
}

#[tokio::test]
async fn redundant_load_of_a_warm_repo_returns_no_task_id() {
    // Init warms synchronously, so re-loading an already-loaded warm repo
    // spawns no warmup: the response carries no task id (nothing to wait on).
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("loadwarm");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();

    let (st, body) = post(&app, "/repos/load", serde_json::json!({ "root": root.path() })).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["repo_uuid"], repo);
    assert!(body["task_id"].is_null(), "warm repo: no warmup task, got {}", body["task_id"]);
}

#[tokio::test]
async fn unload_is_refused_while_a_load_warmup_is_active() {
    // A `load` warmup holds the connection; unloading mid-warmup would leave the
    // database locked with no reachable task to wait on, so it is refused (409)
    // until the warmup finishes. Seed an active load task directly (a real
    // warmup of a tiny repo finishes too fast to observe).
    let (app, state, repo, _root) = app_with_repo("loadunload");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Load);
    state.repo(repo_uuid).unwrap().tasks.mark_running(id);

    let (status, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT, "unload must wait for the warmup");

    // Once the warmup completes, the unload succeeds.
    state.repo(repo_uuid).unwrap().tasks.finish(id, None);
    let (status, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "unload succeeds after the warmup finishes");
}

#[tokio::test]
async fn global_tasks_lists_across_repos() {
    let (app, state, repo, _root) = app_with_repo("global");
    let repo_uuid = Uuid::parse_str(&repo).unwrap();
    let id = state.repo(repo_uuid).unwrap().tasks.start(TaskKind::Reconcile);

    let (status, body) = request(&app, "GET", "/tasks").await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> =
        body.as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&id.as_simple().to_string().as_str()));
}

// ── A warming repository answers about itself, and nothing else ───────────────

/// While a repository is warming, its *state* is readable and its *data* is
/// not.
///
/// Until its load has applied what the filesystem did meanwhile, a repository
/// does not serve its data: a client is told so with `503`, and can watch the
/// `load` task to know when to come back (doc "Creating and loading a repository").
#[tokio::test]
async fn a_warming_repository_refuses_data_and_reports_its_state() {
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("warming");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let uuid = Uuid::parse_str(&repo).unwrap();
    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);

    // Registered but not warm: exactly the window `POST /repos/load` opens
    // before its background task has finished.
    let locator = metafolder_daemon::repo::RepoLocator::Root(root.path().to_path_buf());
    assert_eq!(state.load_repo(locator).unwrap(), uuid);

    let any = serde_json::json!({"query": {"type": "is_present", "field": "mfr_path"}});
    let (st, body) = post(&app, &format!("/repos/{repo}/query"), any.clone()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "a data query must be refused: {body}");
    let (st, body) = request(&app, "GET", &format!("/repos/{repo}/tree/roots")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "nor does any other data read: {body}");

    // Its state, however, is exactly what the client needs to wait.
    let (st, body) = request(&app, "GET", &format!("/repos/{repo}")).await;
    assert_eq!(st, StatusCode::OK, "the repository must describe itself: {body}");
    let (st, _) = request(&app, "GET", &format!("/repos/{repo}/tasks")).await;
    assert_eq!(st, StatusCode::OK, "its tasks must be readable");
    let (st, _) = request(&app, "GET", "/repos").await;
    assert_eq!(st, StatusCode::OK);

    // Once warm, it answers.
    state.repo(uuid).unwrap().warm(&|_, _, _| {}).unwrap();
    let (st, body) = post(&app, &format!("/repos/{repo}/query"), any).await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

/// Loads `root` with `in_memory` and waits for its `load` task to end.
#[cfg(all(unix, not(target_os = "macos")))] // holding a repository in memory needs a tmpfs
async fn load_in_memory(app: &Router, root: &std::path::Path, repo: &str) -> Value {
    let (st, body) =
        post(app, "/repos/load", serde_json::json!({ "root": root, "in_memory": true })).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let task_id = body["task_id"].as_str().expect("a fresh load has a task").to_string();
    for _ in 0..100 {
        let (_, task) = request(app, "GET", &format!("/repos/{repo}/tasks/{task_id}")).await;
        if task["status"] == "done" || task["status"] == "failed" {
            return task;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the load did not end");
}

#[cfg(all(unix, not(target_os = "macos")))] // holding a repository in memory needs a tmpfs
#[tokio::test]
async fn a_repository_loaded_in_memory_says_what_it_holds() {
    // doc "Holding a repository in memory": the store is copied into RAM at
    // load, and `GET /repos` says how much it takes there.
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("inmemory");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();

    // Loaded the ordinary way, nothing is said about memory.
    let (_, info) = request(&app, "GET", &format!("/repos/{repo}")).await;
    assert!(info["in_memory"].is_null(), "{info}");

    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);
    let task = load_in_memory(&app, root.path(), &repo).await;
    assert_eq!(task["status"], "done", "{task}");

    let (_, repos) = request(&app, "GET", "/repos").await;
    let listed = &repos.as_array().unwrap()[0]["in_memory"];
    assert!(listed["bytes"].as_u64().unwrap() > 0, "{listed}");

    // Writes still go to the disk: what is written is there after a reload.
    let (st, _) = post(
        &app,
        &format!("/repos/{repo}/metarecords"),
        serde_json::json!({"fields": [{"name": "note", "value": {"type": "string", "value": "kept"}}]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post(&app, "/repos/load", serde_json::json!({ "root": root.path() })).await;
    assert_eq!(st, StatusCode::OK);
    let mut found = Value::Null;
    for _ in 0..100 {
        let (st, body) = post(
            &app,
            &format!("/repos/{repo}/query"),
            serde_json::json!({
                "query": {"type": "is_present", "field": "note"},
                "limit": 1,
                "count": true,
            }),
        )
        .await;
        if st == StatusCode::OK {
            found = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(found["total"], 1, "{found}");
}

/// Off Unix and on macOS there is no tmpfs to hold a copy in: a load in
/// memory, and the switch, are refused at once with `400` and the reason
/// `GET /health` gives (doc "Holding a repository in memory"), and nothing is
/// left loaded.
#[cfg(not(all(unix, not(target_os = "macos"))))]
#[tokio::test]
async fn holding_in_memory_is_refused_where_there_is_no_tmpfs() {
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("inmemoryrefused");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let (_, health) = request(&app, "GET", "/health").await;
    let reason = health["in_memory_refused"].as_str().expect("a reason").to_string();

    let (st, body) =
        post(&app, &format!("/repos/{repo}/memory"), serde_json::json!({"in_memory": true})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], reason.as_str());

    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);
    let (st, body) =
        post(&app, "/repos/load", serde_json::json!({ "root": root.path(), "in_memory": true }))
            .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], reason.as_str());
    let (_, repos) = request(&app, "GET", "/repos").await;
    assert_eq!(repos, serde_json::json!([]), "nothing is left loaded");
}

#[cfg(all(unix, not(target_os = "macos")))] // holding a repository in memory needs a tmpfs
#[tokio::test]
async fn loading_in_memory_a_repository_already_loaded_otherwise_is_refused() {
    // Nothing would be read in: the load of an already loaded repository does
    // nothing. Said rather than silently answered 200.
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("inmemoryloaded");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let (st, body) =
        post(&app, "/repos/load", serde_json::json!({ "root": root.path(), "in_memory": true }))
            .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    // It names the switch that does it without unloading.
    assert!(body["error"].as_str().unwrap().contains("/memory"), "{body}");

    // Loaded in memory, loading it in memory again is the ordinary idempotent load.
    let (st, _) = post(&app, &format!("/repos/{repo}/unload"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);
    load_in_memory(&app, root.path(), &repo).await;
    let (st, body) =
        post(&app, "/repos/load", serde_json::json!({ "root": root.path(), "in_memory": true }))
            .await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_repository_taken_out_of_service_is_unloaded_and_says_why() {
    // doc "Holding a repository in memory": a copy that fell behind its disk
    // takes the repository out of service, as a lost root does.
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("outofservice");
    common::seed_config(&root);
    let uuid = state.init_repo(&root, None, None, false).unwrap();
    let repo = uuid.as_simple().to_string();
    state.repo(uuid).unwrap().take_out_of_service(Some("the memory is full".into()));

    let (st, body) = request(&app, "GET", &format!("/repos/{repo}/fields")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["error"].as_str().unwrap().contains("the memory is full"), "{body}");
    let mut lost = Value::Null;
    for _ in 0..100 {
        let (_, listed) = request(&app, "GET", "/repos?lost=true").await;
        if listed.as_array().is_some_and(|l| l.len() == 1) {
            lost = listed;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(lost[0]["lost"], true, "{lost}");
    assert_eq!(lost[0]["lost_reason"], "the memory is full", "{lost}");
    let (_, listed) = request(&app, "GET", "/repos").await;
    assert_eq!(listed, serde_json::json!([]));
    // Unloaded: its store let go, it loads again.
    let (st, body) = post(&app, "/repos/load", serde_json::json!({ "root": root.path() })).await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

/// `POST /repos/:repo/memory` with `in_memory`.
async fn set_memory(app: &Router, repo: &str, on: bool) -> (StatusCode, Value) {
    post(app, &format!("/repos/{repo}/memory"), serde_json::json!({ "in_memory": on })).await
}

#[cfg(all(unix, not(target_os = "macos")))] // holding a repository in memory needs a tmpfs
#[tokio::test]
async fn a_loaded_repository_is_held_in_memory_and_let_go_without_unloading() {
    // doc "Holding a repository in memory": the switch reads the store in (or
    // lets go of it) on the loaded repository, which keeps answering.
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("memoryswitch");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();

    let (st, info) = set_memory(&app, &repo, true).await;
    assert_eq!(st, StatusCode::OK, "{info}");
    assert!(info["in_memory"]["bytes"].as_u64().unwrap() > 0, "{info}");
    let (_, repos) = request(&app, "GET", "/repos").await;
    assert!(repos[0]["in_memory"]["bytes"].as_u64().unwrap() > 0, "{repos}");
    // Held, the load in memory is the ordinary idempotent one.
    let (st, body) =
        post(&app, "/repos/load", serde_json::json!({ "root": root.path(), "in_memory": true }))
            .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    // Asked twice, the same.
    let (st, again) = set_memory(&app, &repo, true).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(again["in_memory"], info["in_memory"]);

    let (st, info) = set_memory(&app, &repo, false).await;
    assert_eq!(st, StatusCode::OK, "{info}");
    assert!(info["in_memory"].is_null(), "{info}");
    let (_, repos) = request(&app, "GET", "/repos").await;
    assert!(repos[0]["in_memory"].is_null(), "{repos}");
    let (st, info) = set_memory(&app, &repo, false).await;
    assert_eq!(st, StatusCode::OK, "{info}");

    // It still answers, held or not.
    let (st, body) = post(
        &app,
        &format!("/repos/{repo}/metarecords"),
        serde_json::json!({"fields": [{"name": "note", "value": {"type": "string", "value": "x"}}]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_memory_switch_wants_a_known_repository_and_a_flag() {
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("memoryswitchbad");
    common::seed_config(&root);
    let repo = state.init_repo(&root, None, None, false).unwrap().as_simple().to_string();
    let (st, _) = set_memory(&app, &Uuid::new_v4().as_simple().to_string(), true).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = post(&app, &format!("/repos/{repo}/memory"), serde_json::json!({})).await;
    assert!(st.is_client_error(), "{st}");
}

#[tokio::test]
async fn the_repository_list_says_whether_each_repository_is_ready() {
    // A loaded repository answers its data routes with 503 until its warmup is
    // done; `GET /repos` says so, so a client offers to open it only once it
    // can be used (doc "Repository endpoints").
    let state = Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("listready");
    common::seed_config(&root);
    let uuid = state.init_repo(&root, None, None, false).unwrap();

    let ready = |list: &Value| list.as_array().unwrap()[0]["ready"].clone();
    let (_, list) = request(&app, "GET", "/repos").await;
    assert_eq!(ready(&list), Value::Bool(true), "init warms synchronously: {list}");

    // Registered by a load, not yet warm: listed, but not ready.
    state.unload_repo(uuid).unwrap();
    let loaded = state
        .load_repo(metafolder_daemon::repo::RepoLocator::Root(root.path().to_path_buf()))
        .unwrap();
    let (_, list) = request(&app, "GET", "/repos").await;
    assert_eq!(ready(&list), Value::Bool(false), "{list}");
    let (_, info) = request(&app, "GET", &format!("/repos/{}", loaded.as_simple())).await;
    assert_eq!(info["ready"], Value::Bool(false), "{info}");

    state.repo(loaded).unwrap().warm(&|_, _, _| {}).unwrap();
    let (_, list) = request(&app, "GET", "/repos").await;
    assert_eq!(ready(&list), Value::Bool(true), "{list}");
}
