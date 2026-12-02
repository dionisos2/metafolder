//! HTTP-level tests for the revert endpoints (doc "Revert"):
//! reverting onto the current state, and what a revert writes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use metafolder_daemon::routes;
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

async fn setup(prefix: &str) -> (Router, String, TempDir) {
    let app = routes::build(Arc::new(common::watching_state()));
    let root = TempDir::new(&format!("revert_{prefix}"));
    common::seed_config(&root);
    let (status, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    assert_eq!(status, StatusCode::OK, "init failed: {body}");
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    (app, repo, root)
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

async fn set_field(app: &Router, repo: &str, uuid: &str, name: &str, value: Value) -> Value {
    let (status, body) = request(
        app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/{name}"),
        Some(json!({"value": value})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "set field failed: {body}");
    body
}

async fn field_of(app: &Router, repo: &str, uuid: &str, name: &str) -> Option<Value> {
    let (status, body) =
        request(app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::OK, "get record failed: {body}");
    body["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == name)
        .map(|f| f["value"].clone())
}

/// The id of the write whose operations last touched `field` of `uuid`.
async fn last_revision(app: &Router, repo: &str) -> i64 {
    let (status, body) = request(app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK, "log failed: {body}");
    let head = body["head"].as_i64().unwrap();
    body["operations"].as_array().unwrap().iter().find(|o| o["id"].as_i64() == Some(head)).unwrap()
        ["log_context_id"]
        .as_i64()
        .unwrap()
}

async fn revert(app: &Router, repo: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/repos/{repo}/revert"), Some(body)).await
}

async fn plan(app: &Router, repo: &str, query: &str) -> (StatusCode, Value) {
    request(app, "GET", &format!("/repos/{repo}/revert/plan?{query}"), None).await
}

// ── The plain case ────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_revert_restores_the_previous_value_without_moving_head() {
    let (app, repo, _root) = setup("plain").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");

    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 3}))
    );
    // A revert is a new write at HEAD, not a rewind: the log keeps both.
    assert!(body["log_context"].as_i64().unwrap() > rev);
    assert_eq!(body["reverted_operations"].as_array().unwrap().len(), 1);

    // And it is itself revertable, restoring the original change.
    let rev2 = body["log_context"].as_i64().unwrap();
    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev2}})).await;
    assert_eq!(status, StatusCode::OK, "revert of the revert failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 5}))
    );
}

#[tokio::test]
async fn test_reverting_a_create_deletes_the_record() {
    let (app, repo, _root) = setup("create").await;
    let uuid =
        create(&app, &repo, json!([{"name": "a", "value": {"type": "int", "value": 1}}])).await;
    let rev = last_revision(&app, &repo).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");

    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the record should be gone");
}

#[tokio::test]
async fn test_reverting_an_unset_of_several_rows_restores_them_all() {
    // Unsetting a multi-valued field removes every row of it in ONE
    // `delete_field` operation; its revert must bring every row back.
    let (app, repo, _root) = setup("unset_rows").await;
    let uuid = create(
        &app,
        &repo,
        json!([
            {"name": "tag", "value": {"type": "string", "value": "a"}},
            {"name": "tag", "value": {"type": "string", "value": "b"}},
            {"name": "tag", "value": {"type": "string", "value": "c"}}
        ]),
    )
    .await;
    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/tag"),
        Some(json!({})),
    )
    .await;
    assert!(status.is_success(), "unset failed: {body}");
    let rev = last_revision(&app, &repo).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");

    let (_, record) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    let mut tags: Vec<String> = record["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["name"] == "tag")
        .map(|f| f["value"]["value"].as_str().unwrap().to_string())
        .collect();
    tags.sort();
    assert_eq!(tags, ["a", "b", "c"], "every unset row comes back");
}

#[tokio::test]
async fn test_the_plan_names_what_a_revert_writes() {
    let (app, repo, _root) = setup("plan_writes").await;
    create(&app, &repo, json!([{"name": "a", "value": {"type": "int", "value": 1}}])).await;
    let rev = last_revision(&app, &repo).await;

    let (status, body) = plan(&app, &repo, &format!("target_log_context_id={rev}")).await;
    assert_eq!(status, StatusCode::OK, "plan failed: {body}");
    let writes: Vec<&str> = body["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["writes"].as_str().unwrap())
        .collect();
    assert_eq!(writes, ["delete_metarecord"], "a creation is undone by a deletion");
}

// ── Onto the current state ────────────────────────────────────────────────────
// (doc "Reverting onto the current state"): a revert applies each operation's
// inverse to the state as it is now. A later write on the same cell does not
// block it; the plan only warns.

#[tokio::test]
async fn test_a_later_write_on_the_same_cell_does_not_block_the_revert() {
    let (app, repo, _root) = setup("later_write").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 7})).await;
    let later_rev = last_revision(&app, &repo).await;

    // The plan says the field changed since, and by what.
    let (status, body) = plan(&app, &repo, &format!("target_log_context_id={rev}")).await;
    assert_eq!(status, StatusCode::OK, "plan failed: {body}");
    let changed = &body["operations"][0]["changed_since"];
    assert_eq!(changed["log_context_id"].as_i64(), Some(later_rev), "{body}");
    assert!(body.get("blocked").is_none() && body.get("dependents").is_none(), "{body}");

    // And the revert goes back to what the operation replaced: 7 → 3.
    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 3}))
    );
}

#[tokio::test]
async fn test_an_unchanged_cell_carries_no_warning() {
    let (app, repo, _root) = setup("unchanged").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    // Another cell: no warning on `rating`.
    set_field(&app, &repo, &uuid, "genre", json!({"type": "string", "value": "jazz"})).await;

    let (status, body) = plan(&app, &repo, &format!("target_log_context_id={rev}")).await;
    assert_eq!(status, StatusCode::OK, "plan failed: {body}");
    assert_eq!(body["operations"][0]["changed_since"], Value::Null, "{body}");
}

#[tokio::test]
async fn test_a_write_on_another_cell_survives_the_revert() {
    let (app, repo, _root) = setup("independent").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    // An unrelated cell, exactly like a watcher flush landing in between.
    set_field(&app, &repo, &uuid, "genre", json!({"type": "string", "value": "jazz"})).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 3}))
    );
    assert_eq!(
        field_of(&app, &repo, &uuid, "genre").await,
        Some(json!({"type": "string", "value": "jazz"}))
    );
}

#[tokio::test]
async fn test_a_later_whole_record_write_does_not_block_either() {
    let (app, repo, _root) = setup("entity_scope").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    let (status, body) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}"),
        Some(json!({"fields": [{"name": "rating", "value": {"type": "int", "value": 9}}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "set record failed: {body}");

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 3}))
    );
}

/// The values of every row of `name`, in row order.
async fn values_of(app: &Router, repo: &str, uuid: &str, name: &str) -> Vec<Value> {
    let (status, body) =
        request(app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::OK, "get record failed: {body}");
    body["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["name"] == name)
        .map(|f| f["value"].clone())
        .collect()
}

/// Undo, redo, undo of an append: the redo put the value back in a row with
/// another id, so the second undo has to find it by value.
#[tokio::test]
async fn test_an_append_is_undone_by_value_after_a_redo() {
    let (app, repo, _root) = setup("append_by_value").await;
    let uuid =
        create(&app, &repo, json!([{"name": "tag", "value": {"type": "string", "value": "a"}}]))
            .await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/metarecords/{uuid}/fields"),
        Some(json!({"name": "tag", "value": {"type": "string", "value": "b"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "append failed: {body}");
    let append = last_revision(&app, &repo).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": append}})).await;
    assert_eq!(status, StatusCode::OK, "undo failed: {body}");
    let undo = body["log_context"].as_i64().unwrap();
    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": undo}})).await;
    assert_eq!(status, StatusCode::OK, "redo failed: {body}");
    assert_eq!(values_of(&app, &repo, &uuid, "tag").await.len(), 2);

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": append}})).await;
    assert_eq!(status, StatusCode::OK, "second undo failed: {body}");
    assert_eq!(
        values_of(&app, &repo, &uuid, "tag").await,
        vec![json!({"type": "string", "value": "a"})]
    );
}

#[tokio::test]
async fn test_reverting_a_create_of_a_record_already_gone_writes_nothing() {
    let (app, repo, _root) = setup("create_gone").await;
    let uuid =
        create(&app, &repo, json!([{"name": "a", "value": {"type": "int", "value": 1}}])).await;
    let created = last_revision(&app, &repo).await;
    let (status, body) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete failed: {body}");

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": created}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Recreating a deleted metarecord restores its uuid — and a uuid that exists
/// again cannot be recreated: an ordinary write error, named.
#[tokio::test]
async fn test_recreating_a_metarecord_whose_uuid_exists_is_a_conflict() {
    let (app, repo, _root) = setup("recreate_twice").await;
    let uuid =
        create(&app, &repo, json!([{"name": "a", "value": {"type": "int", "value": 1}}])).await;
    let (status, body) =
        request(&app, "DELETE", &format!("/repos/{repo}/metarecords/{uuid}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete failed: {body}");
    let deleted = last_revision(&app, &repo).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": deleted}})).await;
    assert_eq!(status, StatusCode::OK, "first revert failed: {body}");
    assert_eq!(field_of(&app, &repo, &uuid, "a").await, Some(json!({"type": "int", "value": 1})));

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": deleted}})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains(&uuid), "{body}");
}

// ── Targets ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_reverting_a_single_operation_of_a_revision() {
    let (app, repo, _root) = setup("op_target").await;
    let a = create(&app, &repo, json!([{"name": "x", "value": {"type": "int", "value": 1}}])).await;
    let b = create(&app, &repo, json!([{"name": "x", "value": {"type": "int", "value": 1}}])).await;
    // One write writing the same field of two records: two operations.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query/fields/set"),
        Some(json!({
            "query": {"type": "uuid_in", "uuids": [a, b]},
            "name": "x",
            "value": {"type": "int", "value": 9}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "batch set failed: {body}");

    let (status, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK);
    let op_a = log["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op_type"] == "set_field" && o["entity_uuid"] == json!(a))
        .expect("an operation for record a")["id"]
        .as_i64()
        .unwrap();

    let (status, body) = revert(&app, &repo, json!({"target": {"op_ids": [op_a]}})).await;
    assert_eq!(status, StatusCode::OK, "op-level revert failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &a, "x").await,
        Some(json!({"type": "int", "value": 1})),
        "a is undone"
    );
    assert_eq!(
        field_of(&app, &repo, &b, "x").await,
        Some(json!({"type": "int", "value": 9})),
        "b, written by the same revision, is untouched"
    );
}

#[tokio::test]
async fn test_unknown_revision_is_not_found() {
    let (app, repo, _root) = setup("missing").await;
    let (status, _) = revert(&app, &repo, json!({"target": {"log_context_id": 9999}})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── The coordinated form ──────────────────────────────────────────────────────

async fn start(app: &Router, repo: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/repos/{repo}/revert/start"), Some(body)).await
}

#[tokio::test]
async fn test_the_lock_suspends_writes_until_commit_or_abort() {
    let (app, repo, _root) = setup("lock").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;

    let (status, plan) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "start failed: {plan}");
    assert_eq!(plan["operations"].as_array().unwrap().len(), 1);

    // While the lock is held the repository refuses metadata writes.
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{uuid}/fields/genre"),
        Some(json!({"value": {"type": "string", "value": "jazz"}})),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "writes are refused under the lock");

    // A second coordinated operation is refused too.
    let (status, _) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let op = plan["operations"][0]["id"].as_i64().unwrap();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/revert/commit"),
        Some(json!({"apply": [op]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "commit failed: {body}");
    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 3}))
    );

    // And the lock is gone: writes work again.
    set_field(&app, &repo, &uuid, "genre", json!({"type": "string", "value": "jazz"})).await;
}

#[tokio::test]
async fn test_abort_releases_the_lock_and_writes_nothing() {
    let (app, repo, _root) = setup("abort").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;

    let (status, _) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) =
        request(&app, "POST", &format!("/repos/{repo}/revert/abort"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "abort failed: {body}");

    assert_eq!(
        field_of(&app, &repo, &uuid, "rating").await,
        Some(json!({"type": "int", "value": 5})),
        "an aborted revert writes nothing"
    );
    // Aborting twice is a conflict, not a silent success.
    let (status, _) =
        request(&app, "POST", &format!("/repos/{repo}/revert/abort"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn test_commit_may_narrow_the_set_but_not_widen_it() {
    let (app, repo, _root) = setup("narrow").await;
    let a = create(&app, &repo, json!([{"name": "x", "value": {"type": "int", "value": 1}}])).await;
    let b = create(&app, &repo, json!([{"name": "x", "value": {"type": "int", "value": 1}}])).await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query/fields/set"),
        Some(json!({
            "query": {"type": "uuid_in", "uuids": [a, b]},
            "name": "x",
            "value": {"type": "int", "value": 9}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "batch set failed: {body}");
    let rev = last_revision(&app, &repo).await;

    let (status, plan) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "start failed: {plan}");
    let ops = plan["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 2);
    let first = ops[0]["id"].as_i64().unwrap();

    // An id the lock was not started for is a usage error.
    let (status, _) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/revert/commit"),
        Some(json!({"apply": [first, 999999]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "commit may only narrow");

    // Narrowing to one is fine, and the other is reported as left out.
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/revert/commit"),
        Some(json!({"apply": [first]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "commit failed: {body}");
    assert_eq!(body["reverted_operations"].as_array().unwrap().len(), 1);
    let skipped = body["skipped_operations"].as_array().unwrap();
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["reason"], "client_skipped");
}

/// Tracks the root, ignoring `.metafolder/` so only the test's files are seen.
async fn watch_root(app: &Router, repo: &str) {
    let (_, roots) = request(
        app,
        "POST",
        &format!("/repos/{repo}/query"),
        Some(json!({"query": {"type": "is_present", "field": "mf_watch"}})),
    )
    .await;
    let root_uuid = roots[0].as_str().unwrap().to_string();
    request(
        app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{root_uuid}/fields/mf_ignore"),
        Some(json!({"value": {"type": "string", "value": r"\.metafolder(/.*)?$"}})),
    )
    .await;
    request(
        app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{root_uuid}/fields/mf_watch"),
        Some(json!({"value": {"type": "bool", "value": true}})),
    )
    .await;
}

/// A real file move, so the plan carries a `move` action with the two paths the
/// client has to `mv` between.
#[tokio::test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
async fn test_reverting_a_file_move_plans_the_mv() {
    let (app, repo, root) = setup("fs_move").await;
    watch_root(&app, &repo).await;

    std::fs::write(root.join("old.txt"), b"content").unwrap();
    reconcile(&app, &repo).await;
    wait_for_no_pending(&app, &repo).await;
    // The watcher is running (mf_watch is set), so the rename reaches the log
    // through it, after the executor's quiet period.
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    wait_for_file_moved(&app, &repo).await;

    // Reverting that move must plan the mv back.
    let (status, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK);
    let moved = log["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op_type"] == "file_moved")
        .unwrap_or_else(|| panic!("no file_moved in: {}", log["operations"]))
        .clone();
    let op_id = moved["id"].as_i64().unwrap();

    let (status, plan) = start(&app, &repo, json!({"target": {"op_ids": [op_id]}})).await;
    assert_eq!(status, StatusCode::OK, "start failed: {plan}");
    let action = &plan["operations"][0]["filesystem"];
    assert_eq!(action["action"], "move");
    assert!(
        action["from"].as_str().unwrap().ends_with("new.txt"),
        "from is where the file is now: {action}"
    );
    assert!(
        action["to"].as_str().unwrap().ends_with("old.txt"),
        "to is where it goes back: {action}"
    );

    // The client does the mv, then commits.
    std::fs::rename(root.join("new.txt"), root.join("old.txt")).unwrap();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/revert/commit"),
        Some(json!({"apply": [op_id]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "commit failed: {body}");

    // The metadata followed the file, and it is recorded as a move.
    let (status, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK);
    let head = log["head"].as_i64().unwrap();
    let written = log["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"].as_i64() == Some(head))
        .unwrap();
    assert_eq!(written["op_type"], "file_moved", "not set_field: navigation keys on this");
}

/// Waits until the watcher holds nothing back. A source covering the tree saw
/// the file being written: its creation, still buffered at the rename, would
/// fold with it into the creation of the new name, and no move be recorded.
async fn wait_for_no_pending(app: &Router, repo: &str) {
    for _ in 0..100 {
        let (status, watch) = request(app, "GET", &format!("/repos/{repo}/watch"), None).await;
        assert_eq!(status, StatusCode::OK, "watch failed: {watch}");
        if watch["pending_events"] == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the watcher never flushed");
}

/// Waits for the watcher's flush to record the rename.
async fn wait_for_file_moved(app: &Router, repo: &str) {
    for _ in 0..100 {
        let (status, log) = request(app, "GET", &format!("/repos/{repo}/log"), None).await;
        assert_eq!(status, StatusCode::OK, "log failed: {log}");
        if log["operations"].as_array().unwrap().iter().any(|o| o["op_type"] == "file_moved") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the watcher never recorded the rename");
}

async fn reconcile(app: &Router, repo: &str) {
    let (status, body) = request(app, "POST", &format!("/repos/{repo}/reconcile"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "reconcile start failed: {body}");
    let task_id = body["task_id"].as_str().unwrap().to_string();
    for _ in 0..200 {
        let (status, task) =
            request(app, "GET", &format!("/repos/{repo}/tasks/{task_id}"), None).await;
        assert_eq!(status, StatusCode::OK, "task fetch failed: {task}");
        if task["status"] == "done" {
            return;
        }
        assert_ne!(task["status"], "failed", "reconcile failed: {task}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("reconcile did not finish in time");
}

// ── What a revert leaves behind (doc "Log storage") ──────────────

/// Every operation a revert writes names the operation it undid, so a later
/// reader — the undo selection above all — can tell a correction from a change
/// and see which changes are already undone.
#[tokio::test]
async fn test_a_revert_names_the_operations_it_undid() {
    let (app, repo, _root) = setup("reverts_op_id").await;
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    let (status, body) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK, "log failed: {body}");
    let undone: Vec<i64> = body["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["log_context_id"].as_i64() == Some(rev))
        .map(|o| o["id"].as_i64().unwrap())
        .collect();
    assert_eq!(undone.len(), 1, "the setup revision should hold one operation");

    let (status, body) = revert(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    let revert_rev = body["log_context"].as_i64().unwrap();

    let (_, body) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    let written: Vec<&Value> = body["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["log_context_id"].as_i64() == Some(revert_rev))
        .collect();
    assert_eq!(written.len(), 1, "the revert should write one operation");
    assert_eq!(written[0]["reverts_op_id"].as_i64(), Some(undone[0]));

    // An ordinary write names nothing.
    for op in body["operations"].as_array().unwrap() {
        if op["log_context_id"].as_i64() != Some(revert_rev) {
            assert_eq!(op["reverts_op_id"], Value::Null, "op {op} should name nothing");
        }
    }
}

// ── Trashings: the bytes live in the trash-bin ───────────────────────────────

/// Deletes `uuid` the way the trash-bin does: one write stamped `trash`.
async fn trash(app: &Router, repo: &str, uuid: &str) {
    let (status, body) = request(
        app,
        "POST",
        &format!("/repos/{repo}/metarecords/trash"),
        Some(json!({"uuids": [uuid]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "trash failed: {body}");
}

/// Reverts write `rev_id` through the coordinated protocol, applying every
/// operation (as a client would once it has done the file actions).
async fn coordinated_revert(app: &Router, repo: &str, rev_id: i64) {
    let (status, plan) = start(app, repo, json!({"target": {"log_context_id": rev_id}})).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let apply: Vec<i64> =
        plan["operations"].as_array().unwrap().iter().filter_map(|o| o["id"].as_i64()).collect();
    let (status, body) = request(
        app,
        "POST",
        &format!("/repos/{repo}/revert/commit"),
        Some(json!({"apply": apply})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A revert that puts a trashed metarecord back has to put its bytes back
/// (`restore_content`); a revert of *that* revert deletes the metarecord again,
/// so its bytes go back to the trash (`trash_content`) — which is what a redo of
/// an undo does once the watcher has written in between (doc "Trash, undo and redo"). The
/// op type cannot say so: the second revert's operation is an ordinary
/// `create_metarecord`, and only its `reverts_op_id` chain leads to the trashing.
#[tokio::test]
async fn test_a_revert_of_a_trashing_revert_trashes_the_bytes_again() {
    let (app, repo, _root) = setup("retrash").await;
    let uuid = create(&app, &repo, json!([])).await;
    trash(&app, &repo, &uuid).await;
    let trashing = last_revision(&app, &repo).await;

    let (_, first) = plan(&app, &repo, &format!("target_log_context_id={trashing}")).await;
    assert_eq!(first["requires_lock"], true, "{first}");
    assert_eq!(first["operations"][0]["filesystem"]["action"], "restore_content", "{first}");

    coordinated_revert(&app, &repo, trashing).await;
    let undo = last_revision(&app, &repo).await;
    assert!(field_of(&app, &repo, &uuid, "mfr_path").await.is_none(), "no file field here");

    let (_, second) = plan(&app, &repo, &format!("target_log_context_id={undo}")).await;
    assert_eq!(second["requires_lock"], true, "{second}");
    assert_eq!(second["operations"][0]["filesystem"]["action"], "trash_content", "{second}");
}

/// A plan's paths are what the client moves: a path that is not text comes as
/// `{text, bytes}`, the bytes being the file (doc "Tree names").
#[cfg(unix)]
#[tokio::test]
async fn test_a_move_plan_carries_the_exact_bytes_of_its_paths() {
    use std::os::unix::ffi::OsStrExt;
    let (app, repo, root) = setup("fs_move_bytes").await;
    let (_, roots) = request(
        &app,
        "POST",
        &format!("/repos/{repo}/query"),
        Some(json!({"query": {"type": "is_present", "field": "mf_watch"}})),
    )
    .await;
    let root_uuid = roots[0].as_str().unwrap().to_string();
    request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{root_uuid}/fields/mf_ignore"),
        Some(json!({"value": {"type": "string", "value": r"\.metafolder(/.*)?$"}})),
    )
    .await;
    request(
        &app,
        "PUT",
        &format!("/repos/{repo}/metarecords/{root_uuid}/fields/mf_watch"),
        Some(json!({"value": {"type": "bool", "value": true}})),
    )
    .await;
    let old = root.join(std::ffi::OsStr::from_bytes(b"old\xe9.txt"));
    let new = root.join(std::ffi::OsStr::from_bytes(b"new\xe9.txt"));
    std::fs::write(&old, b"content").unwrap();
    reconcile(&app, &repo).await;
    std::fs::rename(&old, &new).unwrap();
    wait_for_file_moved(&app, &repo).await;

    let (_, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
    let op_id = log["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["op_type"] == "file_moved")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let (status, plan) = start(&app, &repo, json!({"target": {"op_ids": [op_id]}})).await;
    assert_eq!(status, StatusCode::OK, "start failed: {plan}");
    let action = &plan["operations"][0]["filesystem"];
    let hex = |p: &std::path::Path| metafolder_core::hex::encode(p.as_os_str().as_bytes());
    assert_eq!(action["from"]["bytes"], json!(hex(&new)), "{action}");
    assert_eq!(action["to"]["bytes"], json!(hex(&old)), "{action}");
    assert!(action["from"]["text"].as_str().unwrap().ends_with("new%E9.txt"), "{action}");
    assert!(action.get("from_bytes").is_none(), "one convention: {action}");
    request(&app, "POST", &format!("/repos/{repo}/revert/abort"), None).await;
}

/// Two `revert/start` at once: one enters the lock, the other is refused. The
/// test holds the store so both requests are past their first look at the lock
/// before either can take it; the look and the taking were two steps, and both
/// starts succeeded, the second replacing the first's operations.
#[tokio::test(flavor = "multi_thread")]
// Holding the store across the wait is the test: the starts run on other
// threads and block on it.
#[allow(clippy::await_holding_lock)]
async fn test_two_concurrent_starts_enter_the_lock_once() {
    let state = Arc::new(common::watching_state());
    let app = routes::build(state.clone());
    let root = TempDir::new("revert_two_starts");
    common::seed_config(&root);
    let (_, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;

    let repo_state = state.repo(repo.parse().unwrap()).unwrap();
    let held = repo_state.conn.lock().unwrap();
    let starts: Vec<_> = (0..2)
        .map(|_| {
            let (app, repo) = (app.clone(), repo.clone());
            tokio::spawn(async move {
                start(&app, &repo, json!({"target": {"log_context_id": rev}})).await.0
            })
        })
        .collect();
    // Time for both to reach the store; a slower machine only weakens the
    // test, it cannot make it fail.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(held);
    let mut statuses = Vec::new();
    for s in starts {
        statuses.push(s.await.unwrap());
    }
    statuses.sort();
    assert_eq!(statuses, vec![StatusCode::OK, StatusCode::CONFLICT]);
}

/// Under a revert lock nothing writes, a task included: a reconcile or a
/// duplicate scan checked the lock when it was asked for, before it had the
/// store, so a `revert/start` landing in between let it write under the lock.
/// The writer itself now refuses, with the store in hand.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_task_does_not_write_under_a_revert_lock() {
    let state = Arc::new(common::watching_state());
    let app = routes::build(state.clone());
    let root = TempDir::new("revert_task_under_lock");
    common::seed_config(&root);
    let (_, body) =
        request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()}))).await;
    let repo = body["repo_uuid"].as_str().unwrap().to_string();
    let uuid =
        create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
            .await;
    set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
    let rev = last_revision(&app, &repo).await;
    let (status, _) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
    assert_eq!(status, StatusCode::OK);

    let repo_state = state.repo(repo.parse().unwrap()).unwrap();
    std::fs::write(root.join("new.txt"), b"x").unwrap();
    let head = |r: &metafolder_daemon::state::RepoState| {
        metafolder_daemon::store::Log::head(&*r.conn.lock().unwrap()).unwrap()
    };
    let before = head(&repo_state);
    let rs = repo_state.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        metafolder_daemon::reconcile::reconcile(&rs).map(|_| ())
    })
    .await
    .unwrap();
    assert_eq!(outcome.err().map(|e| e.status), Some(StatusCode::LOCKED));
    assert_eq!(head(&repo_state), before, "nothing was written");
    request(&app, "POST", &format!("/repos/{repo}/revert/abort"), None).await;
}

/// A plan names what it was asked for or refuses: `1,x` gave the plan of
/// operation 1 alone, as if `x` had not been written.
#[tokio::test]
async fn test_a_plan_refuses_an_operation_id_that_is_not_a_number() {
    let (app, repo, _root) = setup("plan_bad_id").await;
    let (status, body) =
        request(&app, "GET", &format!("/repos/{repo}/revert/plan?target_op_ids=1,x"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// Two endings of one coordinated revert at once — `commit` and `abort`, or two
/// `commit`s: one ends it, the other is refused, and what is written is what
/// the one that ended it said. The test holds the store so both requests are
/// past their first look at the lock before either has the store; the lock was
/// read and released outside it, so an `abort` answered "nothing written"
/// while the `commit` waiting behind it wrote the revert, and two `commit`s
/// both wrote it.
#[tokio::test(flavor = "multi_thread")]
// Holding the store across the wait is the test: the requests run on other
// threads and block on it.
#[allow(clippy::await_holding_lock)]
async fn test_two_concurrent_endings_end_the_revert_once() {
    for second in ["abort", "commit"] {
        let state = Arc::new(common::watching_state());
        let app = routes::build(state.clone());
        let root = TempDir::new("revert_two_endings");
        common::seed_config(&root);
        let (_, body) =
            request(&app, "POST", "/repos/init", Some(json!({"root": root.to_str().unwrap()})))
                .await;
        let repo = body["repo_uuid"].as_str().unwrap().to_string();
        let uuid =
            create(&app, &repo, json!([{"name": "rating", "value": {"type": "int", "value": 3}}]))
                .await;
        set_field(&app, &repo, &uuid, "rating", json!({"type": "int", "value": 5})).await;
        let rev = last_revision(&app, &repo).await;
        let (status, plan) = start(&app, &repo, json!({"target": {"log_context_id": rev}})).await;
        assert_eq!(status, StatusCode::OK, "start failed: {plan}");
        let op = plan["operations"][0]["id"].as_i64().unwrap();
        let (_, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
        let operations_before = log["operations"].as_array().unwrap().len();

        let repo_state = state.repo(repo.parse().unwrap()).unwrap();
        let held = repo_state.conn.lock().unwrap();
        let ending = |what: &'static str| {
            let (app, repo) = (app.clone(), repo.clone());
            tokio::spawn(async move {
                let body = (what == "commit").then(|| json!({"apply": [op]}));
                (what, request(&app, "POST", &format!("/repos/{repo}/revert/{what}"), body).await.0)
            })
        };
        let first = ending("commit");
        // Time for each to reach the store; a slower machine only weakens the
        // test, it cannot make it fail.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let other = ending(second);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(held);
        drop(repo_state);
        let outcomes = [first.await.unwrap(), other.await.unwrap()];
        let ended: Vec<_> = outcomes.iter().filter(|(_, s)| *s == StatusCode::OK).collect();
        assert_eq!(ended.len(), 1, "{second}: one ending ends it, not {outcomes:?}");
        assert!(
            outcomes.iter().any(|(_, s)| *s == StatusCode::CONFLICT),
            "{second}: the other is refused: {outcomes:?}"
        );
        let expected = if ended[0].0 == "commit" { 3 } else { 5 };
        assert_eq!(
            field_of(&app, &repo, &uuid, "rating").await,
            Some(json!({"type": "int", "value": expected})),
            "{second}: written as {} said",
            ended[0].0
        );
        let (_, log) = request(&app, "GET", &format!("/repos/{repo}/log"), None).await;
        let written = log["operations"].as_array().unwrap().len() - operations_before;
        assert_eq!(written, usize::from(ended[0].0 == "commit"), "{second}: written once: {log}");
    }
}

// ── Back to a time (doc "Reverting everything since a time") ────────────────

/// The log's operations, oldest first.
async fn log_ops(app: &Router, repo: &str) -> Vec<Value> {
    let (status, body) = request(app, "GET", &format!("/repos/{repo}/log"), None).await;
    assert_eq!(status, StatusCode::OK, "log failed: {body}");
    body["operations"].as_array().unwrap().clone()
}

/// A time at or after every operation written so far, and before every one
/// written next: the clock is let move on past it.
async fn now_between(app: &Router, repo: &str) -> i64 {
    let t = log_ops(app, repo).await.last().unwrap()["timestamp"].as_i64().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    t
}

/// The newest operation's id.
async fn head_op(app: &Router, repo: &str) -> i64 {
    log_ops(app, repo).await.last().unwrap()["id"].as_i64().unwrap()
}

fn int(v: i64) -> Value {
    json!({"type": "int", "value": v})
}

#[tokio::test]
async fn test_since_reverts_every_change_written_after_the_time() {
    let (app, repo, _root) = setup("since_changes").await;
    let uuid = create(&app, &repo, json!([{"name": "rating", "value": int(1)}])).await;
    let t = now_between(&app, &repo).await;
    set_field(&app, &repo, &uuid, "rating", int(2)).await;
    set_field(&app, &repo, &uuid, "rating", int(3)).await;
    let other = create(&app, &repo, json!([{"name": "rating", "value": int(9)}])).await;

    let (status, body) = revert(&app, &repo, json!({"target": {"since": t}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(body["reverted_operations"].as_array().unwrap().len(), 3, "{body}");
    assert_eq!(field_of(&app, &repo, &uuid, "rating").await.unwrap()["value"], 1);
    let (status, _) =
        request(&app, "GET", &format!("/repos/{repo}/metarecords/{other}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the metarecord created since should be gone");
}

/// What was done and undone since the time is left alone; an undo since the
/// time of a change made before it is reverted — the change comes back, as
/// it stood at the time.
#[tokio::test]
async fn test_since_goes_back_to_the_state_at_the_time() {
    let (app, repo, _root) = setup("since_state").await;
    let uuid = create(&app, &repo, json!([{"name": "a", "value": int(1)}])).await;
    set_field(&app, &repo, &uuid, "b", int(1)).await;
    let b_set = head_op(&app, &repo).await;
    let t = now_between(&app, &repo).await;

    // After the time: b's earlier set undone; a set and undone.
    let (status, body) = revert(&app, &repo, json!({"target": {"op_ids": [b_set]}})).await;
    assert_eq!(status, StatusCode::OK, "undo of b failed: {body}");
    let b_undo = head_op(&app, &repo).await;
    set_field(&app, &repo, &uuid, "a", int(2)).await;
    let a_set = head_op(&app, &repo).await;
    let (status, body) = revert(&app, &repo, json!({"target": {"op_ids": [a_set]}})).await;
    assert_eq!(status, StatusCode::OK, "undo of a failed: {body}");
    assert_eq!(field_of(&app, &repo, &uuid, "b").await, None);

    let (status, body) = revert(&app, &repo, json!({"target": {"since": t}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(body["reverted_operations"], json!([b_undo]), "{body}");
    assert_eq!(field_of(&app, &repo, &uuid, "a").await.unwrap()["value"], 1);
    assert_eq!(field_of(&app, &repo, &uuid, "b").await.unwrap()["value"], 1);
}

/// A redo since the time of an undo made before it is reverted: the change
/// is undone again, as it was at the time.
#[tokio::test]
async fn test_since_reverts_a_redo_of_an_earlier_undo() {
    let (app, repo, _root) = setup("since_redo").await;
    let uuid = create(&app, &repo, json!([{"name": "a", "value": int(1)}])).await;
    set_field(&app, &repo, &uuid, "a", int(2)).await;
    let a_set = head_op(&app, &repo).await;
    let (status, body) = revert(&app, &repo, json!({"target": {"op_ids": [a_set]}})).await;
    assert_eq!(status, StatusCode::OK, "undo failed: {body}");
    let undo = head_op(&app, &repo).await;
    let t = now_between(&app, &repo).await;
    let (status, body) = revert(&app, &repo, json!({"target": {"op_ids": [undo]}})).await;
    assert_eq!(status, StatusCode::OK, "redo failed: {body}");
    assert_eq!(field_of(&app, &repo, &uuid, "a").await.unwrap()["value"], 2);

    let (status, body) = revert(&app, &repo, json!({"target": {"since": t}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(field_of(&app, &repo, &uuid, "a").await.unwrap()["value"], 1);
}

/// The watcher's operations since the time stay: they describe the disk. (A
/// reconcile is not one of them: the user asked for it, as undo sees it.)
#[tokio::test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
async fn test_since_leaves_the_watchers_operations() {
    let (app, repo, root) = setup("since_watcher").await;
    watch_root(&app, &repo).await;
    std::fs::write(root.join("old.txt"), b"x").unwrap();
    reconcile(&app, &repo).await;
    wait_for_no_pending(&app, &repo).await;
    let t = now_between(&app, &repo).await;
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    wait_for_file_moved(&app, &repo).await;
    let watched: Vec<Value> = log_ops(&app, &repo)
        .await
        .into_iter()
        .filter(|o| o["timestamp"].as_i64().unwrap() > t)
        .collect();
    assert!(watched.iter().all(|o| o["origin"] == "watcher"), "{watched:?}");

    let (status, body) = revert(&app, &repo, json!({"target": {"since": t}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    assert_eq!(body["reverted_operations"], json!([]), "{body}");
    assert_eq!(body["log_context"], Value::Null, "nothing to revert writes nothing");
    assert!(root.join("new.txt").exists());
}

#[tokio::test]
async fn test_since_before_the_log_begins_is_not_found() {
    let (app, repo, _root) = setup("since_too_old").await;
    let (status, body) = revert(&app, &repo, json!({"target": {"since": 0}})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn test_since_names_its_log_context_and_has_a_plan() {
    let (app, repo, _root) = setup("since_plan").await;
    let uuid = create(&app, &repo, json!([{"name": "a", "value": int(1)}])).await;
    let t = now_between(&app, &repo).await;
    set_field(&app, &repo, &uuid, "a", int(2)).await;
    let a_set = head_op(&app, &repo).await;

    let (status, body) = plan(&app, &repo, &format!("target_since={t}")).await;
    assert_eq!(status, StatusCode::OK, "plan failed: {body}");
    let ids: Vec<i64> =
        body["operations"].as_array().unwrap().iter().map(|o| o["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![a_set]);
    let (status, _) = plan(&app, &repo, &format!("target_since={t}&only=changes")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "only narrows a log_context_id target");

    let (status, body) = revert(&app, &repo, json!({"target": {"since": t}})).await;
    assert_eq!(status, StatusCode::OK, "revert failed: {body}");
    let log_context = body["log_context"].as_i64().unwrap();
    let (_, log_context) =
        request(&app, "GET", &format!("/repos/{repo}/contexts/{log_context}"), None).await;
    let name = log_context["name"].as_str().unwrap();
    assert!(name.starts_with("rollback to "), "{name}");
}
