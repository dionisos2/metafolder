//! Integration tests for the HTTP API: repository management, metadata CRUD,
//! field operations, reserved-field enforcement, pagination.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use metafolder_daemon::routes;
use metafolder_daemon::state::AppState;
use serde_json::{json, Value};
use tower::util::ServiceExt;
use uuid::Uuid;

mod common;
use common::TempDir;

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new(&format!("http_{prefix}"))
}

fn app() -> Router {
    routes::build(std::sync::Arc::new(AppState::new(common::settings())))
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

/// Initialises a repository in a temp dir; returns (app, repo segment, root).
async fn app_with_repo(prefix: &str) -> (Router, String, TempDir) {
    let app = app();
    let root = temp_dir(prefix);
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    (app, repo, root)
}

/// Creates an entry and returns its full metadata object.
async fn create_metarecord(app: &Router, repo: &str, fields: Value) -> Value {
    let (status, body) = request(
        app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": fields})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    body
}

// ── Health and repository management ──────────────────────────────────────────

#[tokio::test]
async fn test_health() {
    let (status, body) = request(&app(), "GET", "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert!(body["version"].is_string());
    // The wire-protocol version a client checks for compatibility (doc "The wire protocol version").
    assert_eq!(body["api_version"], json!(metafolder_core::API_VERSION));
    assert_eq!(body["repos"], json!(0));
    // Whether a repository can be held in memory, and why not where it cannot
    // (doc "Holding a repository in memory"): a client greys the offer.
    if cfg!(all(unix, not(target_os = "macos"))) {
        assert_eq!(body.get("in_memory_refused"), Some(&Value::Null), "{body}");
    } else {
        assert!(body["in_memory_refused"].is_string(), "{body}");
    }
}

#[tokio::test]
async fn test_diagnostics_feed_serves_what_the_daemon_warned_about() {
    // The GUI is a separate process and cannot read the daemon's stderr, so the
    // warnings it prints are also served here (doc "Health and diagnostics").
    let app = app();
    // Start from the current head: the feed is process-wide, and other tests in
    // this binary may have recorded into it.
    let (_, head) = request(&app, "GET", "/diagnostics?since=0&limit=1000", None).await;
    let since = head["next_since"].as_u64().unwrap();

    metafolder_daemon::diagnostics::warn("watcher", "failed to watch /some/dir");
    metafolder_daemon::diagnostics::error("executor", "flush failed");

    let (status, body) = request(&app, "GET", &format!("/diagnostics?since={since}"), None).await;
    assert_eq!(status, StatusCode::OK);
    // Tests running alongside record into it too (a repository loaded without
    // a fanotify broker says so): read ours only.
    let ours = |body: &Value| -> Vec<Value> {
        let mine = ["failed to watch /some/dir", "flush failed"];
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| mine.iter().any(|m| e["message"] == json!(m)))
            .cloned()
            .collect()
    };
    let entries = ours(&body);
    assert_eq!(entries.len(), 2, "both warnings should be served: {body}");
    assert_eq!(entries[0]["scope"], json!("watcher"));
    assert_eq!(entries[0]["level"], json!("warning"));
    assert_eq!(entries[0]["message"], json!("failed to watch /some/dir"));
    assert_eq!(entries[1]["level"], json!("error"));
    assert!(entries[0]["at_ms"].as_i64().unwrap() > 0);

    // Resuming from where it said leaves nothing to read.
    let resume = body["next_since"].as_u64().unwrap();
    let (_, again) = request(&app, "GET", &format!("/diagnostics?since={resume}"), None).await;
    assert!(ours(&again).is_empty(), "{again}");
}

#[tokio::test]
async fn test_init_without_a_configuration_is_refused_and_creates_nothing() {
    // The configuration is installed by the client (`mf repo init`, the GUI)
    // before it asks; the daemon writes no configuration file of its own.
    let root = TempDir::new("http_init_noconfig");
    let (status, body) =
        request(&app(), "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("mf repo init"), "{body}");
    assert!(!root.join(".metafolder/config.json").exists());
    assert!(!root.join(".metafolder").join("internal").exists());
}

#[tokio::test]
async fn test_a_repository_without_its_metadata_map_does_not_load() {
    let (app, repo, root) = app_with_repo("nomap").await;
    request(&app, "POST", &format!("/repos/{repo}/unload"), None).await;
    let map = root.join(".metafolder/config/metadata-map.toml");
    std::fs::remove_file(&map).unwrap();

    let (status, body) =
        request(&app, "POST", "/repos/load", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("metadata-map.toml"), "{body}");
    // Nothing seeded it back.
    assert!(!map.exists());
}

#[tokio::test]
async fn test_a_repository_with_the_old_layout_names_the_migration() {
    let (app, repo, root) = app_with_repo("oldlayout").await;
    request(&app, "POST", &format!("/repos/{repo}/unload"), None).await;
    // Before `.metafolder/config/`, both files sat beside config.json.
    let metafolder = root.join(".metafolder");
    std::fs::rename(
        metafolder.join("config/metadata-map.toml"),
        metafolder.join("metadata-map.toml"),
    )
    .unwrap();
    std::fs::write(metafolder.join("schema.json"), "{\"version\": 1, \"groups\": []}").unwrap();
    std::fs::remove_dir_all(metafolder.join("config")).unwrap();

    let (status, body) =
        request(&app, "POST", "/repos/load", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("mf repo update-config"), "{body}");
}

#[tokio::test]
async fn test_the_schema_is_read_from_the_configuration_directory() {
    let (app, repo, root) = app_with_repo("schemadir").await;
    std::fs::write(
        root.join(".metafolder/config/schema.json"),
        r#"{"version": 1, "groups": [{"targets": "*", "constraints": [{"field": "n", "type": "int"}]}]}"#,
    )
    .unwrap();
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/schema/reload"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["groups"][0]["constraints"][0]["field"], "n", "{body}");
}

#[tokio::test]
async fn test_init_load_and_list_repos() {
    let (app, repo, root) = app_with_repo("repos").await;

    let (status, body) = request(&app, "GET", "/repos", None).await;
    assert_eq!(status, StatusCode::OK);
    let repos = body.as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["repo_uuid"].as_str().unwrap(), repo);
    assert_eq!(
        repos[0]["root"].as_str().unwrap(),
        metafolder_core::fsentry::canonical(&root).unwrap().to_str().unwrap()
    );
    assert!(repos[0]["name"].is_string());
    // The always-excluded directory, exposed so clients (e.g. the GUI
    // file-manager) can flag it without guessing the metafolder location.
    assert_eq!(
        repos[0]["internal_dir"].as_str().unwrap(),
        metafolder_core::fsentry::canonical(&root)
            .unwrap()
            .join(".metafolder")
            .join("internal")
            .to_str()
            .unwrap()
    );

    // Re-init → 409; re-load → same uuid (idempotent).
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].is_string());

    let (status, body) =
        request(&app, "POST", "/repos/load", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "load failed: {body}");
    assert_eq!(body["repo_uuid"].as_str().unwrap(), repo);
}

#[tokio::test]
async fn test_init_with_explicit_name_is_reflected_in_the_repo_list() {
    let app = app();
    let root = temp_dir("init_named_http");
    common::seed_config(&root);
    let (status, body) = request(
        &app,
        "POST",
        "/repos/init",
        Some(json!({"root": root.to_str().unwrap(), "name": "My Music"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");

    let (_, repos) = request(&app, "GET", "/repos", None).await;
    assert_eq!(repos[0]["name"].as_str().unwrap(), "My Music");
}

#[tokio::test]
async fn test_loading_a_duplicate_name_is_a_conflict() {
    let app = app();
    // Two distinct repositories sharing one explicit name.
    let root_a = temp_dir("dupname_a");
    let root_b = temp_dir("dupname_b");
    common::seed_config(&root_a);
    let (status, _) = request(
        &app,
        "POST",
        "/repos/init",
        Some(json!({"root": root_a.to_str().unwrap(), "name": "Shared"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A second repo with the same name must be rejected (names are unique among
    // loaded repos, so `mf -n <name>` resolves to one UUID).
    common::seed_config(&root_b);
    let (status, body) = request(
        &app,
        "POST",
        "/repos/init",
        Some(json!({"root": root_b.to_str().unwrap(), "name": "Shared"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate name should be 409: {body}");
    assert!(body["error"].as_str().unwrap().contains("Shared"));

    // Only the first repo is loaded.
    let (_, repos) = request(&app, "GET", "/repos", None).await;
    assert_eq!(repos.as_array().unwrap().len(), 1);

    // And the refusal created nothing: the same root takes another name.
    let (status, body) = request(
        &app,
        "POST",
        "/repos/init",
        Some(json!({"root": root_b.to_str().unwrap(), "name": "Other"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a refused init left a repository behind: {body}");
}

#[tokio::test]
async fn test_init_with_missing_root_is_bad_request() {
    let (status, body) =
        request(&app(), "POST", "/repos/init", Some(json!({"root": "/nonexistent/xyz"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
}

#[tokio::test]
async fn test_malformed_json_body_is_bad_request() {
    let app = app();
    let request_ = Request::builder()
        .method("POST")
        .uri("/repos/init")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let response = app.oneshot(request_).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(value["error"].is_string(), "errors must use the JSON error shape");
}

#[tokio::test]
async fn test_unknown_repo_is_not_found() {
    let app = app();
    let bogus = Uuid::new_v4().as_simple().to_string();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{bogus}/query"),
        Some(json!({"query": {"type": "is_present", "field": "x"}})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].is_string());
}

// ── MetaRecord CRUD ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_a_row_has_no_id_and_no_route_of_its_own() {
    let (app, repo, _root) = app_with_repo("no_row_id").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([{"name": "rating", "value": {"type": "int", "value": 5}}]),
    )
    .await;
    assert!(created["fields"][0].get("id").is_none(), "a field is its name and value: {created}");
    let uuid = created["uuid"].as_str().unwrap();
    let (_, read) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert!(read["fields"][0].get("id").is_none(), "a field is its name and value: {read}");

    // The routes by row id are gone (doc "Metarecord endpoints").
    for method in ["GET", "PATCH", "DELETE"] {
        let (status, _) = request(&app, method, &format!("/repos/{repo}/fields/1"), None).await;
        assert!(
            status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
            "{method} /fields/1 got {status}"
        );
    }
    let (_, read) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(read["fields"].as_array().unwrap().len(), 1, "nothing was written");
}

/// The `(name, value)` pairs of a metarecord answer, sorted: the order of
/// `fields` is unspecified.
fn pairs(record: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = record["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["name"].as_str().unwrap().to_string(), f["value"].to_string()))
        .collect();
    out.sort();
    out
}

fn string(text: &str) -> Value {
    json!({"type": "string", "value": text})
}

fn pair(name: &str, text: &str) -> (String, String) {
    (name.to_string(), string(text).to_string())
}

#[tokio::test]
async fn test_removing_one_value_leaves_the_others() {
    let (app, repo, _root) = app_with_repo("value_remove").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": string("jazz")},
            {"name": "tag", "value": string("live")},
        ]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();
    let field = format!("/repos/{repo}/metarecords/{uuid}/fields/tag");

    let (status, _) = request(&app, "DELETE", &field, Some(json!({"value": string("jazz")}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, values) = request(&app, "GET", &field, None).await;
    assert_eq!(values["values"], json!([string("live")]));

    // A value the field does not hold is not found, and nothing goes.
    let (status, _) = request(&app, "DELETE", &field, Some(json!({"value": string("jazz")}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, values) = request(&app, "GET", &field, None).await;
    assert_eq!(values["values"], json!([string("live")]));

    // A body that cannot be read is refused: it must not unset the field.
    let raw = Request::builder()
        .method("DELETE")
        .uri(&field)
        .header("content-type", "application/json")
        .body(Body::from("{\"value\": "))
        .unwrap();
    let response = app.clone().oneshot(raw).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let (_, values) = request(&app, "GET", &field, None).await;
    assert_eq!(values["values"], json!([string("live")]));

    // Without a value, the whole field goes, as before.
    let (status, _) = request(&app, "DELETE", &field, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, values) = request(&app, "GET", &field, None).await;
    assert_eq!(values["values"], json!([]));
}

#[tokio::test]
async fn test_replacing_a_value_by_another() {
    let (app, repo, _root) = app_with_repo("value_replace").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": string("jazz")},
            {"name": "tag", "value": string("live")},
            {"name": "note", "value": {"type": "nothing"}},
        ]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();
    let field = format!("/repos/{repo}/metarecords/{uuid}/fields/tag");

    let (status, record) = request(
        &app,
        "PATCH",
        &field,
        Some(json!({"value": string("jazz"), "to": string("blues")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "replace failed: {record}");
    let nothing = ("note".to_string(), json!({"type": "nothing"}).to_string());
    assert_eq!(pairs(&record), [nothing.clone(), pair("tag", "blues"), pair("tag", "live")]);

    // Onto a value the field already holds: the two merge (doc "No duplicate
    // rows").
    let (status, record) = request(
        &app,
        "PATCH",
        &field,
        Some(json!({"value": string("blues"), "to": string("live")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "merge failed: {record}");
    assert_eq!(pairs(&record), [nothing.clone(), pair("tag", "live")]);

    // A value the field does not hold is not found.
    let (status, _) = request(
        &app,
        "PATCH",
        &field,
        Some(json!({"value": string("jazz"), "to": string("rock")})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The field's type is still checked.
    let (status, _) = request(
        &app,
        "PATCH",
        &field,
        Some(json!({"value": string("live"), "to": {"type": "int", "value": 3}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // An absence takes a value, and a value becomes an absence.
    let note = format!("/repos/{repo}/metarecords/{uuid}/fields/note");
    let (status, record) = request(
        &app,
        "PATCH",
        &note,
        Some(json!({"value": {"type": "nothing"}, "to": string("seen")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "from nothing failed: {record}");
    assert_eq!(pairs(&record), [pair("note", "seen"), pair("tag", "live")]);
    let (status, record) = request(
        &app,
        "PATCH",
        &note,
        Some(json!({"value": string("seen"), "to": {"type": "nothing"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "to nothing failed: {record}");
    assert_eq!(pairs(&record), [nothing, pair("tag", "live")]);

    // Both values are required.
    let (status, _) = request(&app, "PATCH", &field, Some(json!({"value": string("live")}))).await;
    assert!(status.is_client_error(), "a replace without `to` got {status}");
}

#[tokio::test]
async fn test_a_replace_is_undone_as_one_write() {
    let (app, repo, _root) = app_with_repo("value_replace_log").await;
    let created =
        create_metarecord(&app, &repo, json!([{"name": "tag", "value": string("jazz")}])).await;
    let uuid = created["uuid"].as_str().unwrap();
    let (_, before) = request(&app, "GET", &format!("/repos/{repo}/log?limit=1000"), None).await;
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(json!({"value": string("jazz"), "to": string("blues")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, after) = request(&app, "GET", &format!("/repos/{repo}/log?limit=1000"), None).await;
    let log_contexts = |log: &Value| {
        let mut ids: Vec<i64> = log["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["log_context_id"].as_i64().unwrap())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    };
    assert_eq!(
        log_contexts(&after),
        log_contexts(&before) + 1,
        "a replace is one write, under one log context"
    );
}

#[tokio::test]
async fn test_renaming_a_field_moves_every_value() {
    let (app, repo, _root) = app_with_repo("field_rename").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": string("jazz")},
            {"name": "tag", "value": string("live")},
            {"name": "genre", "value": string("bop")},
            {"name": "rating", "value": {"type": "int", "value": 4}},
        ]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();
    let base = format!("/repos/{repo}/metarecords/{uuid}/fields");
    let rating = ("rating".to_string(), json!({"type": "int", "value": 4}).to_string());

    let (status, record) =
        request(&app, "POST", &format!("{base}/tag/rename"), Some(json!({"to": "label"}))).await;
    assert_eq!(status, StatusCode::OK, "rename failed: {record}");
    assert_eq!(
        pairs(&record),
        [pair("genre", "bop"), pair("label", "jazz"), pair("label", "live"), rating.clone()]
    );

    // Onto a name the metarecord already holds: refused, nothing moves.
    let (status, _) =
        request(&app, "POST", &format!("{base}/label/rename"), Some(json!({"to": "genre"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, record) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(
        pairs(&record),
        [pair("genre", "bop"), pair("label", "jazz"), pair("label", "live"), rating]
    );

    // A field the metarecord does not hold is not found.
    let (status, _) =
        request(&app, "POST", &format!("{base}/tag/rename"), Some(json!({"to": "other"}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The new name's established type is checked: `rating` is an int
    // elsewhere in the repository.
    create_metarecord(&app, &repo, json!([{"name": "score", "value": string("high")}])).await;
    let (status, _) =
        request(&app, "POST", &format!("{base}/rating/rename"), Some(json!({"to": "score"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A reserved name needs force, on either side.
    let (status, _) =
        request(&app, "POST", &format!("{base}/genre/rename"), Some(json!({"to": "mf_x"}))).await;
    assert!(status.is_client_error(), "a reserved target got {status}");
}

#[tokio::test]
async fn test_create_get_delete_metarecord() {
    let (app, repo, _root) = app_with_repo("crud").await;

    let created = create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "rating", "value": {"type": "int", "value": 5}},
            {"name": "tag", "value": {"type": "string", "value": "jazz"}},
            {"name": "note", "value": {"type": "nothing"}}
        ]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();
    assert!(created["version"].is_u64(), "the create reports the version it stored");
    assert!(created.get("db_ids").is_none(), "db_ids is removed from the wire form");
    assert_eq!(created["fields"].as_array().unwrap().len(), 3);

    let (status, got) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, created);

    let (status, _) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// The filesystem root metarecord anchors every path in the repository: without
// it no lookup resolves ("filesystem root entry missing"), and unlike any other
// metarecord it cannot simply be re-created — a fresh one gets a fresh uuid,
// and every child names the old one. So no deletion may take it, by any path
// (doc "Referential integrity of a forest").
#[tokio::test]
async fn test_the_repository_root_metarecord_cannot_be_deleted() {
    let (app, repo, _root) = app_with_repo("root_kept").await;

    // The root metarecord: the `mfr_path` forest root named "" (doc "TreeRef path conventions"
    // "The root directory metarecord").
    let (status, roots) =
        request(&app, "GET", &format!("/repos/{repo}/tree/roots?field=mfr_path"), None).await;
    assert_eq!(status, StatusCode::OK, "tree roots failed: {roots}");
    let root_uuid = roots
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == json!(""))
        .and_then(|r| r["uuid"].as_str())
        .expect("the filesystem forest has a root")
        .to_string();

    // An ordinary metarecord, named alongside the root in one query delete: a
    // refused delete is atomic and leaves it alone too.
    let other =
        create_metarecord(&app, &repo, json!([])).await["uuid"].as_str().unwrap().to_string();

    for (method, path, body) in [
        ("DELETE", format!("/repos/{repo}/metarecords/{root_uuid}"), None),
        (
            "POST",
            format!("/repos/{repo}/query/delete"),
            Some(json!({"query": {"type": "uuid_in", "uuids": [root_uuid, other]}})),
        ),
        ("POST", format!("/repos/{repo}/metarecords/trash"), Some(json!({"uuids": [root_uuid]}))),
    ] {
        let (status, body) = request(&app, method, &path, body).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{method} {path} must refuse to delete the root: {body}"
        );
        let (status, _) =
            request(&app, "GET", &format!("/repos/{repo}/metarecords/{root_uuid}"), None).await;
        assert_eq!(status, StatusCode::OK, "the root metarecord survived {method} {path}");
    }

    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{other}"), None).await;
    assert_eq!(status, StatusCode::OK, "the refused query delete deleted nothing at all");

    // Deleting an ordinary metarecord is unchanged.
    let (status, _) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{other}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn test_get_unknown_record_is_not_found() {
    let (app, repo, _root) = app_with_repo("get404").await;
    let bogus = Uuid::new_v4().as_simple().to_string();
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{bogus}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_patch_sets_field_and_bumps_version() {
    let (app, repo, _root) = app_with_repo("patch").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": {"type": "string", "value": "jazz"}},
            {"name": "tag", "value": {"type": "string", "value": "live"}}
        ]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();

    let (status, updated) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(json!({"value": {"type": "string", "value": "blues"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(updated["version"], created["version"], "the write moves the version");
    let tags: Vec<&Value> =
        updated["fields"].as_array().unwrap().iter().filter(|f| f["name"] == "tag").collect();
    assert_eq!(tags.len(), 1, "set_field must collapse the multi-map");
    assert_eq!(tags[0]["value"]["value"], "blues");

    // PATCH on a missing entry → 404.
    let bogus = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{bogus}/fields/tag"),
        Some(json!({"value": {"type": "string", "value": "x"}})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_field_append_replace_delete() {
    let (app, repo, _root) = app_with_repo("fields").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([{"name": "tag", "value": {"type": "string", "value": "jazz"}}]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();

    // Append keeps the existing row.
    let (status, updated) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords/{uuid}/fields"),
        Some(json!({"name": "tag", "value": {"type": "string", "value": "live"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fields = updated["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    let tag = format!("/repos/{repo}/metarecords/{uuid}/fields/tag");
    let string = |text: &str| json!({"type": "string", "value": text});

    // PATCH replaces that single value.
    let (status, updated) = request(
        &app,
        "PATCH",
        &tag,
        Some(json!({"value": string("live"), "to": string("studio")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch failed: {updated}");
    let fields = updated["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert!(fields.iter().any(|f| f["value"]["value"] == "studio"));
    assert!(!fields.iter().any(|f| f["value"]["value"] == "live"));

    // A value the field does not hold → 404.
    let (status, _) =
        request(&app, "PATCH", &tag, Some(json!({"value": string("live"), "to": string("x")})))
            .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // DELETE the value.
    let (status, _) = request(&app, "DELETE", &tag, Some(json!({"value": string("studio")}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(got["fields"].as_array().unwrap().len(), 1);
}

// ── Reserved fields ───────────────────────────────────────────────────────────

#[tokio::test]
async fn test_reserved_fields_require_force() {
    let (app, repo, _root) = app_with_repo("reserved").await;

    // Creating with an mfr_* field without force → 400.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": [{"name": "mfr_size", "value": {"type": "int", "value": 10}}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");

    // Same with force → ok.
    let (status, created) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({
            "force": true,
            "fields": [{"name": "mfr_size", "value": {"type": "int", "value": 10}}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "got: {created}");
    let uuid = created["uuid"].as_str().unwrap();

    // PATCH on mfr_* without force → 400; with force → ok.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/mfr_size"),
        Some(json!({"value": {"type": "int", "value": 20}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/mfr_size"),
        Some(json!({"value": {"type": "int", "value": 20}, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Unknown mf_* name is always rejected.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/mf_typo"),
        Some(json!({"value": {"type": "bool", "value": true}, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Removing a value of a reserved field requires force in the body.
    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    let held = got["fields"].as_array().unwrap().iter().find(|f| f["name"] == "mfr_size").unwrap();
    let size = format!("/repos/{repo}/metarecords/{uuid}/fields/mfr_size");
    let (status, _) = request(&app, "DELETE", &size, Some(json!({"value": held["value"]}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) =
        request(&app, "DELETE", &size, Some(json!({"value": held["value"], "force": true}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

// ── TreeRef validation through the API ────────────────────────────────────────

#[tokio::test]
async fn test_tree_ref_validation_is_bad_request() {
    let (app, repo, _root) = app_with_repo("treeref").await;
    let parent = Uuid::new_v4().as_simple().to_string();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": [{"name": "parent",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": "x"}}}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");
}

#[tokio::test]
async fn test_a_second_tree_position_is_bad_request() {
    // doc "One position per forest".
    let (app, repo, _root) = app_with_repo("second_position").await;
    let tree = |parent: Option<&str>, name: &str| json!({"name": "tag", "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}});
    let uuid = |v: &Value| v["uuid"].as_str().unwrap().to_string();
    let tags = uuid(&create_metarecord(&app, &repo, json!([tree(None, "tags")])).await);
    let red = uuid(&create_metarecord(&app, &repo, json!([tree(Some(&tags), "red")])).await);
    let blue = uuid(&create_metarecord(&app, &repo, json!([tree(Some(&tags), "blue")])).await);
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": [tree(Some(&red), "x"), tree(Some(&blue), "x")]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "got: {body}");
    assert!(body["error"].as_str().unwrap().contains("one position per forest"), "{body}");
}

#[tokio::test]
async fn test_tree_resolve_endpoint() {
    let (app, repo, _root_dir) = app_with_repo("treeresolve").await;
    // A custom (non-reserved) TreeRef field: the endpoint is general, mfr_path
    // is only the default. The repo already owns the mfr_path root.
    let treeref = |parent: Option<&str>, name: &str| {
        json!([{"name": "cat",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}}])
    };
    let uuid = |m: Value| m["uuid"].as_str().unwrap().to_string();
    let all = uuid(create_metarecord(&app, &repo, treeref(None, "all")).await);
    let music = uuid(create_metarecord(&app, &repo, treeref(Some(&all), "music")).await);
    let jazz = uuid(create_metarecord(&app, &repo, treeref(Some(&music), "jazz")).await);

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query/fields/resolve-tree"),
        Some(json!({"query": {"type": "uuid_in", "uuids": [jazz, music]}, "field": "cat"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(body[&jazz], json!(["all/music/jazz"]));
    assert_eq!(body[&music], json!(["all/music"]));

    // `field` defaults to mfr_path, which `jazz` does not carry → empty array.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query/fields/resolve-tree"),
        Some(json!({"query": {"type": "uuid_in", "uuids": [jazz]}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[&jazz], json!([]));
}

#[tokio::test]
async fn test_read_a_named_set_via_uuid_in() {
    let (app, repo, _root_dir) = app_with_repo("uuidinread").await;
    let uuid = |m: Value| m["uuid"].as_str().unwrap().to_string();
    let a = uuid(
        create_metarecord(
            &app,
            &repo,
            json!([{"name": "rating", "value": {"type": "int", "value": 5}}]),
        )
        .await,
    );
    let b = uuid(
        create_metarecord(
            &app,
            &repo,
            json!([{"name": "genre", "value": {"type": "string", "value": "jazz"}}]),
        )
        .await,
    );
    let missing = Uuid::new_v4().as_simple().to_string();

    // Reading several metarecords by name = a uuid_in query (no batch endpoint).
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query"),
        Some(json!({"query": {"type": "uuid_in", "uuids": [a, b, missing]}, "select": "*"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let objs = body.as_array().unwrap();
    assert_eq!(objs.len(), 2, "unknown uuid is omitted");
    let by_uuid = |u: &str| objs.iter().find(|o| o["uuid"] == json!(u)).unwrap();
    assert_eq!(by_uuid(&a)["uuid"], json!(a));
    assert_eq!(by_uuid(&b)["fields"][0]["name"], json!("genre"));
}

// ── Listing and pagination ────────────────────────────────────────────────────

#[tokio::test]
async fn test_list_metadata_plain_and_paginated() {
    let (app, repo, _root) = app_with_repo("page").await;
    for i in 0..5 {
        create_metarecord(
            &app,
            &repo,
            json!([{"name": "i", "value": {"type": "int", "value": i}}]),
        )
        .await;
    }

    // "List all" is a match-all query (is_unknown on a never-used field matches
    // the whole universe). Without limit: plain array (5 + the root entry).
    let all_q = json!({"type": "is_unknown", "field": "__never__"});
    let query = |body: Value| {
        let app = app.clone();
        let repo = repo.clone();
        async move { request(&app, "POST", &format!("/repos/{repo}/query"), Some(body)).await }
    };
    let (status, body) = query(json!({"query": all_q})).await;
    assert_eq!(status, StatusCode::OK);
    let all: Vec<String> =
        body.as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert_eq!(all.len(), 6);

    // Paginated: pages of 4, then 2, then done.
    let (status, page1) = query(json!({"query": all_q, "limit": 4})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["results"].as_array().unwrap().len(), 4);
    let cursor = page1["next_cursor"].as_str().expect("next_cursor expected").to_string();

    let (status, page2) = query(json!({"query": all_q, "limit": 4, "cursor": cursor})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["results"].as_array().unwrap().len(), 2);
    assert!(page2["next_cursor"].is_null());

    let combined: Vec<String> = page1["results"]
        .as_array()
        .unwrap()
        .iter()
        .chain(page2["results"].as_array().unwrap())
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(combined.len(), 6);
    let _ = &combined;

    // Invalid cursor → 400.
    let (status, _) = query(json!({"query": all_q, "limit": 4, "cursor": "zzz"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ── One value type per field name + retype ─────────────────────────────────────

#[tokio::test]
async fn test_conflicting_value_type_rejected() {
    let (app, repo, _root) = app_with_repo("typeconflict").await;
    create_metarecord(
        &app,
        &repo,
        json!([{"name": "rating", "value": {"type": "int", "value": 5}}]),
    )
    .await;
    // A String write to the now-Int field is rejected.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": [{"name": "rating", "value": {"type": "string", "value": "x"}}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
}

#[tokio::test]
async fn test_retype_endpoint_converts_and_relocks() {
    let (app, repo, _root) = app_with_repo("retype").await;
    let m = create_metarecord(
        &app,
        &repo,
        json!([{"name": "rating", "value": {"type": "int", "value": 5}}]),
    )
    .await;
    let uuid = m["uuid"].as_str().unwrap().to_string();

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/retype"),
        Some(json!({"name": "rating", "to": "string"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["converted"], 1);
    assert_eq!(body["fallback_count"], 0);

    // The value now reads back as a string.
    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    let rating = got["fields"].as_array().unwrap().iter().find(|f| f["name"] == "rating").unwrap();
    assert_eq!(rating["value"]["type"], "string");
    assert_eq!(rating["value"]["value"], "5");

    // The field is String repo-wide now: an Int write is rejected.
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"fields": [{"name": "rating", "value": {"type": "int", "value": 1}}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_retype_endpoint_to_tree_ref() {
    let (app, repo, _root) = app_with_repo("retypetree").await;
    // A string field holding a root path "/tags" becomes a TreeRef root node.
    let m = create_metarecord(
        &app,
        &repo,
        json!([{"name": "cat", "value": {"type": "string", "value": "/tags"}}]),
    )
    .await;
    let uuid = m["uuid"].as_str().unwrap().to_string();

    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/retype"),
        Some(json!({"name": "cat", "to": "tree_ref"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["converted"], 1);
    assert_eq!(body["fallback_count"], 0);

    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    let cat = got["fields"].as_array().unwrap().iter().find(|f| f["name"] == "cat").unwrap();
    assert_eq!(cat["value"]["type"], "tree_ref");
    assert_eq!(cat["value"]["value"]["name"], "tags");
    assert_eq!(cat["value"]["value"]["parent"], serde_json::Value::Null);
}

#[tokio::test]
async fn test_retype_rejects_reserved_and_unknown_type() {
    let (app, repo, _root) = app_with_repo("retyperej").await;
    // Reserved field: rejected unconditionally.
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/retype"),
        Some(json!({"name": "mfr_size", "to": "string"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Unknown target type: rejected (the reference types are now valid targets,
    // so an unknown name must be one that maps to no value type at all).
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/retype"),
        Some(json!({"name": "anything", "to": "bogus"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unload_removes_repo_and_releases_the_lock() {
    let (app, repo, root) = app_with_repo("unload").await;

    // It is loaded and listed.
    let (_, before) = request(&app, "GET", "/repos", None).await;
    assert_eq!(before.as_array().unwrap().len(), 1);

    // Unload it: 200 with the repo uuid.
    let (status, body) = request(&app, "POST", &format!("/repos/{repo}/unload"), None).await;
    assert_eq!(status, StatusCode::OK, "unload failed: {body}");
    assert_eq!(body["repo_uuid"].as_str().unwrap(), repo);

    // No longer listed; repo-scoped calls now 404.
    let (_, after) = request(&app, "GET", "/repos", None).await;
    assert!(after.as_array().unwrap().is_empty(), "still listed: {after}");
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query"),
        Some(json!({"query": {"type": "is_present", "field": "x"}})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unloading again is a 404 (it is gone).
    let (status, _) = request(&app, "POST", &format!("/repos/{repo}/unload"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The store's exclusive lock was released: the same root loads again.
    let (status, body) =
        request(&app, "POST", "/repos/load", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "reload failed: {body}");
    assert_eq!(body["repo_uuid"].as_str().unwrap(), repo);
}

#[tokio::test]
async fn unload_unknown_repo_is_404() {
    let app = app();
    let ghost = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "POST", &format!("/repos/{ghost}/unload"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── New resource endpoints (target API) ───────────────────────────────────────

#[tokio::test]
async fn test_repo_info_and_rename() {
    let (app, repo, _root) = app_with_repo("repoinfo").await;

    // GET one repo's info.
    let (status, info) = request(&app, "GET", &format!("/repos/{repo}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["repo_uuid"].as_str().unwrap(), repo);
    let original = info["name"].as_str().unwrap().to_string();

    // PATCH renames it; GET reflects the new name.
    let (status, renamed) =
        request(&app, "PATCH", &format!("/repos/{repo}"), Some(json!({"name": "fresh-name"})))
            .await;
    assert_eq!(status, StatusCode::OK, "rename failed: {renamed}");
    assert_eq!(renamed["name"], "fresh-name");
    assert_ne!(renamed["name"].as_str().unwrap(), original);

    // A second repo cannot take the same name (409).
    let other = temp_dir("repoinfo_other");
    common::seed_config(&other);
    let (_, ob) =
        request(&app, "POST", "/repos/init", Some(json!({"root": other.to_str().unwrap()}))).await;
    let other_repo = ob["repo_uuid"].as_str().unwrap().to_string();
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/repos/{other_repo}"),
        Some(json!({"name": "fresh-name"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Unknown repo → 404.
    let ghost = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(&app, "GET", &format!("/repos/{ghost}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_record_field_by_name_get_set_unset() {
    let (app, repo, _root) = app_with_repo("fieldbyname").await;
    let created = create_metarecord(
        &app,
        &repo,
        json!([{"name": "tag", "value": {"type": "string", "value": "jazz"}}]),
    )
    .await;
    let uuid = created["uuid"].as_str().unwrap();

    // GET the field's values.
    let (status, got) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["values"].as_array().unwrap().len(), 1);
    assert_eq!(got["values"][0]["value"], "jazz");

    // PUT (set) with multiple values replaces all rows.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(
            json!({"values": [{"type": "string", "value": "a"}, {"type": "string", "value": "b"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, got) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"), None).await;
    assert_eq!(got["values"].as_array().unwrap().len(), 2);

    // DELETE (unset) removes the field entirely.
    let (status, _) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"), None)
            .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, got) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"), None).await;
    assert_eq!(got["values"].as_array().unwrap().len(), 0, "field is now unknown");
}

// ── Field-name enumeration (GET /repos/:repo/fields) ──────────────────────────

/// Collects the response into a set of "name:type" strings for order-free
/// membership assertions.
fn field_pairs(body: &Value) -> std::collections::HashSet<String> {
    body.as_array()
        .unwrap()
        .iter()
        .map(|e| format!("{}:{}", e["name"].as_str().unwrap(), e["type"].as_str().unwrap()))
        .collect()
}

#[tokio::test]
async fn test_tree_roots_lists_forest_roots() {
    let (app, repo, _root) = app_with_repo("treeroots").await;
    let treeref = |parent: Option<&str>, name: &str| {
        json!([{"name": "cat",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}}])
    };
    let id = |m: Value| m["uuid"].as_str().unwrap().to_string();

    let music = id(create_metarecord(&app, &repo, treeref(None, "music")).await);
    let _books = id(create_metarecord(&app, &repo, treeref(None, "books")).await);
    // A child of `music` — must NOT be reported as a root.
    create_metarecord(&app, &repo, treeref(Some(&music), "rock")).await;

    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/tree/roots?field=cat"), None).await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let names: Vec<&str> =
        body.as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["books", "music"], "roots, sorted by name; no children");
    // The reported root carries its uuid.
    let music_entry = body.as_array().unwrap().iter().find(|e| e["name"] == "music").unwrap();
    assert_eq!(music_entry["uuid"].as_str().unwrap(), music);

    // mfr_path: the single init-time root metarecord, named "".
    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/tree/roots?field=mfr_path"), None).await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(body.as_array().unwrap().len(), 1, "one mfr_path root: {body}");
    assert_eq!(body[0]["name"], "");
}

#[tokio::test]
async fn test_tree_children_lists_direct_children() {
    let (app, repo, _root) = app_with_repo("treechildren").await;
    let treeref = |parent: Option<&str>, name: &str| {
        json!([{"name": "cat",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}}])
    };
    let id = |m: Value| m["uuid"].as_str().unwrap().to_string();

    let music = id(create_metarecord(&app, &repo, treeref(None, "music")).await);
    let jazz = id(create_metarecord(&app, &repo, treeref(Some(&music), "jazz").clone()).await);
    let rock = id(create_metarecord(&app, &repo, treeref(Some(&music), "rock")).await);

    // The direct children of `music`, ordered by name, each with its uuid.
    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/tree/children?field=cat&uuid={music}"), None)
            .await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let entries = body.as_array().unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["jazz", "rock"], "direct children only, sorted by name");
    let by_name = |n: &str| {
        entries.iter().find(|e| e["name"] == n).unwrap()["uuid"].as_str().unwrap().to_string()
    };
    assert_eq!(by_name("jazz"), jazz);
    assert_eq!(by_name("rock"), rock);

    // A leaf has no children.
    let (_, leaf) =
        request(&app, "GET", &format!("/repos/{repo}/tree/children?field=cat&uuid={jazz}"), None)
            .await;
    assert_eq!(leaf.as_array().unwrap().len(), 0, "a leaf has no children: {leaf}");
}

#[tokio::test]
async fn test_list_fields_distinct_names_and_types() {
    let (app, repo, _root) = app_with_repo("listfields").await;

    // A few metarecords with assorted field types. `tag` (ref) appears on two
    // metarecords — it must be reported once. `note` is set to Nothing — an
    // explicit absence, which must be excluded from the enumeration.
    let target =
        create_metarecord(&app, &repo, json!([])).await["uuid"].as_str().unwrap().to_string();
    create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": {"type": "ref", "value": target}},
            {"name": "rating", "value": {"type": "int", "value": 5}},
            {"name": "genre", "value": {"type": "string", "value": "jazz"}},
        ]),
    )
    .await;
    create_metarecord(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": {"type": "ref", "value": target}},
            {"name": "category", "value": {"type": "tree_ref", "value": {"parent": null, "name": "music"}}},
            {"name": "note", "value": {"type": "nothing"}},
        ]),
    )
    .await;

    // Unfiltered: every distinct (name, type) of the repo's metarecords.
    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/fields"), None).await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let pairs = field_pairs(&body);
    for expected in [
        "tag:ref",
        "rating:int",
        "genre:string",
        "category:tree_ref",
        // The init-time root metarecord contributes these. (It carries no
        // mf_ignore any more — those patterns are applied client-side.)
        "mfr_path:tree_ref",
        "mfr_type:string",
        "mf_watch:bool",
    ] {
        assert!(pairs.contains(expected), "missing {expected} in {pairs:?}");
    }
    // `tag` reported exactly once despite two rows; Nothing rows excluded.
    assert_eq!(body.as_array().unwrap().iter().filter(|e| e["name"] == "tag").count(), 1);
    assert!(!pairs.iter().any(|p| p.starts_with("note:")), "Nothing field must be excluded");

    // Filtered by type: only TreeRef field names.
    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/fields?type=tree_ref"), None).await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let pairs = field_pairs(&body);
    assert!(pairs.contains("category:tree_ref"));
    assert!(pairs.contains("mfr_path:tree_ref"));
    assert!(body.as_array().unwrap().iter().all(|e| e["type"] == "tree_ref"), "got: {body}");

    // Filtered by type: only Ref field names.
    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/fields?type=ref"), None).await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(field_pairs(&body), std::collections::HashSet::from(["tag:ref".to_string()]));
}

#[tokio::test]
async fn test_list_fields_sees_a_field_added_by_a_write() {
    let (app, repo, _root) = app_with_repo("fieldsafterwrite").await;
    create_metarecord(
        &app,
        &repo,
        json!([{"name": "genre", "value": {"type": "string", "value": "jazz"}}]),
    )
    .await;
    let (_, before) = request(&app, "GET", &format!("/repos/{repo}/fields"), None).await;
    assert!(field_pairs(&before).contains("genre:string"), "{before}");

    // A field added by a later write is in the next catalog.
    create_metarecord(
        &app,
        &repo,
        json!([{"name": "brandnew", "value": {"type": "string", "value": "x"}}]),
    )
    .await;
    let (_, after) = request(&app, "GET", &format!("/repos/{repo}/fields"), None).await;
    assert!(
        field_pairs(&after).contains("brandnew:string"),
        "a field added by a write must appear: {after}"
    );
}

#[tokio::test]
async fn test_direct_resolve_tree_one_record() {
    let (app, repo, _root) = app_with_repo("resolveone").await;
    let treeref = |parent: Option<&str>, name: &str| {
        json!([{"name": "cat",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}}])
    };
    let id = |m: Value| m["uuid"].as_str().unwrap().to_string();
    let all = id(create_metarecord(&app, &repo, treeref(None, "all")).await);
    let music = id(create_metarecord(&app, &repo, treeref(Some(&all), "music")).await);

    let (status, body) = request(
        &app,
        "GET",
        &format!("/repos/{repo}/metarecords/{music}/fields/cat/resolve-tree"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(body["paths"], json!(["all/music"]));
}

#[tokio::test]
async fn test_resolve_tree_path_to_uuid() {
    // The inverse of resolve-tree: a repo-root-relative path resolves to the
    // uuid of the node at that path (used to set a TreeRef value from a path).
    let (app, repo, _root) = app_with_repo("resolvepath").await;
    let treeref = |parent: Option<&str>, name: &str| {
        json!([{"name": "cat",
            "value": {"type": "tree_ref", "value": {"parent": parent, "name": name}}}])
    };
    let id = |m: Value| m["uuid"].as_str().unwrap().to_string();
    let all = id(create_metarecord(&app, &repo, treeref(None, "all")).await);
    let music = id(create_metarecord(&app, &repo, treeref(Some(&all), "music")).await);

    let resolve = |path: &str| {
        let app = app.clone();
        let repo = repo.clone();
        let body = json!({ "field": "cat", "path": path });
        async move {
            request(&app, "POST", &format!("/repos/{repo}/tree/resolve-path"), Some(body)).await
        }
    };

    // A nested path resolves to the leaf node's uuid.
    let (status, body) = resolve("all/music").await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(body["uuid"].as_str().unwrap(), music);

    // A root-level path resolves to the root node's uuid.
    let (_, body) = resolve("all").await;
    assert_eq!(body["uuid"].as_str().unwrap(), all);

    // An absent path resolves to null (not an error).
    let (status, body) = resolve("all/nope").await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert!(body["uuid"].is_null(), "absent path is null: {body}");
}

// ── expected_version (doc "Conditional writes") ───────────────────────────

#[tokio::test]
async fn test_expected_version_precondition() {
    let (app, repo, _root) = app_with_repo("expected_version").await;
    let m = create_metarecord(
        &app,
        &repo,
        json!([{"name": "rating", "value": {"type": "int", "value": 1}}]),
    )
    .await;
    let uuid = m["uuid"].as_str().unwrap().to_string();
    let base = format!("/repos/{repo}/metarecords/{uuid}");

    // Whatever version the freshly created record is at.
    let (status, got) = request(&app, "GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    let v0 = got["version"].as_u64().unwrap();

    // Mismatched precondition → 409, and nothing is written.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("{base}/fields/rating?expected_version={}", v0.wrapping_add(1)),
        Some(json!({"value": {"type": "int", "value": 5}})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, got) = request(&app, "GET", &base, None).await;
    assert_eq!(got["version"].as_u64(), Some(v0), "a rejected write must not move the version");
    assert_eq!(got["fields"][0]["value"]["value"], 1, "value unchanged after 409");

    // Matching precondition → the write goes through and bumps the version.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("{base}/fields/rating?expected_version={v0}"),
        Some(json!({"value": {"type": "int", "value": 5}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, got) = request(&app, "GET", &base, None).await;
    assert_ne!(got["version"].as_u64(), Some(v0));
    assert_eq!(got["fields"][0]["value"]["value"], 5);
}

#[tokio::test]
async fn test_create_metarecord_with_supplied_uuid() {
    let (app, repo, _root) = app_with_repo("supplied_uuid").await;
    let uuid = Uuid::new_v4().as_simple().to_string();

    // A caller-supplied UUID is honoured (used by sync bare-record creation).
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"uuid": uuid, "fields": [
            {"name": "tag", "value": {"type": "string", "value": "x"}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {body}");
    assert_eq!(body["uuid"].as_str().unwrap(), uuid);

    // The record is addressable at that exact UUID.
    let (status, got) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["uuid"].as_str().unwrap(), uuid);

    // Re-using an existing UUID is a conflict, not a silent overwrite.
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"uuid": uuid, "fields": []})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// doc "No duplicate rows": the single-record append is idempotent,
/// and the by-id edit refuses to make a row the twin of a sibling.
#[tokio::test]
async fn test_append_duplicate_is_a_no_op_and_by_id_duplicate_is_rejected() {
    let (app, repo, _root) = app_with_repo("no_duplicate_rows").await;
    let m = create_metarecord(
        &app,
        &repo,
        json!([{"name": "tag", "value": {"type": "string", "value": "jazz"}}]),
    )
    .await;
    let uuid = m["uuid"].as_str().unwrap().to_string();
    let version = m["version"].as_u64().unwrap();

    // Appending the value it already holds changes nothing.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords/{uuid}/fields"),
        Some(json!({"name": "tag", "value": {"type": "string", "value": "jazz"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "append failed: {body}");
    assert_eq!(body["fields"].as_array().unwrap().len(), 1, "no second row: {body}");
    assert_eq!(body["version"].as_u64().unwrap(), version, "no version bump: {body}");

    // A different value still appends.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords/{uuid}/fields"),
        Some(json!({"name": "tag", "value": {"type": "string", "value": "live"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "append failed: {body}");
    assert_eq!(body["fields"].as_array().unwrap().len(), 2);

    // Replacing `live` by a second `jazz` collapses too: `live` goes.
    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(json!({
            "value": {"type": "string", "value": "live"},
            "to": {"type": "string", "value": "jazz"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "replace failed: {body}");
    assert_eq!(body["fields"].as_array().unwrap().len(), 1);
    assert_eq!(body["fields"][0]["value"]["value"], "jazz");

    // A multi-valued set collapses repeats instead.
    let (status, body) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(json!({"values": [
            {"type": "string", "value": "a"},
            {"type": "string", "value": "b"},
            {"type": "string", "value": "a"}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "set failed: {body}");
    let values: Vec<&str> = body["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["value"]["value"].as_str().unwrap())
        .collect();
    assert_eq!(values, vec!["a", "b"]);
}

// ── Bulk creation (doc "Metarecord endpoints") ────────────────

/// The number of writes the repository's log holds.
async fn revision_count(app: &Router, repo: &str) -> usize {
    let (status, body) = request(app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK, "log failed: {body}");
    body["log_contexts"].as_array().unwrap().len()
}

fn bulk_uri(repo: &str) -> String {
    format!("/repos/{repo}/metarecords/bulk")
}

#[tokio::test]
async fn test_bulk_create_writes_one_revision_at_the_supplied_uuids() {
    // The whole point of the endpoint: N metarecords, one write — not N
    // writes and N fsyncs.
    let (app, repo, _root) = app_with_repo("bulk_one_revision").await;
    let before = revision_count(&app, &repo).await;

    let uuids: Vec<String> = (0..5).map(|_| Uuid::new_v4().as_simple().to_string()).collect();
    let records: Vec<Value> = uuids
        .iter()
        .enumerate()
        .map(|(i, u)| {
            json!({"uuid": u, "fields": [
                {"name": "tag", "value": {"type": "string", "value": format!("t{i}")}}
            ]})
        })
        .collect();

    let (status, body) =
        request(&app, "POST", &bulk_uri(&repo), Some(json!({"metarecords": records}))).await;
    assert_eq!(status, StatusCode::OK, "bulk create failed: {body}");
    assert_eq!(body["created"], 5);
    assert_eq!(body["skipped"], 0);
    assert_eq!(
        body["uuids"].as_array().unwrap().iter().map(|u| u.as_str().unwrap()).collect::<Vec<_>>(),
        uuids,
        "uuids come back in the order given"
    );

    assert_eq!(revision_count(&app, &repo).await, before + 1, "one revision for the whole batch");
    for u in &uuids {
        let (status, _) =
            request(&app, "GET", &format!("/repos/{repo}/metarecords/{u}"), None).await;
        assert_eq!(status, StatusCode::OK, "metarecord {u} must exist");
    }
}

#[tokio::test]
async fn test_bulk_create_at_the_same_uuid_restores_the_original_version() {
    // The property the whole trash redesign rests on: a version is a hash of
    // the metarecord's content, so recreating one at its uuid with its fields
    // gives it back the exact version it had. Nothing carries the version.
    let (app, repo, _root) = app_with_repo("bulk_version").await;
    let uuid = Uuid::new_v4().as_simple().to_string();
    let fields = json!([
        {"name": "tag", "value": {"type": "string", "value": "jazz"}},
        {"name": "rating", "value": {"type": "int", "value": 4}}
    ]);

    let (status, created) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"uuid": uuid, "fields": fields})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create failed: {created}");
    let original = created["version"].as_u64().unwrap();

    let (status, _) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"metarecords": [{"uuid": uuid, "fields": fields}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "bulk create failed: {body}");

    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(
        got["version"].as_u64().unwrap(),
        original,
        "the version comes back with the content"
    );
}

#[tokio::test]
async fn test_bulk_create_conflicts_on_an_existing_uuid_and_writes_nothing() {
    // All-or-nothing: the batch is one transaction, so a single taken uuid
    // leaves the repository exactly as it was.
    let (app, repo, _root) = app_with_repo("bulk_conflict").await;
    let taken = Uuid::new_v4().as_simple().to_string();
    let fresh = Uuid::new_v4().as_simple().to_string();
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"uuid": taken, "fields": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let before = revision_count(&app, &repo).await;

    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"metarecords": [
            {"uuid": fresh, "fields": []},
            {"uuid": taken, "fields": []}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "an existing uuid is a conflict: {body}");

    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{fresh}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the record before the conflict is rolled back too");
    assert_eq!(revision_count(&app, &repo).await, before, "a failed batch writes no revision");
}

#[tokio::test]
async fn test_bulk_create_skip_existing_leaves_the_existing_one_alone() {
    // What both known callers need: a subtree restore meets nodes the watcher
    // already re-tracked, and sync's bare-record creation swallows "already
    // exists" by hand today.
    let (app, repo, _root) = app_with_repo("bulk_skip").await;
    let taken = Uuid::new_v4().as_simple().to_string();
    let fresh = Uuid::new_v4().as_simple().to_string();
    let (status, existing) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords"),
        Some(json!({"uuid": taken, "fields": [
            {"name": "tag", "value": {"type": "string", "value": "keep"}}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"skip_existing": true, "metarecords": [
            {"uuid": taken, "fields": [{"name": "tag", "value": {"type": "string", "value": "clobber"}}]},
            {"uuid": fresh, "fields": []}
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "skip_existing must not conflict: {body}");
    assert_eq!(body["created"], 1);
    assert_eq!(body["skipped"], 1);

    let (_, got) = request(&app, "GET", &format!("/repos/{repo}/metarecords/{taken}"), None).await;
    assert_eq!(got["version"], existing["version"], "a skipped metarecord is untouched");
    assert_eq!(got["fields"][0]["value"]["value"], "keep");
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{fresh}"), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_bulk_create_generates_uuids_when_absent() {
    // A general bulk create, not a restore tool: an omitted uuid is drawn by
    // the daemon, and the response is how the caller learns it.
    let (app, repo, _root) = app_with_repo("bulk_generated").await;
    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"metarecords": [{"fields": []}, {"fields": []}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "bulk create failed: {body}");
    assert_eq!(body["created"], 2);
    let uuids = body["uuids"].as_array().unwrap();
    assert_eq!(uuids.len(), 2);
    assert_ne!(uuids[0], uuids[1]);
    for u in uuids {
        let (status, _) = request(
            &app,
            "GET",
            &format!("/repos/{repo}/metarecords/{}", u.as_str().unwrap()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn test_bulk_create_applies_records_in_order_so_a_parent_precedes_its_child() {
    // The forest rejects a TreeRef whose parent has no row, so the order given
    // is the order applied and the caller sorts parent-first
    // (`core::trash::relink_order` is that helper).
    let (app, repo, _root) = app_with_repo("bulk_order").await;
    let parent = Uuid::new_v4().as_simple().to_string();
    let child = Uuid::new_v4().as_simple().to_string();
    let parent_record = json!({"uuid": parent, "fields": [
        {"name": "cat", "value": {"type": "tree_ref", "value": {"parent": null, "name": "animals"}}}
    ]});
    let child_record = json!({"uuid": child, "fields": [
        {"name": "cat", "value": {"type": "tree_ref", "value": {"parent": parent, "name": "cats"}}}
    ]});

    // Child first: the parent does not exist yet.
    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"metarecords": [child_record.clone(), parent_record.clone()]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a child before its parent is rejected: {body}");
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{parent}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "and nothing of the batch survives");

    // Parent first: accepted.
    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"metarecords": [parent_record, child_record]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "parent-first must be accepted: {body}");
    assert_eq!(body["created"], 2);
}

#[tokio::test]
async fn test_bulk_create_rejects_a_batch_over_the_cap() {
    let (app, repo, _root) = app_with_repo("bulk_cap").await;
    let records: Vec<Value> = (0..1001).map(|_| json!({"fields": []})).collect();
    let (status, body) =
        request(&app, "POST", &bulk_uri(&repo), Some(json!({"metarecords": records}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap().contains("1000"),
        "the error must name the limit: {body}"
    );
    assert_eq!(revision_count(&app, &repo).await, 1, "nothing is attempted past the cap");
}

#[tokio::test]
async fn test_bulk_create_reserved_field_needs_force() {
    let (app, repo, _root) = app_with_repo("bulk_reserved").await;
    let record = json!({"fields": [{"name": "mfr_size", "value": {"type": "int", "value": 1}}]});

    let (status, _) =
        request(&app, "POST", &bulk_uri(&repo), Some(json!({"metarecords": [record.clone()]})))
            .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "mfr_* needs force");

    let (status, body) = request(
        &app,
        "POST",
        &bulk_uri(&repo),
        Some(json!({"force": true, "metarecords": [record]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "force must let it through: {body}");
    assert_eq!(body["created"], 1);
}

// ── Trashing: deleting metarecords on the trash-bin's behalf ────────────────

fn trash_uri(repo: &str) -> String {
    format!("/repos/{repo}/metarecords/trash")
}

/// The origin stamped on the newest operation of the log.
async fn newest_revision_origin(app: &Router, repo: &str) -> Value {
    let (status, body) = request(app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK, "log failed: {body}");
    let ops = body["operations"].as_array().unwrap();
    ops.last().expect("at least one operation")["origin"].clone()
}

#[tokio::test]
async fn test_trash_delete_writes_one_revision_stamped_trash() {
    // A trashing is one write — one thing to undo — and it says who asked
    // for it, so a revert later knows the bytes are in the trash-bin.
    let (app, repo, _root) = app_with_repo("trash_stamp").await;
    let uuids: Vec<String> = {
        let mut v = Vec::new();
        for i in 0..3 {
            let m = create_metarecord(
                &app,
                &repo,
                json!([{"name": "tag", "value": {"type": "string", "value": format!("t{i}")}}]),
            )
            .await;
            v.push(m["uuid"].as_str().unwrap().to_string());
        }
        v
    };
    let before = revision_count(&app, &repo).await;

    let (status, body) =
        request(&app, "POST", &trash_uri(&repo), Some(json!({"uuids": uuids}))).await;
    assert_eq!(status, StatusCode::OK, "trash delete failed: {body}");
    assert_eq!(body["deleted"], 3);

    assert_eq!(revision_count(&app, &repo).await, before + 1, "one revision for the whole set");
    assert_eq!(newest_revision_origin(&app, &repo).await, json!("trash"));
    for u in &uuids {
        let (status, _) =
            request(&app, "GET", &format!("/repos/{repo}/metarecords/{u}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn test_trash_delete_refuses_a_reference_from_outside_the_set() {
    // Deleting a referenced metarecord would leave the reference dangling. The
    // refusal names the referrer, and nothing is written.
    let (app, repo, _root) = app_with_repo("trash_refs").await;
    let target = create_metarecord(&app, &repo, json!([])).await;
    let target_uuid = target["uuid"].as_str().unwrap().to_string();
    let referrer = create_metarecord(
        &app,
        &repo,
        json!([{"name": "see_also", "value": {"type": "ref", "value": target_uuid}}]),
    )
    .await;
    let referrer_uuid = referrer["uuid"].as_str().unwrap();

    let (status, body) =
        request(&app, "POST", &trash_uri(&repo), Some(json!({"uuids": [target_uuid]}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced metarecord must be refused: {body}");
    assert!(
        body["error"].as_str().unwrap().contains(referrer_uuid),
        "the refusal must name the referrer: {body}"
    );

    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{target_uuid}"), None).await;
    assert_eq!(status, StatusCode::OK, "nothing is written on a refusal");
}

#[tokio::test]
async fn test_trash_delete_ignores_references_from_within_the_set() {
    // A subtree's own internal references travel with it and come back
    // together. Refusing on those would make it impossible to trash a folder
    // whose files reference each other.
    let (app, repo, _root) = app_with_repo("trash_internal_refs").await;
    let target = create_metarecord(&app, &repo, json!([])).await;
    let target_uuid = target["uuid"].as_str().unwrap().to_string();
    let referrer = create_metarecord(
        &app,
        &repo,
        json!([{"name": "see_also", "value": {"type": "ref", "value": target_uuid}}]),
    )
    .await;
    let referrer_uuid = referrer["uuid"].as_str().unwrap().to_string();

    let (status, body) = request(
        &app,
        "POST",
        &trash_uri(&repo),
        Some(json!({"uuids": [referrer_uuid, target_uuid]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "an internal reference must not refuse: {body}");
    assert_eq!(body["deleted"], 2);
}

#[tokio::test]
async fn test_trash_delete_force_breaks_the_reference() {
    let (app, repo, _root) = app_with_repo("trash_force").await;
    let target = create_metarecord(&app, &repo, json!([])).await;
    let target_uuid = target["uuid"].as_str().unwrap().to_string();
    create_metarecord(
        &app,
        &repo,
        json!([{"name": "see_also", "value": {"type": "ref", "value": target_uuid}}]),
    )
    .await;

    let (status, body) = request(
        &app,
        "POST",
        &trash_uri(&repo),
        Some(json!({"uuids": [target_uuid], "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "force must override the refusal: {body}");
    assert_eq!(body["deleted"], 1);
}

#[tokio::test]
async fn test_trash_delete_refuses_when_a_tree_child_would_dangle() {
    // A TreeRef child points at its parent: deleting the parent alone would
    // leave the child's position unresolvable.
    let (app, repo, _root) = app_with_repo("trash_tree_refs").await;
    let parent = create_metarecord(
        &app,
        &repo,
        json!([{"name": "cat", "value": {"type": "tree_ref",
                                         "value": {"parent": null, "name": "animals"}}}]),
    )
    .await;
    let parent_uuid = parent["uuid"].as_str().unwrap().to_string();
    create_metarecord(
        &app,
        &repo,
        json!([{"name": "cat", "value": {"type": "tree_ref",
                                         "value": {"parent": parent_uuid, "name": "cats"}}}]),
    )
    .await;

    let (status, body) =
        request(&app, "POST", &trash_uri(&repo), Some(json!({"uuids": [parent_uuid]}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a tree child must hold its parent back: {body}");
}

// ── Moving out: deleting metarecords another repository now holds ───────────

fn move_out_uri(repo: &str) -> String {
    format!("/repos/{repo}/metarecords/move-out")
}

#[tokio::test]
async fn test_move_out_deletes_in_one_ordinary_write() {
    // A move is not a trashing: the records live on in the other repository,
    // so nothing stamps them `trash` (doc "Moving records to another repository").
    let (app, repo, _root) = app_with_repo("move_out_write").await;
    let mut uuids = Vec::new();
    for i in 0..2 {
        let m = create_metarecord(
            &app,
            &repo,
            json!([{"name": "tag", "value": {"type": "string", "value": format!("t{i}")}}]),
        )
        .await;
        uuids.push(m["uuid"].as_str().unwrap().to_string());
    }
    let before = revision_count(&app, &repo).await;

    let (status, body) =
        request(&app, "POST", &move_out_uri(&repo), Some(json!({"uuids": uuids}))).await;
    assert_eq!(status, StatusCode::OK, "move-out failed: {body}");
    assert_eq!(body["deleted"], 2);
    assert_eq!(revision_count(&app, &repo).await, before + 1, "one write for the whole set");
    assert_eq!(newest_revision_origin(&app, &repo).await, Value::Null);
    for u in &uuids {
        let (status, _) =
            request(&app, "GET", &format!("/repos/{repo}/metarecords/{u}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn test_move_out_refuses_a_reference_from_outside_the_set_unless_forced() {
    let (app, repo, _root) = app_with_repo("move_out_refs").await;
    let target = create_metarecord(&app, &repo, json!([])).await;
    let target_uuid = target["uuid"].as_str().unwrap().to_string();
    let referrer = create_metarecord(
        &app,
        &repo,
        json!([{"name": "see_also", "value": {"type": "ref", "value": target_uuid}}]),
    )
    .await;
    let referrer_uuid = referrer["uuid"].as_str().unwrap();

    let (status, body) =
        request(&app, "POST", &move_out_uri(&repo), Some(json!({"uuids": [target_uuid]}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced metarecord must be refused: {body}");
    assert!(body["error"].as_str().unwrap().contains(referrer_uuid), "names it: {body}");
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{target_uuid}"), None).await;
    assert_eq!(status, StatusCode::OK, "nothing is written on a refusal");

    let (status, body) = request(
        &app,
        "POST",
        &move_out_uri(&repo),
        Some(json!({"uuids": [target_uuid], "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "force must override the refusal: {body}");
    assert_eq!(body["deleted"], 1);
}

#[tokio::test]
async fn test_move_out_check_lists_every_referrer_and_writes_nothing() {
    // The move checks everything before touching anything: `check` answers
    // the referrers, all of them, without deleting.
    let (app, repo, _root) = app_with_repo("move_out_check").await;
    let target = create_metarecord(&app, &repo, json!([])).await;
    let target_uuid = target["uuid"].as_str().unwrap().to_string();
    let mut referrers = Vec::new();
    for _ in 0..12 {
        let r = create_metarecord(
            &app,
            &repo,
            json!([{"name": "see_also", "value": {"type": "ref", "value": target_uuid}}]),
        )
        .await;
        referrers.push(r["uuid"].as_str().unwrap().to_string());
    }
    let before = revision_count(&app, &repo).await;

    let (status, body) = request(
        &app,
        "POST",
        &move_out_uri(&repo),
        Some(json!({"uuids": [target_uuid], "check": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a check is no refusal: {body}");
    assert_eq!(body["deleted"], 0);
    let mut got: Vec<String> = body["referrers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    got.sort();
    referrers.sort();
    assert_eq!(got, referrers, "every referrer, not the first ten");
    assert_eq!(revision_count(&app, &repo).await, before, "a check writes nothing");
}
