//! Axum route handlers. Blocking store work is dispatched through
//! `tokio::task::spawn_blocking`; every error is rendered as the JSON
//! `{"error": ...}` shape via [`ApiError`].

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use metafolder_core::metarecord::{Field, FieldType, MetaRecord, Value, ZERO_UUID};
use metafolder_core::sync::MutexExt;

use metafolder_core::query::{FollowTarget, Query as MetaQuery};
use metafolder_core::slowlog;

use crate::error::ApiError;
use crate::log::Writer;
use crate::orphans;
use crate::pagination::Page;
use crate::query_result::SortKey;
use crate::repo::RepoLocator;
use crate::reserved;
use crate::state::{AppState, RepoState, RevertLock};
use crate::store::Rows;
use crate::tasks::TaskKind;

mod fs;
mod history;
mod query;
mod records;
mod repos;
mod revert;
mod schema;
mod sync;
mod tree;

pub(crate) use query::resolve_query_uuids;

use self::{
    fs::*, history::*, query::*, records::*, repos::*, revert::*, schema::*, sync::*, tree::*,
};

pub fn build(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/diagnostics", get(diagnostics_since))
        .route("/tasks", get(list_all_tasks))
        .route("/repos", get(list_repos))
        .route("/repos/init", post(init_repo))
        .route("/repos/{repo}/check", post(check_repo))
        .route("/repos/{repo}/backup", post(backup_repo))
        .route("/repos/{repo}/calibrate-threshold", post(calibrate_threshold))
        .route("/repos/{repo}/restore", post(restore_loaded_repo))
        .route("/repos/restore", post(restore_repo))
        .route("/repos/{repo}/reindex", post(reindex_repo))
        .route("/repos/{repo}/compact", post(compact_repo))
        .route("/repos/{repo}/memory", post(set_repo_memory))
        .route("/repos/load", post(load_repo))
        .route("/repos/borrow", post(borrow_repo))
        .route("/repos/{repo}/give-back", post(give_back_repo))
        .route("/repos/known", get(known_repos))
        .route("/repos/{repo}", get(get_repo).patch(rename_repo))
        .route("/repos/{repo}/unload", post(unload_repo))
        // ── Resource layer (single, directly-addressed) ──────────────────────
        .route("/repos/{repo}/metarecords", post(create_record_endpoint))
        .route("/repos/{repo}/metarecords/bulk", post(bulk_create_endpoint))
        .route("/repos/{repo}/metarecords/trash", post(trash_delete_endpoint))
        .route("/repos/{repo}/metarecords/move-out", post(move_out_endpoint))
        .route(
            "/repos/{repo}/metarecords/{uuid}",
            get(get_record_endpoint).put(put_metarecord).delete(delete_record_endpoint),
        )
        .route("/repos/{repo}/metarecords/{uuid}/fields", post(append_field))
        .route(
            "/repos/{repo}/metarecords/{uuid}/fields/{name}",
            get(get_record_field)
                .put(set_record_field)
                .patch(replace_record_value)
                .delete(unset_record_field),
        )
        .route("/repos/{repo}/metarecords/{uuid}/fields/{name}/rename", post(rename_record_field))
        .route(
            "/repos/{repo}/metarecords/{uuid}/fields/{name}/resolve-tree",
            get(resolve_record_field_tree),
        )
        .route("/repos/{repo}/metarecords/{uuid}/mf-sync", get(get_record_mf_sync))
        .route("/repos/{repo}/metarecords/{uuid}/refresh", post(refresh_record))
        .route("/repos/{repo}/retype", post(retype_field))
        .route("/repos/{repo}/fields", get(list_fields))
        .route("/repos/{repo}/tree/roots", get(tree_roots))
        .route("/repos/{repo}/tree/children", get(tree_children))
        .route("/repos/{repo}/tree/resolve-path", post(resolve_tree_path))
        .route("/repos/{repo}/tree/resolve-paths", post(resolve_tree_paths))
        // ── Set layer (by predicate) ─────────────────────────────────────────
        .route("/repos/{repo}/query", post(run_query))
        .route("/repos/{repo}/query/profile", post(profile_query))
        .route("/repos/{repo}/query/delete", post(delete_by_query))
        .route("/repos/{repo}/query/fields/set", post(batch_set))
        .route("/repos/{repo}/query/fields/add", post(batch_add))
        .route("/repos/{repo}/query/fields/remove", post(batch_remove))
        .route("/repos/{repo}/query/fields/unset", post(batch_unset))
        .route("/repos/{repo}/query/fields/replace", post(batch_replace))
        .route("/repos/{repo}/query/fields/rename", post(batch_rename))
        .route("/repos/{repo}/query/fields/batch", post(batch_writes))
        .route("/repos/{repo}/query/fields/resolve-tree", post(query_resolve_tree))
        .route("/repos/{repo}/log", get(get_log))
        .route("/repos/{repo}/log/since", get(get_log_since))
        .route("/repos/{repo}/log/contexts", get(list_log_contexts))
        .route("/repos/{repo}/log/contexts/{id}", get(get_log_context_detail))
        .route("/repos/{repo}/contexts", post(create_log_context))
        .route("/repos/{repo}/contexts/{id}", get(get_log_context))
        .route("/repos/{repo}/log/prune", post(prune_log))
        .route("/repos/{repo}/revert", post(revert))
        .route("/repos/{repo}/revert/plan", get(revert_plan))
        .route("/repos/{repo}/revert/start", post(revert_start))
        .route("/repos/{repo}/revert/commit", post(revert_commit))
        .route("/repos/{repo}/revert/abort", post(revert_abort))
        .route("/repos/{repo}/schema", get(get_schema))
        .route("/repos/{repo}/schema/reload", post(reload_schema))
        .route("/repos/{repo}/schema/check", post(check_schema))
        .route("/repos/{repo}/tasks", get(list_repo_tasks))
        .route("/repos/{repo}/tasks/{task}", get(get_task))
        .route("/repos/{repo}/tasks/{task}/cancel", post(cancel_task))
        .route("/repos/{repo}/reconcile", post(full_reconcile))
        .route("/repos/{repo}/duplicates/scan", post(duplicates_scan))
        .route("/repos/{repo}/hash", post(hash_files))
        .route("/repos/{repo}/mounts", get(mounts))
        .route("/repos/{repo}/watch", get(watch_status))
        .route("/repos/{repo}/watch/pause", post(watch_pause))
        .route("/repos/{repo}/watch/resume", post(watch_resume))
        .route("/repos/{repo}/watch/hold", post(watch_hold))
        .route("/repos/{repo}/watch/release", post(watch_release))
        .route("/repos/{repo}/watch/exceeded", get(watch_exceeded_list).post(watch_exceeded_set))
        .route("/repos/{repo}/watch/check", post(watch_check))
        .route("/repos/{repo}/watch/activity", get(watch_activity_children).post(watch_activity_of))
        .route("/repos/{repo}/watch/activity/reset", post(watch_activity_reset))
        .route("/repos/{repo}/orphans/scan", post(orphans_scan))
        .route("/repos/{repo}/orphans/clear", post(orphans_clear))
        .route("/repos/{repo}/orphans/mark", post(orphans_mark))
        .route("/repos/{repo}/orphans/relink", post(orphans_relink))
        .route("/repos/{repo}/slow", get(slow_log).delete(clear_slow_log))
        .route("/repos/{repo}/activity", post(note_activity))
        .route("/repos/{repo}/wear", get(storage_wear))
        .route("/repos/{repo}/fold", post(fold_repo))
        .route("/repos/{repo}/eligibility", post(eligibility_explain))
        .route("/repos/{repo}/ignore/effective", get(effective_ignore))
        // ── Cross-repo sync (doc "Sync endpoints") ─────────────────────────────────────
        .route("/sync/{a}/{b}/links", get(sync_list_links).post(sync_create_link))
        .route("/sync/{a}/{b}/links/{link}", get(sync_get_link).delete(sync_delete_link))
        .route("/sync/{a}/{b}/links/commit", post(sync_commit))
        .route("/sync/{a}/{b}/status", get(sync_status))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, count_activity))
        .layer(axum::middleware::from_fn(name_operation))
}

/// The router with the session-token authentication layer (doc "Session tokens"): every
/// request must carry `Authorization: Bearer <token>`. Used by the daemon
/// binary; tests drive [`build`] directly (no network, no token).
pub fn build_authenticated(state: Arc<AppState>, token: Arc<str>) -> Router {
    build(state).layer(axum::middleware::from_fn_with_state(token, require_token))
}

/// Counts a request as activity of the repositories its path names, for as long
/// as it lasts (doc "Folding in idle time"), unless it says it is not
/// (`X-Metafolder-Activity: off`). The watcher and the daemon's workers are not
/// requests, so they never count.
async fn count_activity(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let counts = request
        .headers()
        .get(metafolder_core::context::ACTIVITY_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| !v.trim().eq_ignore_ascii_case("off"));
    let _operations: Vec<crate::folding::Operation> = if counts {
        repos_named(request.uri().path())
            .into_iter()
            .filter_map(|uuid| state.repo(uuid).ok())
            .map(|repo| crate::folding::begin_operation(&repo))
            .collect()
    } else {
        Vec::new()
    };
    next.run(request).await
}

/// The repositories a path names: the uuid after `repos`, the two after `sync`.
fn repos_named(path: &str) -> Vec<Uuid> {
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let take = match segments.first() {
        Some(&"repos") => 1,
        Some(&"sync") => 2,
        _ => return Vec::new(),
    };
    segments[1..].iter().take(take).filter_map(|s| Uuid::try_parse(s).ok()).collect()
}

/// What the request layer knows about the operation being served, carried to
/// the blocking thread that will time it (doc "Slow log").
///
/// A task-local rather than an argument: the name of the operation is a
/// property of the *request*, known only here, while the timing happens deep in
/// a handler — and threading it through every handler signature would put
/// diagnostics in the type of every route.
#[derive(Clone)]
struct RequestInfo {
    /// Method plus matched route pattern (`POST /repos/:repo/query`).
    op: String,
    /// The client's correlation id, if it sent one.
    op_id: Option<String>,
    /// What the user asked for, in the client's own words.
    client: Option<String>,
    /// The log context the client writes in (`X-Metafolder-Log-Context`,
    /// doc "Log contexts"); `None` for none, `0` included.
    log_context: Option<i64>,
}

/// Where the request being served writes — [`crate::log::current_context`],
/// for a route.
pub(crate) fn request_context() -> crate::log::WriteContext {
    crate::log::current_context()
}

/// The context a task spawned off the request being served writes in,
/// named `name` when the request names no log context: entered on the task's own
/// thread with [`crate::log::enter_context`].
pub(crate) fn task_context(name: &str) -> crate::log::WriteContext {
    match REQUEST.try_with(|info| info.log_context) {
        Ok(log_context) => crate::log::WriteContext::of_request(log_context, name),
        Err(_) => crate::log::WriteContext::new(name),
    }
}

tokio::task_local! {
    static REQUEST: RequestInfo;
}

/// Names every request for the slow-operation log. The layer only *names* it:
/// whether anything is recorded is decided per repository, when the operation
/// ends (see [`with_repo`]).
async fn name_operation(
    // Taken as an extractor rather than read out of the extensions: it is the
    // route *pattern* (`/repos/:repo/query`), the shape a reader groups by,
    // where the URI is one occurrence of it.
    matched: Option<axum::extract::MatchedPath>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Everything borrowed from the request is read in this block and nothing
    // borrowed outlives it: a borrow of the request held across the `await`
    // below would make the middleware's future non-`Send` (the body is not
    // `Sync`), which no error message says plainly.
    let info = {
        // In the `:repo` form the log was always written in, not axum's
        // `{repo}`: its entries, and the notes named after routes, stay valid.
        let route = match &matched {
            Some(p) => metafolder_core::doc_gen::display_route(p.as_str()),
            None => request.uri().path().to_string(),
        };
        let log_context = match request.headers().get(metafolder_core::context::LOG_CONTEXT_HEADER)
        {
            None => None,
            Some(v) => match v.to_str().ok().and_then(|s| s.trim().parse::<i64>().ok()) {
                Some(0) => None,
                Some(id) => Some(id),
                None => {
                    return ApiError::bad_request(
                        "X-Metafolder-Log-Context must be a log context id (an integer)",
                    )
                    .into_response()
                }
            },
        };
        RequestInfo {
            op: format!("{} {route}", request.method()),
            op_id: short_header(request.headers(), "x-metafolder-op-id"),
            client: short_header(request.headers(), "x-metafolder-context"),
            log_context,
        }
    };
    REQUEST.scope(info, next.run(request)).await
}

/// One client-supplied header, capped: a rogue client must not be able to fill
/// the log with a single entry.
fn short_header(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().take(slowlog::MAX_CONTEXT_CHARS).collect())
}

/// Rejects requests whose bearer token does not match (constant-time).
async fn require_token(
    State(token): State<Arc<str>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let authorized = metafolder_core::auth::bearer_token(provided)
        .map(|t| metafolder_core::auth::constant_time_eq(t, &token))
        .unwrap_or(false);
    if authorized {
        next.run(request).await
    } else {
        ApiError::unauthorized("missing or invalid session token").into_response()
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn parse_uuid(s: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(s).map_err(|_| ApiError::bad_request(format!("invalid UUID: '{s}'")))
}

pub fn hex(uuid: Uuid) -> String {
    uuid.as_simple().to_string()
}

/// Runs blocking repository work on the blocking thread pool.
async fn with_repo<T, F>(state: &AppState, repo_uuid: Uuid, f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&RepoState) -> Result<T, ApiError> + Send + 'static,
{
    let repo = state.ready_repo(repo_uuid)?;
    // The whole blocking closure is the operation, so the timing starts and
    // ends on the one thread that runs it (doc "Slow log").
    let info = REQUEST.try_with(|info| info.clone()).ok();
    tokio::task::spawn_blocking(move || {
        let _repo = crate::diagnostics::in_repo(repo.uuid());
        let _context = info.as_ref().map(|info| {
            crate::log::enter_context(crate::log::WriteContext::of_request(
                info.log_context,
                info.op.clone(),
            ))
        });
        let _timed = info.map(|info| {
            let guard = slowlog::begin(repo.slowlog.clone(), info.op);
            if let Some(id) = info.op_id {
                slowlog::set_op_id(id);
            }
            if let Some(client) = info.client {
                slowlog::note("client", client);
            }
            guard
        });
        f(&repo)
    })
    .await
    .map_err(|e| ApiError::internal(format!("blocking task failed: {e}")))?
}

/// Fetches the full metadata object of a metarecord, or 404.
fn metarecord_response(conn: &dyn crate::store::Store, uuid: Uuid) -> Result<MetaRecord, ApiError> {
    Rows::metarecord(conn, uuid)?
        .ok_or_else(|| ApiError::not_found(format!("Metarecord not found: {uuid}")))
}

fn check_writable(name: &str, force: bool) -> Result<(), ApiError> {
    reserved::check_writable(name, force).map_err(ApiError::bad_request)
}

/// Delta validation against the user schema: called after applying a user
/// write (inside the transaction), with the touched field names. On
/// violation the caller drops the Writer, rolling the whole write back.
fn validate_schema(
    repo_state: &RepoState,
    conn: &dyn crate::store::Store,
    uuid: Uuid,
    touched: &[String],
) -> Result<(), ApiError> {
    let guard = repo_state.schema.lock_recover();
    let Some(schema) = guard.as_ref() else {
        return Ok(());
    };
    let violations = crate::schema::validate_entry_fields(schema, conn, uuid, touched)?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(crate::schema::violation_error(violations))
    }
}

/// [`validate_schema`]'s violations, as the wire carries them, instead of a
/// refusal: what a dry run answers (doc "Metarecord endpoints").
fn schema_violations(
    repo_state: &RepoState,
    conn: &dyn crate::store::Store,
    uuid: Uuid,
    touched: &[String],
) -> Result<Vec<serde_json::Value>, ApiError> {
    let guard = repo_state.schema.lock_recover();
    let Some(schema) = guard.as_ref() else {
        return Ok(Vec::new());
    };
    // One name per field: a field written in several rows is checked once,
    // not once per row.
    let mut names: Vec<String> = touched.to_vec();
    names.sort();
    names.dedup();
    let violations = crate::schema::validate_entry_fields(schema, conn, uuid, &names)?;
    Ok(violations.iter().map(|v| serde_json::to_value(v).expect("violation")).collect())
}

/// The types of `uuid`: its `mf_schema` values.
pub(crate) fn types_of(
    conn: &dyn crate::store::Store,
    uuid: Uuid,
) -> Result<Vec<String>, ApiError> {
    Ok(Rows::rows_named(conn, uuid, "mf_schema")?
        .into_iter()
        .filter_map(|r| match r.value {
            Value::String(s) => Some(s),
            _ => None,
        })
        .collect())
}

/// Writes into `uuid` the rows the constraints of `types` require and it
/// lacks — with the global constraints too when `global`, at its creation —,
/// each at its default (doc "Completing a type's required fields"). Returns
/// the fields those constraints bear on: the record is to be checked on all
/// of them, not only on what the write named, so that a type is refused to a
/// record that breaks it. No schema: nothing to do.
pub(crate) fn complete_types(
    repo_state: &RepoState,
    writer: &mut Writer,
    uuid: Uuid,
    types: &[String],
    global: bool,
) -> Result<Vec<String>, ApiError> {
    let (required, fields) = {
        let guard = repo_state.schema.lock_recover();
        let Some(schema) = guard.as_ref() else { return Ok(Vec::new()) };
        (schema.required(types, global), schema.fields_of(types, global))
    };
    for (field, min, value) in required {
        // One row at most: a field never holds a value twice (doc "No
        // duplicate rows"), nor `nothing` beside anything. A minimum of two
        // the record lacks more than one row of stays unmet, and refused.
        let held = Rows::rows_named(writer.store(), uuid, &field)?.len() as u64;
        if held < min {
            writer.append_field(uuid, &field, value)?;
        }
    }
    Ok(fields)
}

/// [`complete_types`] for a metarecord just created: every type it has, and
/// the global constraints. Adds the fields to check to `touched`.
pub(crate) fn complete_created(
    repo_state: &RepoState,
    writer: &mut Writer,
    uuid: Uuid,
    touched: &mut Vec<String>,
) -> Result<(), ApiError> {
    if repo_state.schema.lock_recover().is_none() {
        return Ok(());
    }
    let types = types_of(writer.store(), uuid)?;
    for field in complete_types(repo_state, writer, uuid, &types, true)? {
        if !touched.contains(&field) {
            touched.push(field);
        }
    }
    Ok(())
}

/// The holders of some types before a write to many records, to tell after
/// it which records it gave one of them ([`TypeGains::gained`]).
pub(crate) struct TypeGains(Vec<(String, roaring::RoaringBitmap)>);

impl TypeGains {
    /// Watches the types among `written` when the write is to `mf_schema`
    /// (and the repository has a schema); watches nothing otherwise.
    pub(crate) fn watch(
        repo_state: &RepoState,
        writer: &Writer,
        name: &str,
        written: &[Value],
    ) -> Result<Self, ApiError> {
        let mut watched = Vec::new();
        if name != "mf_schema" || repo_state.schema.lock_recover().is_none() {
            return Ok(TypeGains(watched));
        }
        for value in written {
            let Value::String(ty) = value else { continue };
            if watched.iter().any(|(t, _)| t == ty) {
                continue;
            }
            watched.push((ty.clone(), writer.value_holders("mf_schema", value)?));
        }
        Ok(TypeGains(watched))
    }

    /// The records that hold a watched type now and did not before, with the
    /// types they gained — `created` left out, completed as creations.
    pub(crate) fn gained(
        &self,
        writer: &Writer,
        created: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<String>)>, ApiError> {
        let mut by_uuid: std::collections::BTreeMap<Uuid, Vec<String>> = Default::default();
        for (ty, before) in &self.0 {
            let now = writer.value_holders("mf_schema", &Value::String(ty.clone()))?;
            for uuid in writer.uuids_of(&(now - before))? {
                if !created.contains(&uuid) {
                    by_uuid.entry(uuid).or_default().push(ty.clone());
                }
            }
        }
        Ok(by_uuid.into_iter().collect())
    }
}

/// Shared scaffold for the single-metarecord write handlers (`patch`, `append`,
/// `replace`, `delete`): runs on the blocking pool, gates on repository
/// writability, opens a logged [`Writer`], lets `write` resolve the touched
/// field name(s) and perform the mutation, then runs schema delta validation
/// over those names and commits. Returns the resulting metarecord (handlers that
/// answer 204 simply discard it). A validation failure or any closure error
/// drops the Writer, rolling the whole write back.
///
/// With an optional optimistic-concurrency precondition (doc "Conditional writes"):
/// when `expected_version` is given and the metarecord's
/// current version differs, the write is rejected with `409` (nothing written,
/// no write), fenced by the transaction's exclusive lock.
async fn write_record_checked<F>(
    state: &AppState,
    repo_uuid: Uuid,
    uuid: Uuid,
    expected_version: Option<u64>,
    write: F,
) -> Result<MetaRecord, ApiError>
where
    F: FnOnce(&mut Writer) -> Result<Vec<String>, ApiError> + Send + 'static,
{
    with_repo(state, repo_uuid, move |repo_state| {
        repo_state.ensure_writable()?;
        let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        let mut writer = repo_state.writer(&mut conn, request_context())?;
        ensure_version(writer.store(), uuid, expected_version)?;
        let has_schema = repo_state.schema.lock_recover().is_some();
        let before = if has_schema { types_of(writer.store(), uuid)? } else { Vec::new() };
        let mut touched = slowlog::timed("write.fields", || write(&mut writer))?;
        if has_schema && touched.iter().any(|n| n == "mf_schema") {
            // A type given: what it requires is added, and the record checked
            // on every field it constrains.
            let added: Vec<String> = types_of(writer.store(), uuid)?
                .into_iter()
                .filter(|t| !before.contains(t))
                .collect();
            if !added.is_empty() {
                for field in complete_types(repo_state, &mut writer, uuid, &added, false)? {
                    if !touched.contains(&field) {
                        touched.push(field);
                    }
                }
            }
        }
        slowlog::timed("validate.schema", || {
            validate_schema(repo_state, writer.store(), uuid, &touched)
        })?;
        let effects = writer.effects();
        slowlog::timed("commit", || writer.commit())?;
        repo_state.settle(&conn, &effects)?;
        metarecord_response(&conn, uuid)
    })
    .await
}

/// The records of `changed` that a constraint on `field` could be violated
/// by, once `written` is written to them: the ones to validate after a write
/// to many records. It is a question to the counters the write transaction
/// keeps ([`crate::schema::breaches`]), not a read of each record nor of the
/// repository, so a batch of ten thousand costs what one of ten does; the
/// records it names are validated as ever. A store that cannot say names
/// every changed record.
pub(crate) fn schema_suspects(
    repo_state: &RepoState,
    writer: &Writer,
    changed: &roaring::RoaringBitmap,
    field: &str,
    written: &[Value],
) -> Result<Vec<Uuid>, ApiError> {
    let guard = repo_state.schema.lock_recover();
    let Some(schema) = guard.as_ref().filter(|s| s.constrains(field)) else {
        return Ok(Vec::new());
    };
    let hit = crate::schema::breaches(schema, writer, field, written, changed)?
        .unwrap_or_else(|| changed.clone());
    Ok(writer.uuids_of(&hit)?)
}

/// [`write_matches`] for a write that names the records by dense id, the
/// bitmap the query ends with (doc "Mass operations in the log"): nothing is
/// read per record, so a batch of ten thousand costs what one of ten does —
/// the schema check too, which reads only the records it finds in breach.
/// `written` is what the write puts in the field, for that check.
#[allow(clippy::too_many_arguments)]
async fn write_matched_ids<F>(
    state: &AppState,
    repo_uuid: Uuid,
    name: String,
    force: bool,
    query: MetaQuery,
    written: Vec<Value>,
    mut write: F,
) -> Result<Json<serde_json::Value>, ApiError>
where
    F: FnMut(&mut Writer, &roaring::RoaringBitmap) -> Result<roaring::RoaringBitmap, ApiError>
        + Send
        + 'static,
{
    with_repo(state, repo_uuid, move |repo_state| {
        repo_state.ensure_writable()?;
        check_writable(&name, force)?;
        slowlog::note("field", name.as_str());
        let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        let cache = repo_state.tree();
        let ids = query::resolve_query_ids(&conn, &cache, &query)?;

        let mut writer = repo_state.writer(&mut conn, request_context())?;
        let writing = slowlog::phase("write.fields");
        let gains = TypeGains::watch(repo_state, &writer, &name, &written)?;
        let changed = write(&mut writer, &ids)?;
        let updated = changed.len();
        for uuid in schema_suspects(repo_state, &writer, &changed, &name, &written)? {
            slowlog::timed("validate.schema", || {
                validate_schema(repo_state, writer.store(), uuid, std::slice::from_ref(&name))
            })?;
        }
        for (uuid, types) in gains.gained(&writer, &[])? {
            let fields = complete_types(repo_state, &mut writer, uuid, &types, false)?;
            slowlog::timed("validate.schema", || {
                validate_schema(repo_state, writer.store(), uuid, &fields)
            })?;
        }
        drop(writing);
        let effects = writer.effects();
        slowlog::timed("commit", || writer.commit())?;
        repo_state.settle(&conn, &effects)?;
        slowlog::note("updated", updated.to_string());
        Ok(Json(json!({ "updated": updated })))
    })
    .await
}

/// The optional `?expected_version=` optimistic-concurrency query parameter on
/// single-record write endpoints.
#[derive(serde::Deserialize, Default)]
struct ExpectedVersion {
    expected_version: Option<u64>,
}

/// 409 (no write written) when `expected` is given and the metarecord's
/// current version differs — the optimistic-concurrency precondition used by
/// cross-repo sync propagation (doc "Conditional writes").
fn ensure_version(
    conn: &dyn crate::store::Store,
    uuid: Uuid,
    expected: Option<u64>,
) -> Result<(), ApiError> {
    if let Some(expected) = expected {
        let current = Rows::version(conn, uuid)?;
        if current != Some(expected) {
            return Err(ApiError::conflict(format!(
                "expected_version {expected} but current is {}",
                current.map_or("absent".to_string(), |v| v.to_string())
            )));
        }
    }
    Ok(())
}

/// 404 unless the metarecord exists. Shared by the write handlers that target
/// a metarecord by uuid rather than by an existing field row.
fn ensure_exists(conn: &dyn crate::store::Store, uuid: Uuid) -> Result<(), ApiError> {
    if Rows::version(conn, uuid)?.is_none() {
        return Err(ApiError::not_found(format!("Metarecord not found: {uuid}")));
    }
    Ok(())
}

#[cfg(test)]
mod doc_gen {
    //! The daemon's half of the `HTTP endpoint` catalog of the documentation
    //! wiki: one generated note per method and route of [`super::build`], read
    //! from this file's source (`metafolder_core::doc_gen::routes`; rewritten by
    //! `scripts/dev/doc gen`, checked here otherwise).

    use metafolder_core::doc_gen::{endpoint_notes, generated_dir, routes, sync_generated};

    /// The source of `build`, the router.
    fn router_source() -> &'static str {
        let src = include_str!("mod.rs");
        let start = src.find("pub fn build(").unwrap();
        let end = src.find("pub fn build_authenticated(").unwrap();
        &src[start..end]
    }

    #[test]
    fn every_route_is_read() {
        let src = router_source();
        let found = routes(src);
        let mut paths: Vec<&str> = found.iter().map(|r| r.path.as_str()).collect();
        paths.dedup();
        assert_eq!(paths.len(), src.matches(".route(").count(), "{paths:#?}");
        assert!(found.iter().any(|r| r.method == "PATCH" && r.path == "/repos/:repo"));
    }

    #[test]
    fn the_wiki_catalog_matches_the_code() {
        let found = routes(router_source());
        let notes = endpoint_notes("daemon", &found);
        assert_eq!(notes.len(), found.len(), "two endpoints share a file name");
        let dir = generated_dir(env!("CARGO_MANIFEST_DIR"), "HTTP endpoint").join("daemon");
        sync_generated(&dir, &notes).unwrap();
    }
}
