//! Reconcile (doc "Reconcile"): synchronises the database with the
//! filesystem on demand. The fingerprint phase recovers moved files; new
//! files get metarecords; orphaned metarecords keep their stale path (reconcile
//! never writes Nothing).

use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use uuid::Uuid;

use metafolder_core::metarecord::{Field, TreeName, Value};
use metafolder_core::sync::MutexExt;

use crate::eligibility::WatchRules;
use crate::error::ApiError;
use crate::executor::ensure_parent_metarecords;
use crate::fingerprint;
use crate::forest::Forest;
use crate::fs_meta;
use crate::log::{OpType, Writer};
use crate::relpath::{file_name_bytes, RelPath};
use crate::similarity::{similarity_score, FileSig};
use crate::state::RepoState;
use crate::store::Rows;

#[derive(Debug, Serialize)]
pub struct CandidateMatch {
    pub path: String,
    /// `"partial_hash"` (strong), `"size"` (weak), or `"similarity"`.
    pub fingerprint: &'static str,
    /// Similarity score in [0, 1] for `"similarity"` matches (doc "File similarity");
    /// absent for fingerprint matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    #[serde(with = "metafolder_core::metarecord::hex_uuid")]
    pub metarecord_uuid: Uuid,
    pub stale_path: String,
    pub matches: Vec<CandidateMatch>,
}

#[derive(Debug, Default, Serialize)]
pub struct ReconcileResult {
    pub created: usize,
    pub moved: usize,
    pub candidates: Vec<Candidate>,
}

/// Full reconcile without the similarity, MIME, metadata or refresh phases
/// (v1 behaviour).
pub fn reconcile(repo: &RepoState) -> Result<ReconcileResult, ApiError> {
    reconcile_full(repo, None, false, false, false)
}

/// Progress is reported every this many items inside the heavy reconcile loops,
/// to bound the cost of progress updates on large repositories.
const PROGRESS_STEP: usize = 128;

/// The task-progress plumbing every reported worker shares (doc "Tasks"
/// "Progress"). Re-exported here because reconcile was its first user; the
/// duplicate scan reports the same way.
pub use crate::tasks::{CancelProbe, ProgressFn, Reporter};

/// A reconcile that never cancels (used by the synchronous, non-task wrappers).
fn never() -> impl Fn() -> bool {
    || false
}

/// The error a reconcile returns when it observes a cancellation request and
/// unwinds. The route maps the task to `cancelled` from the registry flag, so
/// this message is not surfaced to a client for the (async) reconcile.
fn cancelled() -> ApiError {
    ApiError::conflict("reconcile cancelled")
}

/// Full reconcile: walk the repository root and synchronise the database.
/// Everything runs in a single transaction (one write). When `threshold`
/// is `Some`, the v2 similarity phase runs after fingerprinting, appending
/// score-based candidates for still-unmatched orphans and new files
/// (doc "File similarity"). When `compute_mime` is set, files
/// without an `mfr_mime` get one from content analysis (doc "File metadata fields"). When
/// `compute_metadata` is set, files without an
/// `mfr_meta_extracted` marker get their embedded metadata extracted into
/// `mfr_meta_*` fields (doc "Embedded metadata"). When
/// `refresh` is set, files and directories still at their recorded path get
/// their stat-derived `mfr_*` fields refreshed (catching in-place edits made
/// while the watcher was not running), the same way single-metarecord reconcile
/// does.
pub fn reconcile_full(
    repo: &RepoState,
    threshold: Option<f64>,
    compute_mime: bool,
    compute_metadata: bool,
    refresh: bool,
) -> Result<ReconcileResult, ApiError> {
    reconcile_full_reported(
        repo,
        threshold,
        compute_mime,
        compute_metadata,
        refresh,
        &Reporter::new(&|_, _, _| {}, &never()),
    )
}

/// Like [`reconcile_full`], reporting phase progress through `progress`
/// (`phase`, `done`, `total`) so the caller can surface it on a task
/// (doc "Tasks"). Counts are reported at phase boundaries and, for the heavy
/// loops, throttled to every [`PROGRESS_STEP`] items.
pub fn reconcile_full_reported(
    repo: &RepoState,
    threshold: Option<f64>,
    compute_mime: bool,
    compute_metadata: bool,
    refresh: bool,
    reporter: &Reporter,
) -> Result<ReconcileResult, ApiError> {
    let mut conn = metafolder_core::slowlog::timed("wait:conn", || repo.conn.lock_recover());
    let cache = repo.tree();
    let root = repo.config.root.clone();
    let mut writer = repo.writer(&mut conn, crate::log::current_context().named("reconcile"))?;
    let mut result = ReconcileResult::default();

    // Step 2 — pure walk: collect eligible paths (no stat), BFS by depth.
    let internal_dir = repo.untracked();
    // The rule index (doc "The watch rule index"): the walk's
    // eligibility questions read nothing from the store.
    let rules = repo.watch_rules(writer.store())?;
    // Declared mount points with nothing mounted on them: their subtrees are
    // frozen — not walked, not orphaned, not offered as candidates
    // (doc "Offline subtrees").
    let offline = crate::mount::offline(writer.store(), &cache, &root)?;
    let paths = walk(&root, &internal_dir, &RelPath::root(), &rules, &offline, reporter)?;

    // Stat phase: the total is now known, so this (the heavy syscall pass) is a
    // determinate phase (doc "Task status and progress").
    let fs_paths = stat_paths(&root, &paths, reporter);
    if reporter.is_cancelled() {
        return Err(cancelled());
    }

    // New files: paths with no metarecord at that tree position. The regular
    // files (existing or new) are kept for the optional MIME pass below;
    // `fs_paths` is kept whole for the optional refresh pass. Now the total is
    // known, so this indexing pass reports a determinate "index" phase.
    let index_total = fs_paths.len() as u64;
    reporter.progress("index", Some(0), Some(index_total));
    let mut new_files: Vec<(RelPath, Metadata)> = Vec::new();
    // Indices into `fs_paths` of the regular files.
    let mut disk_files: Vec<usize> = Vec::new();
    // Each path's metarecord as this pass finds it: resolved once here and
    // reused by every later pass, rather than resolved again by each of them
    // (≈ 22 keys a file). A path that had none is resolved again later: the
    // create and move passes put one there.
    let mut placed: Vec<Option<Uuid>> = Vec::with_capacity(fs_paths.len());
    for (i, (rel, meta)) in fs_paths.iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("index", Some(i as u64), Some(index_total));
            if reporter.is_cancelled() {
                return Err(cancelled());
            }
        }
        if meta.is_file() {
            disk_files.push(i);
        }
        let uuid = metafolder_core::slowlog::timed("resolve", || {
            cache.resolve_rel(writer.store(), "mfr_path", rel)
        })?;
        if uuid.is_none() {
            new_files.push((rel.clone(), meta.clone()));
        }
        placed.push(uuid);
    }
    // The metarecords the walk has just found on disk: present by construction.
    let found: HashSet<Uuid> = placed.iter().flatten().copied().collect();
    // The metarecord at `fs_paths[i]`: as the index pass found it, or, for a
    // path that had none then, where the create and move passes put one.
    macro_rules! placed_at {
        ($i:expr) => {
            match placed[$i] {
                Some(uuid) => Some(uuid),
                None => metafolder_core::slowlog::timed("resolve", || {
                    cache.resolve_rel(writer.store(), "mfr_path", &fs_paths[$i].0)
                })?,
            }
        };
    }

    // Step 1 — orphaned metarecords: tree position no longer present on disk.
    // (Checked against the disk directly, so that files that merely became
    // ineligible are not mistaken for orphans.) Determinate "scan" phase.
    let tracked = metafolder_core::slowlog::timed("placed", || writer.store().placed("mfr_path"))?;
    let scan_total = tracked.len() as u64;
    reporter.progress("scan", Some(0), Some(scan_total));
    let mut orphans: Vec<(Uuid, String)> = Vec::new();
    for (i, uuid) in tracked.into_iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("scan", Some(i as u64), Some(scan_total));
            if reporter.is_cancelled() {
                return Err(cancelled());
            }
        }
        if found.contains(&uuid) {
            continue; // Found on disk by the walk: not an orphan.
        }
        // The exact bytes: the displayed path of a name that is not UTF-8
        // names no file, and the file would read as gone (doc "Tree names").
        let rel =
            metafolder_core::slowlog::timed("path_of", || cache.rel_path_of(writer.store(), uuid))?;
        let Some(rel) = rel else {
            continue;
        };
        if rel.is_root() {
            continue; // The root entry.
        }
        let path = rel.display();
        if offline.contains(&path) {
            continue; // Unavailable, not absent: its existence is unknown.
        }
        // `path_present`, never `exists()`: the latter follows the link, so a
        // *broken* symlink — a file the walk tracks like any other, since it
        // stats with `symlink_metadata` too — read as gone and was handed to
        // the fingerprint phase as an orphan to re-attach elsewhere. Same rule
        // as `orphans::is_definitely_gone` ("a broken symlink still counts").
        if !metafolder_core::fsentry::path_present(&rel.to_abs(&root)) {
            orphans.push((uuid, path));
        }
    }

    // Step 2 — identity phase: an orphan follows the new path holding its
    // identity, as the watcher pairs a move's two halves.
    result.moved +=
        follow_identities(&mut writer, &cache, &root, &mut orphans, &mut new_files, reporter)?;

    // Step 3 — fingerprint phase. Hashes of disk files are computed lazily
    // and memoised across orphans. Per-orphan match lists are kept so the
    // similarity phase can extend them.
    let mut partial_cache: HashMap<RelPath, String> = HashMap::new();
    let mut full_cache: HashMap<RelPath, String> = HashMap::new();
    let mut claimed: HashSet<RelPath> = HashSet::new();

    struct OrphanState {
        uuid: Uuid,
        stale_path: String,
        is_dir: bool,
        size: Option<i64>,
        matches: Vec<CandidateMatch>,
        /// The exact paths of `matches`, which display them.
        matched: Vec<RelPath>,
        moved: bool,
    }
    let mut states: Vec<OrphanState> = Vec::with_capacity(orphans.len());
    let orphan_total = orphans.len() as u64;
    reporter.progress("fingerprint", Some(0), Some(orphan_total));

    for (i, (orphan, stale_path)) in orphans.into_iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("fingerprint", Some(i as u64), Some(orphan_total));
            if reporter.is_cancelled() {
                return Err(cancelled());
            }
        }
        let is_dir = string_field(&writer, orphan, "mfr_type")?.as_deref() == Some("dir");
        let size = int_field(&writer, orphan, "mfr_size")?;
        let mut state = OrphanState {
            uuid: orphan,
            stale_path,
            is_dir,
            size,
            matches: Vec::new(),
            matched: Vec::new(),
            moved: false,
        };

        // Directories have no fingerprint (matched only by path); orphans with
        // no stored size have no fingerprint either. Both can still be matched
        // by the similarity phase below.
        let size = match size {
            Some(size) if !is_dir => size,
            _ => {
                states.push(state);
                continue;
            }
        };
        let stored_partial = string_field(&writer, orphan, "mfr_partial_hash")?;
        let stored_full = string_field(&writer, orphan, "mfr_full_hash")?;

        let mut definitive: Option<RelPath> = None;
        for (rel, meta) in &new_files {
            if claimed.contains(rel) || !meta.is_file() || meta.len() as i64 != size {
                continue;
            }
            let abs = rel.to_abs(&root);
            match &stored_partial {
                None => {
                    state.matches.push(CandidateMatch {
                        path: rel.display(),
                        fingerprint: "size",
                        score: None,
                    });
                    state.matched.push(rel.clone());
                }
                Some(stored_partial) => {
                    let partial = match partial_cache.get(rel) {
                        Some(p) => p.clone(),
                        None => {
                            let p = fingerprint::partial_hash(&abs)?;
                            partial_cache.insert(rel.clone(), p.clone());
                            p
                        }
                    };
                    if partial != *stored_partial {
                        continue;
                    }
                    match &stored_full {
                        None => {
                            state.matches.push(CandidateMatch {
                                path: rel.display(),
                                fingerprint: "partial_hash",
                                score: None,
                            });
                            state.matched.push(rel.clone());
                        }
                        Some(stored_full) => {
                            let full = match full_cache.get(rel) {
                                Some(f) => f.clone(),
                                None => {
                                    let f = fingerprint::full_hash(&abs)?;
                                    full_cache.insert(rel.clone(), f.clone());
                                    f
                                }
                            };
                            if full == *stored_full {
                                definitive = Some(rel.clone());
                                break;
                            }
                        }
                    }
                }
            }
        }

        if let Some(rel) = definitive {
            claimed.insert(rel.clone());
            apply_move(&mut writer, &cache, &root, orphan, &rel)?;
            state.moved = true;
            result.moved += 1;
        } else {
            // Fingerprint candidate files wait for confirmation: not auto-created.
            claimed.extend(state.matched.iter().cloned());
        }
        states.push(state);
    }

    // Step 4 — similarity phase: for each still-unmatched orphan and each
    // still-unmatched new path of the same kind, append score-based candidates.
    if let Some(threshold) = threshold {
        reporter.progress("similarity", None, None);
        if reporter.is_cancelled() {
            return Err(cancelled());
        }
        for state in states.iter_mut().filter(|s| !s.moved) {
            let orphan_sig = FileSig::from_path(&state.stale_path, state.size);
            for (rel, meta) in &new_files {
                if claimed.contains(rel) || meta.is_dir() != state.is_dir {
                    continue;
                }
                let new_size = meta.is_file().then_some(meta.len() as i64);
                let score =
                    similarity_score(&orphan_sig, &FileSig::from_path(&rel.display(), new_size));
                if score >= threshold {
                    state.matches.push(CandidateMatch {
                        path: rel.display(),
                        fingerprint: "similarity",
                        score: Some(score),
                    });
                    claimed.insert(rel.clone()); // Candidate: not auto-created.
                }
            }
        }
    }

    for state in states {
        if !state.moved && !state.matches.is_empty() {
            result.candidates.push(Candidate {
                metarecord_uuid: state.uuid,
                stale_path: state.stale_path,
                matches: state.matches,
            });
        }
    }

    // Step 5 — create metarecords for the remaining new files, parents first.
    new_files.sort_by_key(|(rel, _)| rel.depth());
    let create_total = new_files.len() as u64;
    reporter.progress("create", Some(0), Some(create_total));
    for (i, (rel, _)) in new_files.iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("create", Some(i as u64), Some(create_total));
            if reporter.is_cancelled() {
                return Err(cancelled());
            }
        }
        if claimed.contains(rel) {
            continue;
        }
        if metafolder_core::slowlog::timed("resolve", || {
            cache.resolve_rel(writer.store(), "mfr_path", rel)
        })?
        .is_some()
        {
            continue; // Already created as a parent of an earlier path.
        }
        create_record_for(&mut writer, &cache, &root, rel, &[], compute_mime)?;
        result.created += 1;
    }

    // Step 5b — refresh phase (option): every file/directory still at its
    // recorded path gets its stat-derived `mfr_*` fields refreshed, catching
    // in-place edits made while the watcher was not running. Records just
    // created or moved above already hold current stat fields, so
    // `refresh_stat_fields` (which writes only changed fields) is a no-op for
    // them. Same behaviour as single-metarecord reconcile.
    if refresh {
        let refresh_total = fs_paths.len() as u64;
        reporter.progress("refresh", Some(0), Some(refresh_total));
        for (i, (rel, _)) in fs_paths.iter().enumerate() {
            if i % PROGRESS_STEP == 0 {
                reporter.progress("refresh", Some(i as u64), Some(refresh_total));
                if reporter.is_cancelled() {
                    return Err(cancelled());
                }
            }
            if let Some(uuid) = placed_at!(i) {
                metafolder_core::slowlog::timed("refresh", || {
                    refresh_stat_fields(&mut writer, &root, uuid, rel)
                })?;
            }
        }
    }

    // Step 6 — MIME phase (doc "File metadata fields"): every eligible file on disk now has
    // a record; fill in mfr_mime where it is still absent.
    if compute_mime {
        let mime_total = disk_files.len() as u64;
        reporter.progress("mime", Some(0), Some(mime_total));
        for (i, &k) in disk_files.iter().enumerate() {
            if i % PROGRESS_STEP == 0 {
                reporter.progress("mime", Some(i as u64), Some(mime_total));
                if reporter.is_cancelled() {
                    return Err(cancelled());
                }
            }
            let rel = &fs_paths[k].0;
            if let Some(uuid) = placed_at!(k) {
                metafolder_core::slowlog::timed("mime", || {
                    maybe_compute_mime(&mut writer, &root, uuid, rel)
                })?;
            }
        }
    }

    // Step 7 — metadata phase (doc "When metadata is extracted"): extract embedded `mfr_meta_*`
    // fields for files not yet marked `mfr_meta_extracted`.
    if compute_metadata {
        let map = repo.metadata_map.lock_recover().clone();
        let meta_total = disk_files.len() as u64;
        reporter.progress("metadata", Some(0), Some(meta_total));
        for (i, &k) in disk_files.iter().enumerate() {
            if i % PROGRESS_STEP == 0 {
                reporter.progress("metadata", Some(i as u64), Some(meta_total));
                if reporter.is_cancelled() {
                    return Err(cancelled());
                }
            }
            let rel = &fs_paths[k].0;
            if let Some(uuid) = placed_at!(k) {
                metafolder_core::slowlog::timed("metadata", || {
                    maybe_extract_metadata(&mut writer, &root, uuid, rel, &map)
                })?;
            }
        }
    }

    metafolder_core::slowlog::timed("commit", || writer.commit())?;
    // Once committed: the worker reads the stat this reconcile wrote (doc
    // "Content hashes kept fresh").
    repo.hash_queue.push(crate::hashing::needing_hash(&*conn, &cache, None)?);
    Ok(result)
}

/// Single-metarecord reconcile: same semantics scoped to the subtree rooted at
/// the given metarecord, without the fingerprint phase. When `refresh` is set,
/// existing metarecords still at their recorded path get their `mfr_*` stat
/// fields refreshed (same option as full reconcile).
pub fn reconcile_metarecord(
    repo: &RepoState,
    uuid: Uuid,
    compute_mime: bool,
    compute_metadata: bool,
    refresh: bool,
) -> Result<ReconcileResult, ApiError> {
    reconcile_metarecord_reported(
        repo,
        uuid,
        compute_mime,
        compute_metadata,
        refresh,
        &Reporter::new(&|_, _, _| {}, &never()),
    )
}

/// Like [`reconcile_metarecord`], reporting phase progress for a task
/// (doc "Tasks"). Phases: `walk` (subtree), `create` (create/refresh over the
/// subtree), `mime`, `metadata`.
pub fn reconcile_metarecord_reported(
    repo: &RepoState,
    uuid: Uuid,
    compute_mime: bool,
    compute_metadata: bool,
    refresh: bool,
    reporter: &Reporter,
) -> Result<ReconcileResult, ApiError> {
    let mut conn = metafolder_core::slowlog::timed("wait:conn", || repo.conn.lock_recover());
    let cache = repo.tree();
    let root = repo.config.root.clone();

    if Rows::version(&*conn, uuid)?.is_none() {
        return Err(ApiError::not_found(format!("Metarecord not found: {uuid}")));
    }
    let Some(base_rel) = cache.rel_path_of(&conn, uuid)? else {
        return Err(ApiError::bad_request(format!(
            "entry {uuid} has no valid mfr_path (Nothing or unknown)"
        )));
    };
    let base = base_rel.display();

    let offline = crate::mount::offline(&conn, &cache, &root)?;
    if offline.contains(&base) {
        // Aimed at (or into) a volume that is not plugged in. Doing nothing
        // silently would look like "reconcile found no change"; say so instead
        // — this is exactly the operation the user runs once the drive is back
        // (doc "Offline subtrees").
        return Err(ApiError::bad_request(format!(
            "{base} is on a volume that is not mounted: nothing to reconcile until it is back"
        )));
    }

    let mut writer = repo.writer(&mut conn, crate::log::current_context().named("reconcile"))?;
    let mut result = ReconcileResult::default();

    // Pure walk of the subtree (BFS, no stat) then the determinate stat phase,
    // same shape as the whole-repository reconcile (doc "Tasks").
    // The rule index (doc "The watch rule index"): the walk's
    // eligibility questions read nothing from the store.
    let rules = repo.watch_rules(writer.store())?;
    let mut paths: Vec<RelPath> = Vec::new();
    let abs_base = base_rel.to_abs(&root);
    // `path_present`: a broken symlink is on disk and has fields to refresh,
    // even though `exists()` follows it to nothing (see the orphan scan above).
    if metafolder_core::fsentry::path_present(&abs_base) {
        paths.push(base_rel.clone()); // The subtree root itself.
        paths.extend(walk(&root, &repo.untracked(), &base_rel, &rules, &offline, reporter)?);
    }
    let mut fs_paths = stat_paths(&root, &paths, reporter);
    if reporter.is_cancelled() {
        return Err(cancelled());
    }

    fs_paths.sort_by_key(|(rel, _)| rel.depth());
    let create_total = fs_paths.len() as u64;
    reporter.progress("create", Some(0), Some(create_total));
    for (i, (rel, _)) in fs_paths.iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("create", Some(i as u64), Some(create_total));
            if reporter.is_cancelled() {
                return Err(cancelled());
            }
        }
        // The subtree root itself was made eligible by the caller setting
        // mf_watch directly; descendants were eligibility-checked by walk().
        match metafolder_core::slowlog::timed("resolve", || {
            cache.resolve_rel(writer.store(), "mfr_path", rel)
        })? {
            Some(existing) => {
                if refresh {
                    refresh_stat_fields(&mut writer, &root, existing, rel)?;
                }
            }
            None => {
                create_record_for(&mut writer, &cache, &root, rel, &[], compute_mime)?;
                result.created += 1;
            }
        }
    }

    if compute_mime {
        let mime_total = fs_paths.len() as u64;
        reporter.progress("mime", Some(0), Some(mime_total));
        for (i, (rel, meta)) in fs_paths.iter().enumerate() {
            if i % PROGRESS_STEP == 0 {
                reporter.progress("mime", Some(i as u64), Some(mime_total));
                if reporter.is_cancelled() {
                    return Err(cancelled());
                }
            }
            if !meta.is_file() {
                continue;
            }
            if let Some(uuid) = metafolder_core::slowlog::timed("resolve", || {
                cache.resolve_rel(writer.store(), "mfr_path", rel)
            })? {
                maybe_compute_mime(&mut writer, &root, uuid, rel)?;
            }
        }
    }

    if compute_metadata {
        let map = repo.metadata_map.lock_recover().clone();
        let meta_total = fs_paths.len() as u64;
        reporter.progress("metadata", Some(0), Some(meta_total));
        for (i, (rel, meta)) in fs_paths.iter().enumerate() {
            if i % PROGRESS_STEP == 0 {
                reporter.progress("metadata", Some(i as u64), Some(meta_total));
                if reporter.is_cancelled() {
                    return Err(cancelled());
                }
            }
            if !meta.is_file() {
                continue;
            }
            if let Some(uuid) = metafolder_core::slowlog::timed("resolve", || {
                cache.resolve_rel(writer.store(), "mfr_path", rel)
            })? {
                maybe_extract_metadata(&mut writer, &root, uuid, rel, &map)?;
            }
        }
    }

    metafolder_core::slowlog::timed("commit", || writer.commit())?;
    // Once committed: the worker reads the stat this reconcile wrote (doc
    // "Content hashes kept fresh").
    repo.hash_queue.push(crate::hashing::needing_hash(&*conn, &cache, Some(uuid))?);
    Ok(result)
}

// ── Shared helpers (also used by the track endpoint) ──────────────────────────

/// Recursively walks `prefix` (repo-root-relative), collecting eligible
/// paths. Ineligible directories are pruned (cascading skip); the
/// repository's `.metafolder/internal/` directory is always skipped,
/// matched by absolute path (the metafolder may live anywhere).
/// Pure filesystem traversal (doc "Task status and progress"): collects every
/// eligible repo-root-relative path under `base` *without* stat'ing it, BFS by
/// depth so progress can be reported per level (the current depth and how far
/// through the level we are). Stat'ing the paths happens afterwards in
/// [`stat_paths`], once the total is known — so the heavy syscall pass gets an
/// exact progress bar. Returns the collected paths (files and directories);
/// `base` itself is not included.
#[allow(clippy::too_many_arguments)]
fn walk(
    root: &Path,
    internal_dir: &crate::untracked::Untracked,
    base: &RelPath,
    rules: &WatchRules,
    offline: &crate::mount::OfflineMounts,
    reporter: &Reporter,
) -> Result<Vec<RelPath>> {
    let mut paths: Vec<RelPath> = Vec::new();
    // The two lists the traversal alternates between: the directories at the
    // current depth, and those discovered for the next.
    let mut frontier: Vec<RelPath> = vec![base.clone()];
    let mut depth: u64 = 0;
    // Files seen across the *whole* walk so far. Reported in the phase label so
    // the displayed count actually advances: the per-depth `done/total`
    // (directories at this depth) is too coarse — a level usually holds fewer
    // than `PROGRESS_STEP` directories, so `done` never leaves 0.
    let mut files: u64 = 0;
    while !frontier.is_empty() {
        let dirs_at_depth = frontier.len() as u64;
        let label =
            |files: u64| format!("walk (depth {depth}, {dirs_at_depth} dirs, {files} files)");
        let mut next: Vec<RelPath> = Vec::new();
        for (i, dir) in frontier.iter().enumerate() {
            if (i as u64).is_multiple_of(PROGRESS_STEP as u64) {
                reporter.progress(&label(files), Some(i as u64), Some(dirs_at_depth));
                if reporter.is_cancelled() {
                    anyhow::bail!("reconcile cancelled");
                }
            }
            let abs = dir.to_abs(root);
            let entries = match std::fs::read_dir(&abs) {
                Ok(entries) => entries,
                Err(_) => continue, // Not a directory or unreadable.
            };
            for entry in readable_entries(&abs, entries, "reconcile") {
                // A POSIX name is a byte string, and the daemon tracks such a
                // file like any other (doc "Tree names").
                let name = TreeName::from_bytes(file_name_bytes(&entry.file_name()));
                if internal_dir.is(&entry.path()) {
                    continue;
                }
                let rel = dir.child(name);
                if !rules.is_eligible(&rel)? {
                    continue;
                }
                // `file_type` is free here (from the dir entry, no stat); a
                // folder a volume is mounted in is walked into, on Windows
                // where std calls it a link (doc "Mount point detection").
                let is_dir = entry
                    .file_type()
                    .is_ok_and(|t| metafolder_core::fsentry::is_dir_entry(&entry.path(), t));
                paths.push(rel.clone());
                if is_dir {
                    // An offline mount point is itself an ordinary directory
                    // (it exists, its own metadata is real); what is behind it
                    // is not there to be walked.
                    if offline.contains(&rel.display()) {
                        continue;
                    }
                    next.push(rel);
                } else {
                    files += 1;
                    // Keep the count moving and cancellation responsive even
                    // inside a single huge directory (the per-dir checkpoint
                    // above would not fire until the next directory).
                    if files.is_multiple_of(PROGRESS_STEP as u64) {
                        reporter.progress(&label(files), Some(i as u64), Some(dirs_at_depth));
                        if reporter.is_cancelled() {
                            anyhow::bail!("reconcile cancelled");
                        }
                    }
                }
            }
        }
        // End-of-level tick: the cumulative file count now includes this whole
        // depth, so the reported number reaches the true total for small trees.
        reporter.progress(&label(files), Some(dirs_at_depth), Some(dirs_at_depth));
        frontier = next;
        depth += 1;
    }
    Ok(paths)
}

/// The entries of `dir` that could be read. A listing that fails part-way
/// (EIO, ESTALE on a network mount) loses that entry, reported under `scope`,
/// and the walk carries on — as it does past a directory it cannot open. Shared
/// by [`walk`], the watcher's placement (`watcher::inotify`) and the executor's
/// scan of a directory that arrived whole, so they cannot disagree on what a
/// directory holds. Skipping is safe here: whether a
/// tracked file is gone is asked of the disk directly, never inferred from
/// the walk not having met it.
pub(crate) fn readable_entries<T>(
    dir: &Path,
    entries: impl Iterator<Item = std::io::Result<T>>,
    scope: &'static str,
) -> impl Iterator<Item = T> {
    let dir = dir.to_path_buf();
    entries.filter_map(move |entry| match entry {
        Ok(entry) => Some(entry),
        Err(err) => {
            crate::diagnostics::warn(
                scope,
                format!("skipped an entry of {} that could not be read: {err}", dir.display()),
            );
            None
        }
    })
}

/// Stats each path from the pure [`walk`], building the `(path, Metadata)` list
/// the rest of reconcile consumes. The total is known, so this — the heavy
/// syscall pass — reports a determinate "stat" phase. Paths that vanished
/// between the walk and the stat are skipped.
fn stat_paths(root: &Path, paths: &[RelPath], reporter: &Reporter) -> Vec<(RelPath, Metadata)> {
    let total = paths.len() as u64;
    reporter.progress("stat", Some(0), Some(total));
    let mut out: Vec<(RelPath, Metadata)> = Vec::with_capacity(paths.len());
    for (i, rel) in paths.iter().enumerate() {
        if i % PROGRESS_STEP == 0 {
            reporter.progress("stat", Some(i as u64), Some(total));
        }
        let abs = rel.to_abs(root);
        // symlink_metadata matches the former DirEntry::metadata (no symlink follow).
        if let Ok(meta) = std::fs::symlink_metadata(&abs) {
            out.push((rel.clone(), meta));
        }
    }
    out
}

/// Creates the metarecord for a new filesystem path (parents included), with
/// `extra_fields` on it alone: a created parent gets its stat fields only. When `compute_mime` is set, a detectable file gets its `mfr_mime` as part of
/// the create operation (folded in, so no separate field write / version bump);
/// directories and undetectable files get none (doc "File metadata fields").
pub(crate) fn create_record_for(
    writer: &mut Writer,
    cache: &Forest,
    root: &Path,
    rel: &RelPath,
    extra_fields: &[Field],
    compute_mime: bool,
) -> Result<Uuid> {
    let parent = ensure_parent_metarecords(writer, cache, root, rel)?;
    let name = rel.name().cloned().unwrap_or_default();
    let abs = rel.to_abs(root);
    let mut fields =
        vec![Field::new("mfr_path", Value::TreeRef { parent: Some(parent), name: name.clone() })];
    fields.extend(fs_meta::stat_fields_in(root, &abs)?);
    if compute_mime {
        fields.extend(mime_fields(&abs));
    }
    fields.extend(extra_fields.iter().cloned());
    let created = writer.create_metarecord(fields)?;
    Ok(created.uuid)
}

/// Re-points each orphan of `orphans` (with its stale path) that holds an
/// identity (`mfr_inode`) at the new path of `new_files` holding the same
/// entry — the same identity, confirmed by the birth time or the stat a move
/// keeps, since a number freed by a removal is handed out again
/// ([`fs_meta::EntryMark::is_same_entry`]). Folders first, by depth: a moved
/// folder takes its content along, which then is no orphan any more and its
/// new paths no new files — both lists lose them. Returns the moves made.
/// Costs nothing when no orphan has an identity; otherwise one stat per new
/// path (doc "Moves and candidates").
fn follow_identities(
    writer: &mut Writer,
    cache: &Forest,
    root: &Path,
    orphans: &mut Vec<(Uuid, String)>,
    new_files: &mut Vec<(RelPath, Metadata)>,
    reporter: &Reporter,
) -> Result<usize, ApiError> {
    let mut marked: Vec<(usize, Uuid, fs_meta::EntryMark)> = Vec::new();
    for (uuid, stale) in orphans.iter() {
        let Some(record) = Rows::metarecord(writer.store(), *uuid)? else { continue };
        let mark = fs_meta::EntryMark::of(|name| record.get(name));
        if mark.identity.is_some() {
            marked.push((stale.matches('/').count(), *uuid, mark));
        }
    }
    if marked.is_empty() {
        return Ok(0);
    }
    reporter.progress("identity", None, None);
    let mut arrivals: HashMap<String, Vec<(RelPath, fs_meta::EntryMark)>> = HashMap::new();
    for (rel, _) in new_files.iter() {
        let Ok(stat) = fs_meta::stat_fields_in(root, &rel.to_abs(root)) else { continue };
        let mark = fs_meta::EntryMark::of_fields(&stat);
        if let Some(identity) = mark.identity.clone() {
            arrivals.entry(identity).or_default().push((rel.clone(), mark));
        }
    }
    let present = |writer: &Writer, uuid: Uuid| -> Result<bool, ApiError> {
        Ok(cache
            .rel_path_of(writer.store(), uuid)?
            .is_some_and(|rel| metafolder_core::fsentry::path_present(&rel.to_abs(root))))
    };
    marked.sort_by_key(|(depth, _, _)| *depth);
    let mut moved = 0;
    for (_, uuid, mark) in marked {
        if reporter.is_cancelled() {
            return Err(cancelled());
        }
        let Some(candidates) = mark.identity.as_ref().and_then(|id| arrivals.get_mut(id)) else {
            continue;
        };
        let Some(k) = candidates.iter().position(|(_, other)| mark.is_same_entry(other)) else {
            continue;
        };
        // A folder moved before carried it to where it is.
        if present(writer, uuid)? {
            continue;
        }
        let (rel, _) = candidates.swap_remove(k);
        apply_move(writer, cache, root, uuid, &rel)?;
        moved += 1;
    }
    if moved > 0 {
        let mut stale = Vec::with_capacity(orphans.len());
        for orphan in orphans.drain(..) {
            if !present(writer, orphan.0)? {
                stale.push(orphan);
            }
        }
        *orphans = stale;
        let mut unclaimed = Vec::with_capacity(new_files.len());
        for entry in new_files.drain(..) {
            if cache.resolve_rel(writer.store(), "mfr_path", &entry.0)?.is_none() {
                unclaimed.push(entry);
            }
        }
        *new_files = unclaimed;
    }
    Ok(moved)
}

/// Re-points an orphaned metarecord at its recovered location and refreshes its
/// stat fields.
fn apply_move(
    writer: &mut Writer,
    cache: &Forest,
    root: &Path,
    uuid: Uuid,
    rel: &RelPath,
) -> Result<()> {
    let parent = ensure_parent_metarecords(writer, cache, root, rel)?;
    let name = rel.name().cloned().unwrap_or_default();
    writer.set_field_as(
        OpType::FileMoved,
        uuid,
        "mfr_path",
        Value::TreeRef { parent: Some(parent), name: name.clone() },
    )?;
    refresh_stat_fields(writer, root, uuid, rel)
}

/// Refreshes the stat-derived fields of an existing metarecord, writing only the
/// fields whose value actually changed (idempotent reconciles do not grow
/// the log).
fn refresh_stat_fields(writer: &mut Writer, root: &Path, uuid: Uuid, rel: &RelPath) -> Result<()> {
    let Ok(stat) = fs_meta::stat_fields_in(root, &rel.to_abs(root)) else {
        return Ok(());
    };
    for field in &stat {
        let current = Rows::rows_named(writer.store(), uuid, &field.name)?;
        if current.len() == 1 && current[0].value == field.value {
            continue;
        }
        writer.set_field_as(OpType::FileModified, uuid, &field.name, field.value.clone())?;
    }
    crate::executor::clear_absent_conditional_stat_fields(writer, uuid, &stat)?;
    Ok(())
}

fn string_field(writer: &Writer, uuid: Uuid, name: &str) -> Result<Option<String>> {
    writer.store().string_field(uuid, name)
}

fn int_field(writer: &Writer, uuid: Uuid, name: &str) -> Result<Option<i64>> {
    writer.store().int_field(uuid, name)
}

// ── MIME detection (doc "File metadata fields") ─────────────────────────────

/// Content-based MIME detection with the pure-Rust `infer` crate (magic bytes).
/// Returns `None` for unreadable files and for types `infer` cannot recognise
/// (e.g. plain text), leaving `mfr_mime` absent in those cases.
fn detect_mime(abs: &Path) -> Option<String> {
    infer::get_from_path(abs).ok().flatten().map(|t| t.mime_type().to_string())
}

/// The field a regular file's content says about its MIME type: `mfr_mime`
/// when `infer` recognises it, else `mfr_mime_undetected` — so that a file
/// nothing was found in is not opened again at every reconcile (doc "File
/// metadata fields"). Nothing for what is not a regular file.
fn mime_fields(abs: &Path) -> Vec<Field> {
    if !std::fs::symlink_metadata(abs).is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    vec![match detect_mime(abs) {
        Some(mime) => Field::new("mfr_mime", Value::String(mime)),
        None => Field::new(MIME_UNDETECTED, Value::Bool(true)),
    }]
}

/// Marks a regular file whose content `infer` recognised no type in.
const MIME_UNDETECTED: &str = "mfr_mime_undetected";

/// Sets `mfr_mime` on a file record that has neither it nor the
/// `mfr_mime_undetected` marker. Idempotent: an existing `mfr_mime` is never
/// recomputed, and a file marked undetected is not opened again (so re-running
/// reconcile neither grows the log nor re-reads files; content changes are out
/// of scope, like the hashes). Clearing either field asks again.
fn maybe_compute_mime(writer: &mut Writer, root: &Path, uuid: Uuid, rel: &RelPath) -> Result<()> {
    for name in ["mfr_mime", MIME_UNDETECTED] {
        if !Rows::rows_named(writer.store(), uuid, name)?.is_empty() {
            return Ok(());
        }
    }
    for field in mime_fields(&rel.to_abs(root)) {
        writer.set_field_as(OpType::FileModified, uuid, &field.name, field.value)?;
    }
    Ok(())
}

// ── Embedded metadata (doc "Embedded metadata") ─────────────

/// Extracts embedded `mfr_meta_*` fields for a file that has not been analysed
/// yet, using the per-repo `map`. Idempotent via the `mfr_meta_extracted`
/// marker: a file already carrying it is skipped, so a file that legitimately
/// has *no* metadata is not re-parsed on every reconcile (the marker is set even
/// when nothing was found). Content changes are out of scope — clear the marker
/// (and stale `mfr_meta_*` values) to re-read, the same "clear to recompute"
/// contract as `mfr_mime`.
fn maybe_extract_metadata(
    writer: &mut Writer,
    root: &Path,
    uuid: Uuid,
    rel: &RelPath,
    map: &crate::metadata_map::MetadataMap,
) -> Result<()> {
    if !Rows::rows_named(writer.store(), uuid, "mfr_meta_extracted")?.is_empty() {
        return Ok(());
    }
    let abs = rel.to_abs(root);
    for field in crate::metadata::extract(&abs, map) {
        writer.set_field_as(OpType::FileModified, uuid, &field.name, field.value)?;
    }
    writer.set_field_as(OpType::FileModified, uuid, "mfr_meta_extracted", Value::Bool(true))?;
    Ok(())
}

#[cfg(test)]
mod entry_tests {
    use super::readable_entries;
    use std::io;
    use std::path::Path;

    /// A directory listing that fails part-way (EIO, ESTALE on a network
    /// mount) loses that entry, not the walk: the reconcile and the watcher's
    /// placement both carry on with the rest, and say so.
    #[test]
    fn an_entry_that_cannot_be_read_is_skipped_and_reported() {
        let dir = Path::new("/entry-tests/a-dir-failing-mid-listing");
        let listing = vec![Ok(1), Err(io::Error::from_raw_os_error(5)), Ok(2)];
        let got: Vec<i32> = readable_entries(dir, listing.into_iter(), "reconcile").collect();
        assert_eq!(got, vec![1, 2]);
        let page = crate::diagnostics::read(0, crate::diagnostics::CAPACITY);
        let warning = page
            .entries
            .iter()
            .find(|d| d.message.contains("a-dir-failing-mid-listing"))
            .expect("the skipped entry is reported");
        assert_eq!(warning.scope, "reconcile");
        assert_eq!(warning.level, crate::diagnostics::Level::Warning);
    }
}
