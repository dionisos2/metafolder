//! Single metarecords (doc "Metarecord endpoints"): create (one or in bulk), read,
//! delete, trash, per-name field access, and field rows by id.

use super::*;

#[derive(Deserialize)]
pub(super) struct CreateBody {
    fields: Vec<Field>,
    #[serde(default)]
    force: bool,
    /// Optional caller-supplied UUID (sync bare-record creation, doc "Sync endpoints").
    /// Rejected with 409 if a metarecord already has it.
    #[serde(default)]
    uuid: Option<String>,
    /// An existing filesystem path the new metarecord stands for (doc
    /// "Recording a path"): its `mfr_*` fields are read from disk, and it gets
    /// `mf_watch = false` unless `fields` sets `mf_watch`.
    #[serde(default)]
    path: Option<std::path::PathBuf>,
    /// With `path`: also create the metarecords of the parent directories that
    /// have none. Without it, missing parents are a `409` listing them.
    #[serde(default)]
    parents: bool,
}

#[derive(Deserialize)]
pub(super) struct TrashDeleteBody {
    uuids: Vec<String>,
    /// Delete even when something outside the set still references one of them.
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
pub(super) struct MoveOutBody {
    uuids: Vec<String>,
    /// Delete even when something outside the set still references one of them.
    #[serde(default)]
    force: bool,
    /// Answer every referrer and write nothing: the move's check, made before
    /// anything is touched.
    #[serde(default)]
    check: bool,
}

/// The metarecords, outside `targets`, that hold a reference to one of them.
///
/// Served from the index's reverse maps: the repository's reference-typed field
/// names come from the catalogue (a handful), and each one answers "who points
/// at this set" with one bitmap lookup per target. Proportional to the number of
/// reference-typed *fields*, never to the number of rows — it must not become a
/// scan of the value columns.
///
/// `ExternalRef` and `RefBase` values do not populate those reverse maps, so an
/// inbound reference of either kind is not seen. The gap is named in doc "What
/// trashing does" rather than left to be discovered.
fn inbound_referrers(
    conn: &dyn crate::store::Store,
    cache: &crate::forest::Forest,
    targets: &[Uuid],
) -> Result<Vec<Uuid>, ApiError> {
    let fields: Vec<String> = {
        let engine = engine(conn)?;
        ["ref", "tree_ref", "hierarchy_ref"]
            .iter()
            .flat_map(|ty| engine.field_catalog(Some(ty)))
            .map(|(name, _)| name)
            .collect()
    };
    let in_set: std::collections::HashSet<Uuid> = targets.iter().copied().collect();
    let mut referrers: Vec<Uuid> = Vec::new();
    // Chunked so the combinator-width cap cannot be reached by a repository
    // with an implausible number of reference fields.
    for chunk in fields.chunks(128) {
        let operands: Vec<MetaQuery> = chunk
            .iter()
            .map(|field| MetaQuery::Follows {
                field: field.clone(),
                target: FollowTarget::Condition(Box::new(MetaQuery::UuidIn {
                    uuids: targets.to_vec(),
                })),
            })
            .collect();
        let query = match operands.len() {
            0 => continue,
            1 => operands.into_iter().next().expect("one operand"),
            _ => MetaQuery::Or { operands },
        };
        for uuid in resolve_query_uuids(conn, cache, &query)? {
            // A reference from inside the set travels with it and comes back on
            // a restore: only the ones from outside would be left dangling.
            if !in_set.contains(&uuid) && !referrers.contains(&uuid) {
                referrers.push(uuid);
            }
        }
    }
    Ok(referrers)
}

/// `POST /repos/:repo/metarecords/trash`: deletes metarecords on the
/// trash-bin's behalf, in one write stamped `origin = 'trash'`
/// (doc "POST /repos/:repo/metarecords/trash").
///
/// The trash-bin's two halves have different owners: the bytes are the client's
/// business, the data model is the daemon's, and neither reaches into the
/// other's. This is the daemon's half.
///
/// The origin is fixed by *which endpoint was called*, never by a parameter — a
/// client able to name its own origin could pass its writes off as the daemon's
/// and put them out of reach of undo. That is why this is a route of its own
/// rather than a flag on `POST …/query/delete`.
///
/// No record-count cap: uuids are 32 characters each, so axum's 2 MiB body
/// limit already bounds a call at tens of thousands of them, and a trashing has
/// to be *one* write — paging it would break the thing it is for.
pub(super) async fn trash_delete_endpoint(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    payload: Result<Json<TrashDeleteBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuids: Vec<Uuid> =
        body.uuids.iter().map(|u| parse_uuid(u)).collect::<Result<_, ApiError>>()?;
    let force = body.force;
    with_repo(&state, repo_uuid, move |repo_state| {
        delete_set(repo_state, &uuids, force, Some(crate::log::ORIGIN_TRASH), "trash it")
    })
    .await
}

/// `POST /repos/:repo/metarecords/move-out`: deletes metarecords another
/// repository now holds, in one ordinary write (doc "POST
/// /repos/:repo/metarecords/move-out").
///
/// The trash endpoint's twin, refusing the same inbound references, but its
/// write carries no origin: the records are not in a trash-bin, they live on in
/// the repository they were moved to (doc "Moving records to another
/// repository"). With `check`, it answers every referrer and writes nothing.
pub(super) async fn move_out_endpoint(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    payload: Result<Json<MoveOutBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuids: Vec<Uuid> =
        body.uuids.iter().map(|u| parse_uuid(u)).collect::<Result<_, ApiError>>()?;
    let (force, check) = (body.force, body.check);
    with_repo(&state, repo_uuid, move |repo_state| {
        if check {
            let conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
            let referrers = inbound_referrers(&conn, &repo_state.tree(), &uuids)?;
            let named: Vec<String> = referrers.iter().map(|u| u.as_simple().to_string()).collect();
            return Ok(Json(json!({ "deleted": 0, "referrers": named })));
        }
        delete_set(repo_state, &uuids, force, None, "move it")
    })
    .await
}

/// Deletes `uuids` in one write stamped `origin`, refusing — unless `force` —
/// when a metarecord outside the set still references one of them. `verb` says,
/// in the refusal, what `force` would do anyway.
fn delete_set(
    repo_state: &RepoState,
    uuids: &[Uuid],
    force: bool,
    origin: Option<&str>,
    verb: &str,
) -> Result<Json<serde_json::Value>, ApiError> {
    repo_state.ensure_writable()?;
    let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());

    if !force {
        let cache = repo_state.tree();
        let referrers = inbound_referrers(&conn, &cache, uuids)?;
        if !referrers.is_empty() {
            let named: Vec<String> =
                referrers.iter().take(10).map(|u| u.as_simple().to_string()).collect();
            return Err(ApiError::conflict(format!(
                "{} metarecord(s) outside the set still reference it: {} — \
                 use force to {verb} anyway",
                referrers.len(),
                named.join(", ")
            )));
        }
    }

    let mut writer = repo_state.writer(&mut conn, request_context())?;
    if let Some(origin) = origin {
        writer.set_origin(origin)?;
    }
    let _phase = slowlog::phase("write.delete_set");
    let ids = writer.dense_ids_existing(uuids)?;
    // Every way of ceasing to be a live duplicate goes through
    // `leave_group`, so a group never outlives its members (doc
    // "Duplicates"): only the records that hold a link to one need it, and
    // which they are is one question to the field's holders.
    let leaving = writer.uuids_of(&writer.holders_among(crate::duplicates::GROUP_FIELD, &ids)?)?;
    for uuid in leaving {
        crate::duplicates::leave_group(&mut writer, crate::log::OpType::SetField, uuid)?;
    }
    // The rest is one deletion (doc "Mass operations in the log").
    writer.mass_delete_ids(&ids)?;
    let effects = writer.effects();
    slowlog::timed("commit", || writer.commit())?;
    repo_state.settle(&conn, &effects)?;
    slowlog::note("deleted", uuids.len().to_string());
    Ok(Json(json!({ "deleted": uuids.len() })))
}

/// The most metarecords one bulk create may carry. A cap in the shape of
/// [`ELIGIBILITY_MAX_PATHS`]: checked before any work, and the error names it so
/// the caller knows what to page by. Bodies are capped independently by axum's
/// 2 MiB `Json` limit, so a caller with fat metarecords pages sooner than this.
const BULK_CREATE_MAX_RECORDS: usize = 1000;

#[derive(Deserialize)]
pub(super) struct BulkCreateRecord {
    fields: Vec<Field>,
    /// Optional caller-supplied UUID, as on the single-record form.
    #[serde(default)]
    uuid: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct BulkCreateBody {
    metarecords: Vec<BulkCreateRecord>,
    /// Applies to every metarecord of the batch: the one caller that needs it
    /// (restoring `mfr_path` from the trash) needs it uniformly.
    #[serde(default)]
    force: bool,
    /// A UUID already taken is skipped and counted, instead of failing the
    /// batch. What a subtree restore needs when the watcher has re-tracked a
    /// node already, and what sync's bare-record creation does by hand today.
    #[serde(default)]
    skip_existing: bool,
    /// Validate the batch as the write would — the schema, the value types —
    /// then roll it back, the forest unchecked, answering every schema
    /// violation rather than refusing at the first (doc "Metarecord endpoints").
    #[serde(default)]
    dry_run: bool,
}

/// `POST /repos/:repo/metarecords/bulk`: creates many metarecords, each at its
/// own (optional) caller-supplied UUID, in **one write**
/// (doc "Metarecord endpoints").
///
/// All-or-nothing, like every other batch writer here: one [`Writer`], one
/// transaction, and the first refusal rolls the whole batch back. Records are
/// applied **in the order given** — the forest rejects a `TreeRef` whose parent
/// has no row yet, so a subtree must arrive parent-first.
///
/// Nothing carries a version: a metarecord's version is a hash of its content
/// (doc "Metarecord version"), so recreating one at its UUID with its fields
/// gives it back exactly the version it had.
pub(super) async fn bulk_create_endpoint(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    payload: Result<Json<BulkCreateBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    if body.metarecords.len() > BULK_CREATE_MAX_RECORDS {
        return Err(ApiError::bad_request(format!(
            "too many metarecords in one bulk create: {} (limit {BULK_CREATE_MAX_RECORDS}) — \
             send them in several calls",
            body.metarecords.len()
        )));
    }
    // Parsed up front so a malformed uuid costs no repository work.
    let supplied: Vec<Option<Uuid>> = body
        .metarecords
        .iter()
        .map(|r| r.uuid.as_deref().map(parse_uuid).transpose())
        .collect::<Result<_, _>>()?;

    with_repo(&state, repo_uuid, move |repo_state| {
        repo_state.ensure_writable()?;
        for record in &body.metarecords {
            for field in &record.fields {
                check_writable(&field.name, body.force)?;
            }
        }
        let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        let mut writer = repo_state.writer(&mut conn, request_context())?;
        if body.dry_run {
            writer.defer_type_checks();
        }
        let writing = slowlog::phase("write.bulk_create");
        let mut created = 0usize;
        let mut skipped = 0usize;
        let mut uuids: Vec<String> = Vec::with_capacity(body.metarecords.len());
        // A dry run answers every schema violation instead of the first.
        let mut violations: Vec<serde_json::Value> = Vec::new();
        for (record, supplied) in body.metarecords.into_iter().zip(supplied) {
            let mut touched: Vec<String> = record.fields.iter().map(|f| f.name.clone()).collect();
            let made = match supplied {
                Some(uuid) => {
                    if Rows::version(writer.store(), uuid)?.is_some() {
                        if body.skip_existing {
                            skipped += 1;
                            uuids.push(uuid.as_simple().to_string());
                            continue;
                        }
                        return Err(ApiError::conflict(format!(
                            "metarecord already exists: {uuid}"
                        )));
                    }
                    writer.create_metarecord_with_uuid(uuid, record.fields)?
                }
                None => writer.create_metarecord(record.fields)?,
            };
            complete_created(repo_state, &mut writer, made.uuid, &mut touched)?;
            if body.dry_run {
                violations.extend(schema_violations(
                    repo_state,
                    writer.store(),
                    made.uuid,
                    &touched,
                )?);
            } else {
                slowlog::timed("validate.schema", || {
                    validate_schema(repo_state, writer.store(), made.uuid, &touched)
                })?;
            }
            created += 1;
            uuids.push(made.uuid.as_simple().to_string());
        }
        drop(writing);
        if body.dry_run {
            writer.check_and_discard()?;
            return Ok(Json(json!({
                "created": created, "skipped": skipped, "uuids": uuids, "dry_run": true,
                "violations": violations
            })));
        }
        let effects = writer.effects();
        slowlog::timed("commit", || writer.commit())?;
        repo_state.settle(&conn, &effects)?;
        slowlog::note("created", created.to_string());
        Ok(Json(json!({ "created": created, "skipped": skipped, "uuids": uuids })))
    })
    .await
}

pub(super) async fn create_record_endpoint(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    payload: Result<Json<CreateBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let supplied = body.uuid.as_deref().map(parse_uuid).transpose()?;
    with_repo(&state, repo_uuid, move |repo_state| {
        repo_state.ensure_writable()?;
        for field in &body.fields {
            check_writable(&field.name, body.force)?;
        }
        let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        let mut touched: Vec<String> = body.fields.iter().map(|f| f.name.clone()).collect();
        if let Some(path) = &body.path {
            if supplied.is_some() {
                return Err(ApiError::bad_request(
                    "a metarecord created at a path gets its own uuid",
                ));
            }
            let rel = super::fs::path_in_repo(repo_state, path)?;
            let uuid = create_at_path(repo_state, &mut conn, &rel, body.parents, body.fields)?;
            return Ok(Json(metarecord_response(&*conn, uuid)?));
        }
        let mut writer = repo_state.writer(&mut conn, request_context())?;
        let created = match supplied {
            Some(uuid) => {
                if Rows::version(writer.store(), uuid)?.is_some() {
                    return Err(ApiError::conflict(format!("metarecord already exists: {uuid}")));
                }
                writer.create_metarecord_with_uuid(uuid, body.fields)?
            }
            None => writer.create_metarecord(body.fields)?,
        };
        complete_created(repo_state, &mut writer, created.uuid, &mut touched)?;
        validate_schema(repo_state, writer.store(), created.uuid, &touched)?;
        let effects = writer.effects();
        slowlog::timed("commit", || writer.commit())?;
        repo_state.settle(&conn, &effects)?;
        Ok(Json(metarecord_response(&conn, created.uuid)?))
    })
    .await
}

/// The metarecord of the filesystem path `rel` (doc "Recording a path"), with
/// the caller's `fields`. Refused when `rel` already has one (`409` naming it)
/// and, unless `parents`, when a parent directory has none (`409` listing them,
/// root first). Created parents carry no `mf_watch`: they inherit, so a watched
/// ancestor keeps covering them.
fn create_at_path(
    repo_state: &RepoState,
    conn: &mut crate::store::Handle,
    rel: &crate::relpath::RelPath,
    parents: bool,
    fields: Vec<Field>,
) -> Result<Uuid, ApiError> {
    if fields.iter().any(|f| f.name == "mfr_path") {
        return Err(ApiError::bad_request(
            "a metarecord created at a path takes its mfr_path from it",
        ));
    }
    let cache = repo_state.tree();
    if let Some(existing) = cache.resolve_rel(&**conn, "mfr_path", rel)? {
        return Err(ApiError::conflict(format!(
            "{} already has a metarecord: {}",
            rel.display(),
            hex(existing)
        ))
        .with_field("uuid", json!(hex(existing))));
    }
    let mut missing = Vec::new();
    let mut prefix = crate::relpath::RelPath::root();
    for comp in rel.parent().components() {
        prefix = prefix.child(comp.clone());
        if missing.is_empty() && cache.resolve_rel(&**conn, "mfr_path", &prefix)?.is_some() {
            continue;
        }
        missing.push(prefix.display());
    }
    if !missing.is_empty() && !parents {
        return Err(ApiError::conflict(format!(
            "no metarecord for the parent {} {} (`--parents` creates {})",
            if missing.len() == 1 { "directory" } else { "directories" },
            missing.join(", "),
            if missing.len() == 1 { "it" } else { "them" },
        ))
        .with_field("missing_parents", json!(missing)));
    }
    let mut touched: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
    let mut extra = fields;
    // Recorded, not followed, until the caller says otherwise.
    if !extra.iter().any(|f| f.name == "mf_watch") {
        extra.insert(0, Field::new("mf_watch", Value::Bool(false)));
    }
    let mut writer = repo_state.writer(conn, request_context())?;
    let uuid = crate::reconcile::create_record_for(
        &mut writer,
        &cache,
        &repo_state.config.root,
        rel,
        &extra,
        false,
    )?;
    complete_created(repo_state, &mut writer, uuid, &mut touched)?;
    validate_schema(repo_state, writer.store(), uuid, &touched)?;
    let effects = writer.effects();
    slowlog::timed("commit", || writer.commit())?;
    repo_state.settle(&**conn, &effects)?;
    Ok(uuid)
}

pub(super) async fn get_record_endpoint(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid)): Path<(String, String)>,
) -> Result<Json<MetaRecord>, ApiError> {
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    with_repo(&state, repo_uuid, move |repo_state| {
        let conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        Ok(Json(metarecord_response(&conn, uuid)?))
    })
    .await
}

pub(super) async fn delete_record_endpoint(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid)): Path<(String, String)>,
    Query(ev): Query<ExpectedVersion>,
) -> Result<StatusCode, ApiError> {
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    with_repo(&state, repo_uuid, move |repo_state| {
        repo_state.ensure_writable()?;
        let mut conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        if Rows::version(&*conn, uuid)?.is_none() {
            return Err(ApiError::not_found(format!("Metarecord not found: {uuid}")));
        }
        let mut writer = repo_state.writer(&mut conn, request_context())?;
        ensure_version(writer.store(), uuid, ev.expected_version)?;
        writer.delete_metarecord(uuid)?;
        let effects = writer.effects();
        slowlog::timed("commit", || writer.commit())?;
        repo_state.settle(&conn, &effects)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct SetFieldBody {
    name: String,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    values: Option<Vec<Value>>,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
pub(super) struct RecordFieldBody {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    values: Option<Vec<Value>>,
    #[serde(default)]
    force: bool,
}

/// `GET /repos/:repo/metarecords/:uuid/fields/:name` — the field's value(s).
pub(super) async fn get_record_field(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid, name)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    with_repo(&state, repo_uuid, move |repo_state| {
        let conn = slowlog::timed("wait:conn", || repo_state.conn.lock_recover());
        ensure_exists(&conn, uuid)?;
        let rows = Rows::rows_named(&*conn, uuid, &name)?;
        let values: Vec<&Value> = rows.iter().map(|r| &r.value).collect();
        Ok(Json(json!({ "name": name, "values": values })))
    })
    .await
}

/// `PUT /repos/:repo/metarecords/:uuid/fields/:name` — set: replaces all rows of
/// `name` (one `SetField` op). `value` (one row) or `values` (multi-map).
pub(super) async fn set_record_field(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid, name)): Path<(String, String, String)>,
    Query(ev): Query<ExpectedVersion>,
    payload: Result<Json<RecordFieldBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    let rows = resolved_values(body.value, body.values)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        check_writable(&name, body.force)?;
        ensure_exists(writer.store(), uuid)?;
        writer.set_field_multi(uuid, &name, rows)?;
        Ok(vec![name])
    })
    .await
    .map(Json)
}

#[derive(Deserialize, Default)]
pub(super) struct RemoveFieldBody {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    force: bool,
}

/// `DELETE /repos/:repo/metarecords/:uuid/fields/:name` — unset: removes every
/// row of `name` (one `DeleteField` op), leaving the field unknown. With a
/// `value`, removes that value alone (`404` when the field does not hold it).
///
/// The body is optional, but one that is there must be readable: a `value`
/// lost to a syntax error would turn "remove one value" into "unset".
pub(super) async fn unset_record_field(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid, name)): Path<(String, String, String)>,
    Query(ev): Query<ExpectedVersion>,
    body: axum::body::Bytes,
) -> Result<StatusCode, ApiError> {
    let body: RemoveFieldBody = if body.is_empty() {
        RemoveFieldBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("unreadable body: {e}")))?
    };
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        check_writable(&name, body.force)?;
        ensure_exists(writer.store(), uuid)?;
        match &body.value {
            Some(value) => writer.remove_value(uuid, &name, value)?,
            None => {
                writer.delete_fields_named(uuid, &name)?;
            }
        }
        Ok(vec![name])
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct ReplaceValueBody {
    value: Value,
    to: Value,
    #[serde(default)]
    force: bool,
}

/// `PATCH /repos/:repo/metarecords/:uuid/fields/:name` — replaces the value
/// `value` of the field by `to`, the other values staying: one write. `404`
/// when the field does not hold `value`; onto a value it already holds, the
/// two merge (doc "No duplicate rows").
pub(super) async fn replace_record_value(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid, name)): Path<(String, String, String)>,
    Query(ev): Query<ExpectedVersion>,
    payload: Result<Json<ReplaceValueBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        check_writable(&name, body.force)?;
        slowlog::note("field", name.as_str());
        ensure_exists(writer.store(), uuid)?;
        writer.replace_value(uuid, &name, &body.value, body.to)?;
        Ok(vec![name])
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub(super) struct RenameFieldBody {
    to: String,
    #[serde(default)]
    force: bool,
}

/// `POST /repos/:repo/metarecords/:uuid/fields/:name/rename` — renames the
/// field on this metarecord: every value moves to `to`. `404` when it has no
/// such field, `400` when it already holds `to`.
pub(super) async fn rename_record_field(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid, name)): Path<(String, String, String)>,
    Query(ev): Query<ExpectedVersion>,
    payload: Result<Json<RenameFieldBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        check_writable(&name, body.force)?;
        check_writable(&body.to, body.force)?;
        ensure_exists(writer.store(), uuid)?;
        writer.rename_record_field(uuid, &name, &body.to)?;
        Ok(vec![name, body.to])
    })
    .await
    .map(Json)
}

/// `POST /repos/:repo/metarecords/:uuid/refresh` — re-read the record's file
/// now, as the watcher would, and answer the record (doc "Refreshing a
/// record"). `400` when the record has no path or nothing is on disk there.
pub(super) async fn refresh_record(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid)): Path<(String, String)>,
    Query(ev): Query<ExpectedVersion>,
) -> Result<Json<MetaRecord>, ApiError> {
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    let repo_state = state.repo(repo_uuid)?;
    let root = repo_state.config.root.clone();
    let cache = repo_state.tree();
    let record =
        write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
            ensure_exists(writer.store(), uuid)?;
            let Some(rel) = cache.rel_path_of(writer.store(), uuid)? else {
                return Err(ApiError::bad_request(format!("metarecord {uuid} has no path")));
            };
            let abs = rel.to_abs(&root);
            if !metafolder_core::fsentry::path_present(&abs) {
                return Err(ApiError::bad_request(format!("nothing on disk at {}", rel.display())));
            }
            crate::executor::refresh_from_disk(writer, &root, uuid, &abs)?;
            Ok(Vec::new())
        })
        .await?;
    // Once committed. The worker leaves it alone unless it is a marked file
    // (doc "Content hashes kept fresh"); an unchanged one costs it a read.
    repo_state.hash_queue.push([uuid]);
    Ok(Json(record))
}

#[derive(Deserialize)]
pub(super) struct SetRecordBody {
    fields: Vec<Field>,
    #[serde(default)]
    force: bool,
}

/// `PUT /repos/:repo/metarecords/:uuid` — whole-record set: replaces the entire
/// field set, keeping the UUID, as one `SetRecord` op (doc "Metarecord endpoints"). Literal
/// overwrite; reserved field names still need `force` to be written.
pub(super) async fn put_metarecord(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid)): Path<(String, String)>,
    Query(ev): Query<ExpectedVersion>,
    payload: Result<Json<SetRecordBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        for field in &body.fields {
            check_writable(&field.name, body.force)?;
        }
        ensure_exists(writer.store(), uuid)?;
        let touched: Vec<String> = body.fields.iter().map(|f| f.name.clone()).collect();
        writer.set_record(uuid, body.fields)?;
        Ok(touched)
    })
    .await
    .map(Json)
}

pub(super) async fn append_field(
    State(state): State<Arc<AppState>>,
    Path((repo, uuid)): Path<(String, String)>,
    Query(ev): Query<ExpectedVersion>,
    payload: Result<Json<SetFieldBody>, JsonRejection>,
) -> Result<Json<MetaRecord>, ApiError> {
    let Json(body) = payload?;
    let repo_uuid = parse_uuid(&repo)?;
    let uuid = parse_uuid(&uuid)?;
    let value = single_value(body.value, body.values)?;
    write_record_checked(&state, repo_uuid, uuid, ev.expected_version, move |writer| {
        check_writable(&body.name, body.force)?;
        slowlog::note("field", body.name.as_str());
        ensure_exists(writer.store(), uuid)?;
        writer.append_field(uuid, &body.name, value)?;
        Ok(vec![body.name])
    })
    .await
    .map(Json)
}
