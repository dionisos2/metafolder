//! Store maintenance over HTTP (doc "Storage"): `check`, `reindex`,
//! `compact`, backups by request and when due, and `restore`.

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

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new(&format!("kvserve_{prefix}"))
}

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

async fn setup(prefix: &str) -> (Router, String, TempDir, std::sync::Arc<AppState>) {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir(prefix);
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    (app, repo, root, state)
}

async fn create(app: &Router, repo: &str, fields: Value) -> String {
    let (status, body) = request(
        app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": fields})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    body["uuid"].as_str().unwrap().to_string()
}

/// `POST /repos/:repo/check` reports what no longer holds together (nothing,
/// here) and `POST /repos/:repo/reindex` derives again.
#[tokio::test]
async fn check_and_reindex() {
    let (app, repo, _root, _state) = setup("check").await;
    let tag = json!([{"name": "tag", "value": {"type": "string", "value": "kept"}}]);
    let kept = create(&app, &repo, tag).await;

    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/check"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"problems": []}));
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/reindex"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query = json!({"query": {"type": "eq", "field": "tag",
                                 "value": {"type": "string", "value": "kept"}}});
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/query"), Some(query)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([kept]), "answers after a reindex");
}

/// `POST /repos/:repo/compact` rewrites the store without its free pages and
/// answers both sizes; the repository answers and writes as before — but not
/// while it is held in memory (doc "Compacting a repository").
#[tokio::test]
async fn compact() {
    let (app, repo, _root, _state) = setup("compact").await;
    let tag = json!([{"name": "tag", "value": {"type": "string", "value": "kept"}}]);
    let kept = create(&app, &repo, tag.clone()).await;

    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/compact"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (before, after) = (body["before"].as_u64().unwrap(), body["after"].as_u64().unwrap());
    assert!(0 < after && after <= before, "{body}");
    let later = create(&app, &repo, tag).await;
    let query = json!({"query": {"type": "eq", "field": "tag",
                                 "value": {"type": "string", "value": "kept"}},
                       "sort": [{"field": "mfr_uuid"}]});
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/query"), Some(query)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut both = vec![kept, later];
    both.sort();
    assert_eq!(body, json!(both), "answers and writes after a compact");

    // Holding a repository in memory needs a tmpfs.
    if cfg!(all(unix, not(target_os = "macos"))) {
        let held = json!({"in_memory": true});
        let (status, body) =
            request(&app, "POST", &format!("/repos/{repo}/memory"), Some(held)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(&app, "POST", &format!("/repos/{repo}/compact"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("held in memory"), "{body}");
    }
}

/// `POST /repos/:repo/backup` takes a verified backup — by default under
/// `internal/backups/`, or into a new directory — and the automatic backups
/// of every loaded repository are taken when due.
#[tokio::test]
async fn backups_by_request_and_when_due() {
    let (app, repo, root, state) = setup("backup").await;
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/backup"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let path = std::path::PathBuf::from(body["path"].as_str().unwrap());
    // Under the root as the daemon writes it: canonical.
    let canonical = metafolder_core::fsentry::canonical(root.path()).unwrap();
    let backups = canonical.join(".metafolder").join("internal").join("backups");
    assert!(path.starts_with(backups), "{body}");
    assert!(path.join("backup.json").exists());

    let elsewhere = root.path().join("elsewhere");
    let to = json!({"to": elsewhere.to_str().unwrap()});
    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/backup"), Some(to.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(elsewhere.join("config.json").exists());
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/backup"), Some(to)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an existing directory is not overwritten");

    state.run_auto_backups();
    assert!(root.path().join(".metafolder/internal/backups/auto/backup.json").exists());
}

/// Two backups by request within the same second (the default directory is
/// named to the second) are two backups: the second never replaces the first.
#[tokio::test]
async fn two_backups_in_one_second_are_kept_apart() {
    let (app, repo, _root, _state) = setup("backup_twice").await;
    let mut paths = Vec::new();
    for _ in 0..3 {
        let (status, body) = request(&app, "POST", &format!("/repos/{repo}/backup"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        paths.push(std::path::PathBuf::from(body["path"].as_str().unwrap()));
    }
    for (i, path) in paths.iter().enumerate() {
        assert!(path.join("backup.json").exists(), "{}", path.display());
        assert!(!paths[..i].contains(path), "a new directory each time: {paths:?}");
    }
}

/// Initialises a repository with a `kept` note, takes a backup of it, then
/// writes a `lost` note.
async fn backed_up(app: &Router, root: &TempDir) -> String {
    common::seed_config(root);
    let (status, body) =
        request(app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    create(app, &repo, json!([{"name": "note", "value": {"type": "string", "value": "kept"}}]))
        .await;
    let (status, body) = request(app, "POST", &format!("/repos/{repo}/backup"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    create(app, &repo, json!([{"name": "note", "value": {"type": "string", "value": "lost"}}]))
        .await;
    repo
}

/// The notes a loaded repository answers, sorted.
async fn notes(app: &Router, repo: &str) -> Vec<String> {
    let query = json!({"query": {"type": "is_present", "field": "note"}, "select": ["note"]});
    let (status, body) = request(app, "POST", &format!("/repos/{repo}/query"), Some(query)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut out: Vec<String> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["fields"][0]["value"]["value"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

/// `POST /repos/:repo/restore` restores a loaded repository from its most
/// recent backup — unloaded, restored, loaded back — and a client of the
/// change feed sees the head move back.
#[tokio::test]
async fn a_loaded_repository_is_restored_and_answers() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("restore");
    let repo = backed_up(&app, &root).await;
    assert_eq!(notes(&app, &repo).await, ["kept", "lost"]);
    let (_, since) = request(&app, "GET", &format!("/repos/{repo}/log/since"), None).await;
    let head = since["head"].as_i64().unwrap();

    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/restore"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["repo_uuid"], json!(repo));
    assert!(body["backup"]["created_at_ms"].as_i64().is_some(), "{body}");
    assert!(body["old_store"].as_str().unwrap().contains("pre-restore-"), "{body}");
    assert_eq!(notes(&app, &repo).await, ["kept"]);

    let (_, since) =
        request(&app, "GET", &format!("/repos/{repo}/log/since?op={head}"), None).await;
    assert_ne!(since["head"].as_i64(), Some(head), "{since}");
    assert_eq!(since["operations"], json!([]), "{since}");
}

/// `POST /repos/restore` restores a repository named by its path — here one
/// whose store is gone, so it could not be loaded — and loads it.
#[tokio::test]
async fn an_unloadable_repository_is_restored_by_its_path() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("restore_path");
    let repo = backed_up(&app, &root).await;
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/unload"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    std::fs::remove_dir_all(root.join(".metafolder/internal/kv")).unwrap();
    let (status, _) =
        request(&app, "POST", "/repos/load", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_ne!(status, StatusCode::OK, "no store: no load");

    let (status, body) =
        request(&app, "POST", "/repos/restore", Some(json!({"root": root.to_str().unwrap()})))
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["repo_uuid"], json!(repo));
    assert_eq!(body["old_store"], Value::Null, "{body}");
    assert_eq!(notes(&app, &repo).await, ["kept"]);
}

/// The path form of a loaded repository takes the loaded route.
#[tokio::test]
async fn a_loaded_repository_is_restored_by_its_path_too() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("restore_loaded_path");
    let repo = backed_up(&app, &root).await;
    let (status, body) =
        request(&app, "POST", "/repos/restore", Some(json!({"root": root.to_str().unwrap()})))
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(notes(&app, &repo).await, ["kept"]);
}

#[tokio::test]
async fn a_restore_names_its_errors() {
    let state = std::sync::Arc::new(AppState::new(common::settings()));
    let app = routes::build(state.clone());
    let root = temp_dir("restore_errors");
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/restore"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no backup yet: {body}");
    let not_a_backup = root.join("nothing");
    std::fs::create_dir_all(&not_a_backup).unwrap();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/restore"),
        Some(json!({"from": not_a_backup.to_str().unwrap()})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(notes(&app, &repo).await, Vec::<String>::new(), "still loaded and answering");
}
