//! Tests for reconcile (doc "Reconcile"): filesystem walk,
//! fingerprint phase, candidates, creation of new entries.

use std::path::Path;
use std::sync::Arc;

use metafolder_core::metarecord::Value;
use metafolder_daemon::fingerprint;
use metafolder_daemon::log::Writer;
use metafolder_daemon::reconcile::{self, ReconcileResult};
use metafolder_daemon::repo;
use metafolder_daemon::state::RepoState;
use uuid::Uuid;

mod common;
use common::TempDir;

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new(&format!("rec_{prefix}"))
}

fn setup(prefix: &str) -> (Arc<RepoState>, TempDir) {
    let root = temp_dir(prefix);
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    let repo_state = Arc::new(RepoState::from_opened_with(opened, &common::settings()));
    // Its metadata map, as a load reads it.
    repo_state.load_config().unwrap();
    let root_uuid = {
        let conn = repo_state.conn.lock().unwrap();
        metafolder_daemon::store::Rows::child_by_bytes(&*conn, "mfr_path", None, b"")
            .unwrap()
            .unwrap()
    };
    {
        let mut conn = repo_state.conn.lock().unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.set_field(root_uuid, "mf_watch", Value::Bool(true)).unwrap();
        // The daemon no longer writes default mf_ignore at init (patterns come
        // from the client-side `default` preset, doc "Ignore presets"); apply the representative
        // default set so these tests keep a
        // realistic repo fixture where hidden entries and .metafolder are ignored.
        for pattern in DEFAULT_PATTERNS {
            w.append_field(root_uuid, "mf_ignore", Value::String((*pattern).into())).unwrap();
        }
        w.commit().unwrap();
    }
    (repo_state, root)
}

/// A representative default-like ignore set, mirroring the shipped `default`
/// ignore preset (doc "Ignore presets").
const DEFAULT_PATTERNS: &[&str] = &[
    r"(^|/)target/([^/]+/)?[^/]+/(deps|build|incremental|examples|\.fingerprint)(/.*)?$",
    r"node_modules(/.*)?$",
    r"__pycache__(/.*)?$",
    r"\.git(/.*)?$",
    r"\.metafolder(/.*)?$",
    r"(^|/)\.[^/]+",
];

fn write_file(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel.trim_start_matches('/'));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn resolve(repo: &RepoState, path: &str) -> Option<Uuid> {
    let conn = repo.conn.lock().unwrap();
    let cache = repo.tree();
    cache.resolve_path(&conn, "mfr_path", path).unwrap()
}

fn field_value(repo: &RepoState, uuid: Uuid, name: &str) -> Option<Value> {
    let conn = repo.conn.lock().unwrap();
    metafolder_daemon::store::Rows::metarecord(&*conn, uuid).unwrap().unwrap().get(name).cloned()
}

fn set_field(repo: &RepoState, uuid: Uuid, name: &str, value: Value) {
    let mut conn = repo.conn.lock().unwrap();
    let mut w = Writer::begin(&mut conn, None).unwrap();
    w.set_field(uuid, name, value).unwrap();
    w.commit().unwrap();
}

/// Drops the identity the reconcile recorded, so a move is left to the
/// fingerprint (a record from before identities, or a filesystem with none).
fn forget_identity(repo: &RepoState, uuid: Uuid) {
    let mut conn = repo.conn.lock().unwrap();
    let mut w = Writer::begin(&mut conn, None).unwrap();
    w.delete_fields_named(uuid, "mfr_inode").unwrap();
    w.commit().unwrap();
}

fn run(repo: &RepoState) -> ReconcileResult {
    reconcile::reconcile(repo).unwrap()
}

#[test]
fn reconcile_reports_phase_progress() {
    let (repo, root) = setup("progress");
    write_file(&root, "a.txt", b"alpha");
    write_file(&root, "dir/b.txt", b"beta");

    let phases = std::sync::Mutex::new(Vec::<(String, Option<u64>, Option<u64>)>::new());
    reconcile::reconcile_full_reported(
        &repo,
        None,
        true,
        false,
        true,
        &reconcile::Reporter::new(
            &|phase, done, total| {
                phases.lock().unwrap().push((phase.to_string(), done, total));
            },
            &|| false,
        ),
    )
    .unwrap();

    let phases = phases.into_inner().unwrap();
    let names: Vec<&str> = phases.iter().map(|(p, _, _)| p.as_str()).collect();
    // Phases in execution order: the pure walk (labelled by depth) → stat →
    // index → scan → create → refresh → mime (doc "Task status and progress").
    assert!(names.iter().any(|p| p.starts_with("walk")), "phases: {names:?}");
    assert!(names.contains(&"stat"), "phases: {names:?}");
    assert!(names.contains(&"index"), "phases: {names:?}");
    assert!(names.contains(&"scan"), "phases: {names:?}");
    assert!(names.contains(&"create"), "phases: {names:?}");
    assert!(names.contains(&"refresh"), "phases: {names:?}");
    assert!(names.contains(&"mime"), "phases: {names:?}");
    // stat, index, scan and create carry a determinate total.
    let total_of = |name: &str| phases.iter().find(|(p, _, _)| p == name).unwrap().2;
    assert!(total_of("stat").is_some());
    assert!(total_of("index").is_some());
    assert!(total_of("scan").is_some());
    let create_total = total_of("create");
    assert!(create_total.is_some() && create_total.unwrap() >= 1);
}

#[test]
fn stat_phase_total_matches_walked_paths() {
    let (repo, root) = setup("statphase");
    write_file(&root, "a.txt", b"a");
    write_file(&root, "dir/b.txt", b"b");

    // The pure walk yields the full path list, so the stat phase (the heavy
    // pass) has an exact total — a.txt, dir, dir/b.txt = 3 eligible paths.
    let phases = std::sync::Mutex::new(Vec::<(String, Option<u64>, Option<u64>)>::new());
    reconcile::reconcile_full_reported(
        &repo,
        None,
        false,
        false,
        false,
        &reconcile::Reporter::new(
            &|phase, done, total| {
                phases.lock().unwrap().push((phase.to_string(), done, total));
            },
            &|| false,
        ),
    )
    .unwrap();

    let phases = phases.into_inner().unwrap();
    let stat_total = phases.iter().find(|(p, _, _)| p == "stat").expect("stat reported").2;
    assert_eq!(stat_total, Some(3), "stat total = eligible paths discovered by the walk");
}

#[test]
fn walk_phase_reports_cumulative_file_count() {
    let (repo, root) = setup("walkfiles");
    write_file(&root, "a.txt", b"a");
    write_file(&root, "dir/b.txt", b"b");

    // The walk labels its progress by depth and a *cumulative* file count, so
    // the displayed number actually advances instead of being stuck at 0 (the
    // per-depth `done/total` is too coarse for trees smaller than the step).
    let phases = std::sync::Mutex::new(Vec::<(String, Option<u64>, Option<u64>)>::new());
    reconcile::reconcile_full_reported(
        &repo,
        None,
        false,
        false,
        false,
        &reconcile::Reporter::new(
            &|phase, done, total| {
                phases.lock().unwrap().push((phase.to_string(), done, total));
            },
            &|| false,
        ),
    )
    .unwrap();

    let phases = phases.into_inner().unwrap();
    let walk_labels: Vec<&str> =
        phases.iter().map(|(p, _, _)| p.as_str()).filter(|p| p.starts_with("walk")).collect();
    assert!(walk_labels.iter().any(|p| p.contains("depth")), "labels: {walk_labels:?}");
    // Two files created (a.txt, dir/b.txt): the cumulative count reaches 2.
    assert!(
        walk_labels.iter().any(|p| p.contains("2 files")),
        "cumulative file count should reach 2: {walk_labels:?}"
    );
}

// ── Creation ──────────────────────────────────────────────────────────────────

#[test]
fn test_reconcile_creates_records_for_new_files() {
    let (repo, root) = setup("create");
    write_file(&root, "a.txt", b"a");
    write_file(&root, "sub/b.txt", b"bb");

    let result = run(&repo);
    assert_eq!(result.created, 3, "a.txt + sub + sub/b.txt (.metafolder ignored by default)");
    assert_eq!(result.moved, 0);
    assert!(result.candidates.is_empty());

    let b = resolve(&repo, "/sub/b.txt").expect("entry for new file");
    assert_eq!(field_value(&repo, b, "mfr_size"), Some(Value::Int(2)));
    let sub = resolve(&repo, "/sub").unwrap();
    assert_eq!(field_value(&repo, sub, "mfr_type"), Some(Value::String("dir".into())));

    // Idempotent: nothing new on the second run.
    let again = run(&repo);
    assert_eq!(again.created, 0);
}

#[cfg(unix)]
#[test]
fn test_reconcile_tracks_a_file_whose_name_is_not_utf8() {
    // A POSIX file name is a byte string. Legacy collections are full of
    // latin-1 names, and such a file must be tracked like any other
    // (doc "Tree names"): the metarecord carries the exact bytes,
    // so the file can still be opened, and shows the name a file manager shows.
    use std::os::unix::ffi::OsStrExt;
    let (repo, root) = setup("non-utf8");
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.mp4");
    std::fs::write(root.path().join(name), b"movie").unwrap();
    write_file(&root, "plain.txt", b"ok");

    let result = run(&repo);
    assert_eq!(result.created, 2, "both files get a metarecord: {result:?}");

    // Found by its displayed path, and holding the exact bytes.
    let uuid = resolve(&repo, "/caf%E9.mp4").expect("a metarecord for the latin-1 file");
    let Some(Value::TreeRef { name, .. }) = field_value(&repo, uuid, "mfr_path") else {
        panic!("mfr_path is not a tree_ref");
    };
    assert_eq!(name.as_bytes(), b"caf\xe9.mp4");
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(5)));

    // Idempotent: the second run must recognise it rather than create a twin.
    assert_eq!(run(&repo).created, 0);
}

#[cfg(unix)]
#[test]
fn test_reconcile_tracks_a_symlink_without_following_it() {
    let (repo, root) = setup("symlink");
    // Target is outside the repo and does not exist: following it would fail to
    // stat (or read out of the repository); lstat tracks the link itself.
    let target = "/nonexistent/outside/secret";
    std::os::unix::fs::symlink(target, root.join("link")).unwrap();

    reconcile::reconcile_full(&repo, None, false, false, false).unwrap();

    let uuid = resolve(&repo, "/link").expect("the symlink must be tracked");
    assert_eq!(field_value(&repo, uuid, "mfr_type"), Some(Value::String("symlink".into())));
    assert_eq!(field_value(&repo, uuid, "mfr_symlink_target"), Some(Value::String(target.into())));
    // The target is never opened, so no content fingerprint is ever recorded.
    assert_eq!(field_value(&repo, uuid, "mfr_partial_hash"), None);
}

#[test]
fn test_reconcile_respects_eligibility() {
    let (repo, root) = setup("elig");
    write_file(&root, ".git/config", b"x");
    write_file(&root, "ok.txt", b"y");

    let result = run(&repo);
    assert_eq!(result.created, 1, "ok.txt only; .git and .metafolder are ignored");
    assert!(resolve(&repo, "/.git").is_none());
}

#[test]
fn test_reconcile_skips_internal_even_when_metafolder_is_tracked() {
    let (repo, _root) = setup("metafolder");
    // .metafolder is ignored by default; replace the root's mf_ignore with a
    // pattern that matches nothing so it becomes ordinary trackable content
    // again, isolating the internal/ (absolute-path) exclusion under test.
    let root_uuid = {
        let conn = repo.conn.lock().unwrap();
        metafolder_daemon::store::Rows::child_by_bytes(&*conn, "mfr_path", None, b"")
            .unwrap()
            .unwrap()
    };
    set_field(&repo, root_uuid, "mf_ignore", Value::String("^$".into()));

    run(&repo);
    // .metafolder/ is now trackable content (the root has mf_watch)...
    assert!(resolve(&repo, "/.metafolder/config.json").is_some());
    // ...but internal/ (live database and other daemon-managed files) is
    // always excluded, by absolute path.
    assert!(resolve(&repo, "/.metafolder/internal").is_none());
    assert!(resolve(&repo, "/.metafolder/internal/db.sqlite").is_none());
}

/// A copy a sync run left unfinished (a crash before its rename) is never
/// tracked: it is the run's, and the next copy to that path overwrites it.
#[test]
fn test_reconcile_skips_an_unfinished_sync_copy() {
    let (repo, root) = setup("unfinished");
    write_file(&root, "a.txt", b"whole");
    write_file(&root, "a.txt.metafolder-unfinished-sync", b"half");

    let result = run(&repo);
    assert_eq!(result.created, 1, "a.txt only");
    assert!(resolve(&repo, "/a.txt.metafolder-unfinished-sync").is_none());
}

// ── Orphans stay stale ────────────────────────────────────────────────────────

#[test]
fn test_reconcile_never_clears_paths() {
    let (repo, root) = setup("stale");
    write_file(&root, "gone.txt", b"data");
    run(&repo);
    let uuid = resolve(&repo, "/gone.txt").unwrap();

    std::fs::remove_file(root.join("gone.txt")).unwrap();
    let result = run(&repo);

    assert_eq!(result.moved, 0);
    // The stale TreeRef is left in place — reconcile never writes Nothing.
    assert!(matches!(field_value(&repo, uuid, "mfr_path"), Some(Value::TreeRef { .. })));
}

// ── In-place modification refresh (option) ─────────────────────────────────────

#[test]
fn test_full_reconcile_refreshes_in_place_modifications_when_enabled() {
    let (repo, root) = setup("refresh_on");
    write_file(&root, "note.txt", b"hi");
    reconcile::reconcile_full(&repo, None, false, false, true).unwrap();
    let uuid = resolve(&repo, "/note.txt").unwrap();
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(2)));

    // The file is edited in place (same path) while no watcher runs.
    write_file(&root, "note.txt", b"hello!");
    let result = reconcile::reconcile_full(&repo, None, false, false, true).unwrap();
    assert_eq!(result.created, 0);
    assert_eq!(result.moved, 0);
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(6)));
}

#[test]
fn test_full_reconcile_leaves_in_place_modifications_when_disabled() {
    let (repo, root) = setup("refresh_off");
    write_file(&root, "note.txt", b"hi");
    reconcile::reconcile_full(&repo, None, false, false, false).unwrap();
    let uuid = resolve(&repo, "/note.txt").unwrap();
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(2)));

    write_file(&root, "note.txt", b"hello!");
    reconcile::reconcile_full(&repo, None, false, false, false).unwrap();
    // Without the refresh option, the stale size is left untouched.
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(2)));
}

// ── Fingerprint phase ─────────────────────────────────────────────────────────

#[test]
fn test_reconcile_moves_record_on_full_hash_match() {
    let (repo, root) = setup("move");
    write_file(&root, "old_place.bin", b"unique content 42");
    run(&repo);
    let uuid = resolve(&repo, "/old_place.bin").unwrap();
    let partial = fingerprint::partial_hash(&root.join("old_place.bin")).unwrap();
    let full = fingerprint::full_hash(&root.join("old_place.bin")).unwrap();
    set_field(&repo, uuid, "mfr_partial_hash", Value::String(partial));
    set_field(&repo, uuid, "mfr_full_hash", Value::String(full));

    // Move the file while the daemon is "off" (no watcher running).
    std::fs::create_dir_all(root.join("new")).unwrap();
    std::fs::rename(root.join("old_place.bin"), root.join("new/place.bin")).unwrap();

    let result = run(&repo);
    assert_eq!(result.moved, 1);
    assert!(result.candidates.is_empty());
    assert_eq!(resolve(&repo, "/new/place.bin"), Some(uuid), "entry follows the file");
}

#[test]
fn test_reconcile_partial_match_without_full_hash_is_a_candidate() {
    let (repo, root) = setup("strong");
    write_file(&root, "song.mp3", b"audio bytes here");
    run(&repo);
    let uuid = resolve(&repo, "/song.mp3").unwrap();
    let partial = fingerprint::partial_hash(&root.join("song.mp3")).unwrap();
    set_field(&repo, uuid, "mfr_partial_hash", Value::String(partial));
    // No mfr_full_hash stored → identity cannot be confirmed automatically.
    forget_identity(&repo, uuid);

    std::fs::rename(root.join("song.mp3"), root.join("renamed.mp3")).unwrap();
    let result = run(&repo);

    assert_eq!(result.moved, 0);
    assert_eq!(result.candidates.len(), 1);
    let candidate = &result.candidates[0];
    assert_eq!(candidate.metarecord_uuid, uuid);
    assert_eq!(candidate.stale_path, "/song.mp3");
    assert_eq!(candidate.matches.len(), 1);
    assert_eq!(candidate.matches[0].path, "/renamed.mp3");
    assert_eq!(candidate.matches[0].fingerprint, "partial_hash");
    // The candidate file must not be auto-created as a new entry.
    assert!(resolve(&repo, "/renamed.mp3").is_none());
    assert_eq!(result.created, 0);
}

#[test]
fn test_reconcile_size_only_match_is_a_weak_candidate() {
    let (repo, root) = setup("weak");
    write_file(&root, "doc.txt", b"12345");
    run(&repo);
    let uuid = resolve(&repo, "/doc.txt").unwrap();
    // No hashes stored at all (normal after a plain create).
    forget_identity(&repo, uuid);

    std::fs::rename(root.join("doc.txt"), root.join("moved.txt")).unwrap();
    let result = run(&repo);

    assert_eq!(result.moved, 0);
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].metarecord_uuid, uuid);
    assert_eq!(result.candidates[0].matches[0].fingerprint, "size");
    assert!(resolve(&repo, "/moved.txt").is_none(), "candidate file is not auto-created");
}

// ── Identity phase (doc "Moves and candidates") ──────────────────────────────

#[test]
fn a_file_moved_while_unwatched_is_followed_by_its_identity() {
    let (repo, root) = setup("identity_move");
    write_file(&root, "a.txt", b"12345");
    run(&repo);
    let uuid = resolve(&repo, "/a.txt").unwrap();
    assert!(field_value(&repo, uuid, "mfr_inode").is_some(), "the reconcile records it");

    // No hash stored: only the identity can tell it is the same file.
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::rename(root.join("a.txt"), root.join("sub/b.txt")).unwrap();
    let result = run(&repo);

    assert_eq!(result.moved, 1);
    assert!(result.candidates.is_empty());
    assert_eq!(resolve(&repo, "/sub/b.txt"), Some(uuid), "the record follows the file");
    // The folder is made by the move, as a fingerprint's makes it: not counted.
    assert_eq!(result.created, 0);
    assert!(resolve(&repo, "/sub").is_some());
}

#[test]
fn a_file_moved_and_edited_while_unwatched_is_followed_by_its_birth() {
    let (repo, root) = setup("identity_edit");
    write_file(&root, "a.txt", b"12345");
    run(&repo);
    let uuid = resolve(&repo, "/a.txt").unwrap();
    if field_value(&repo, uuid, "mfr_btime").is_none() {
        return; // No birth time on this filesystem: the stat decides, and it changed.
    }

    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(root.join("b.txt"))
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"more"))
        .unwrap();
    let result = run(&repo);

    assert_eq!(result.moved, 1);
    assert_eq!(resolve(&repo, "/b.txt"), Some(uuid));
    assert_eq!(field_value(&repo, uuid, "mfr_size"), Some(Value::Int(9)), "refreshed");
}

#[test]
fn a_new_file_holding_a_freed_identity_is_not_the_old_one() {
    let (repo, root) = setup("identity_reused");
    write_file(&root, "a.txt", b"12345");
    run(&repo);
    let uuid = resolve(&repo, "/a.txt").unwrap();
    std::fs::remove_file(root.join("a.txt")).unwrap();
    write_file(&root, "b.txt", b"other content");
    // Whether or not the filesystem handed the number out again, make the
    // record claim the new file's: what tells them apart is the rest.
    let new_identity = {
        let stat = metafolder_daemon::fs_meta::stat_fields(&root.join("b.txt")).unwrap();
        stat.into_iter().find(|f| f.name == "mfr_inode").unwrap().value
    };
    set_field(&repo, uuid, "mfr_inode", new_identity);
    if field_value(&repo, uuid, "mfr_btime").is_some() {
        // Born at another time, whatever the stat says.
        set_field(&repo, uuid, "mfr_btime", Value::DateTime(1));
    }

    let result = run(&repo);
    assert_eq!(result.moved, 0, "{result:?}");
    assert_ne!(resolve(&repo, "/b.txt"), Some(uuid), "the new file has its own record");
    assert!(resolve(&repo, "/b.txt").is_some());
}

#[test]
fn a_birth_time_that_differs_overrides_an_equal_stat() {
    // A copy keeping the mtime (cp -p, an archive extracted again) at a freed
    // number: same size and mtime, yet another file.
    let (repo, root) = setup("identity_birth");
    write_file(&root, "a.txt", b"12345");
    run(&repo);
    let uuid = resolve(&repo, "/a.txt").unwrap();
    if field_value(&repo, uuid, "mfr_btime").is_none() {
        return; // No birth time on this filesystem.
    }
    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    set_field(&repo, uuid, "mfr_btime", Value::DateTime(1));

    let result = run(&repo);
    assert_eq!(result.moved, 0, "{result:?}");
    assert_ne!(resolve(&repo, "/b.txt"), Some(uuid));
}

#[test]
fn a_folder_moved_while_unwatched_takes_its_content_along() {
    let (repo, root) = setup("identity_dir");
    write_file(&root, "d/x.txt", b"x");
    write_file(&root, "d/e/y.txt", b"yy");
    run(&repo);
    let d = resolve(&repo, "/d").unwrap();
    let x = resolve(&repo, "/d/x.txt").unwrap();
    let y = resolve(&repo, "/d/e/y.txt").unwrap();

    std::fs::create_dir_all(root.join("p")).unwrap();
    std::fs::rename(root.join("d"), root.join("p/q")).unwrap();
    let result = run(&repo);

    assert_eq!(resolve(&repo, "/p/q"), Some(d), "{result:?}");
    assert_eq!(resolve(&repo, "/p/q/x.txt"), Some(x));
    assert_eq!(resolve(&repo, "/p/q/e/y.txt"), Some(y));
    assert_eq!(result.moved, 1, "one move, the folder's");
    assert_eq!(result.created, 0, "/p is made by the move");
    assert!(result.candidates.is_empty());
}

// ── MIME detection (doc "File metadata fields") ─────────────────────────────

const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];

fn op_count(repo: &RepoState) -> i64 {
    let conn = repo.conn.lock().unwrap();
    metafolder_daemon::store::Log::counts(&*conn).unwrap().0
}

#[test]
fn test_reconcile_computes_mime_when_enabled() {
    let (repo, root) = setup("mime");
    write_file(&root, "pic.png", PNG_MAGIC);
    write_file(&root, "notes.txt", b"hello"); // not magic-detectable → no mime
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();

    let pic = resolve(&repo, "/pic.png").unwrap();
    assert_eq!(field_value(&repo, pic, "mfr_mime"), Some(Value::String("image/png".into())));
    let notes = resolve(&repo, "/notes.txt").unwrap();
    assert_eq!(field_value(&repo, notes, "mfr_mime"), None, "undetectable → mfr_mime absent");
}

#[test]
fn test_reconcile_skips_mime_when_disabled() {
    let (repo, root) = setup("nomime");
    write_file(&root, "pic.png", PNG_MAGIC);
    reconcile::reconcile_full(&repo, None, false, false, false).unwrap();
    let pic = resolve(&repo, "/pic.png").unwrap();
    assert_eq!(field_value(&repo, pic, "mfr_mime"), None);
}

#[test]
fn test_reconcile_mime_is_idempotent() {
    let (repo, root) = setup("mime_idem");
    write_file(&root, "pic.png", PNG_MAGIC);
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    let after_first = op_count(&repo);

    // A second mime reconcile must not rewrite the existing mfr_mime.
    let result = reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    assert_eq!(result.created, 0);
    assert_eq!(op_count(&repo), after_first, "mime must not be recomputed");

    let pic = resolve(&repo, "/pic.png").unwrap();
    assert_eq!(field_value(&repo, pic, "mfr_mime"), Some(Value::String("image/png".into())));
}

#[test]
fn test_reconcile_folds_mime_into_creation() {
    let (repo, root) = setup("mime_create");
    write_file(&root, "pic.png", PNG_MAGIC);
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();

    let pic = resolve(&repo, "/pic.png").unwrap();
    assert_eq!(field_value(&repo, pic, "mfr_mime"), Some(Value::String("image/png".into())));
    // mfr_mime is written as part of the create operation, not as a separate
    // field write. Asserted on the log itself: the record must carry exactly one
    // operation, its own creation.
    let ops: Vec<String> = {
        let conn = repo.conn.lock().unwrap();
        metafolder_daemon::store::Log::entity_ops_after(&*conn, pic, 0)
            .unwrap()
            .into_iter()
            .map(|op| op.op_type)
            .collect()
    };
    assert_eq!(
        ops,
        ["create_metarecord"],
        "mfr_mime must be set at creation, not as a separate write"
    );
}

/// A file is opened for its MIME type once: one whose content `infer`
/// recognises nothing in gets `mfr_mime_undetected`, and no reconcile opens it
/// again. Seen by giving the file a recognisable content afterwards: a pass
/// that opened it again would now find a type.
fn assert_undetected_is_not_reopened(first_with_mime: bool) {
    let (repo, root) = setup(if first_with_mime { "mime_undet_create" } else { "mime_undet_pass" });
    write_file(&root, "notes.txt", b"hello");
    reconcile::reconcile_full(&repo, None, first_with_mime, false, false).unwrap();
    if !first_with_mime {
        reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    }
    let notes = resolve(&repo, "/notes.txt").unwrap();
    assert_eq!(field_value(&repo, notes, "mfr_mime"), None);
    assert_eq!(field_value(&repo, notes, "mfr_mime_undetected"), Some(Value::Bool(true)));

    write_file(&root, "notes.txt", PNG_MAGIC);
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    assert_eq!(field_value(&repo, notes, "mfr_mime"), None, "the marked file was opened again");

    // Clearing the marker asks for it again.
    {
        let mut conn = repo.conn.lock().unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.delete_fields_named(notes, "mfr_mime_undetected").unwrap();
        w.commit().unwrap();
    }
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    assert_eq!(field_value(&repo, notes, "mfr_mime"), Some(Value::String("image/png".into())));
    assert_eq!(field_value(&repo, notes, "mfr_mime_undetected"), None);
}

#[test]
fn test_an_undetected_mime_is_marked_at_creation_and_not_tried_again() {
    assert_undetected_is_not_reopened(true);
}

#[test]
fn test_an_undetected_mime_is_marked_by_the_mime_pass_and_not_tried_again() {
    assert_undetected_is_not_reopened(false);
}

#[test]
fn test_a_detected_mime_carries_no_marker() {
    // The marker says "nothing found": a recognised file keeps the contract it
    // had — clear `mfr_mime` and the next reconcile computes it again.
    let (repo, root) = setup("mime_detected_no_marker");
    write_file(&root, "pic.png", PNG_MAGIC);
    reconcile::reconcile_full(&repo, None, true, false, false).unwrap();
    let pic = resolve(&repo, "/pic.png").unwrap();
    assert_eq!(field_value(&repo, pic, "mfr_mime_undetected"), None);
}

#[test]
fn test_similarity_phase_proposes_renamed_modified_file() {
    let (repo, root) = setup("similarity");
    write_file(&root, "music/old_song.mp3", &vec![b'a'; 1000]);
    run(&repo);
    let uuid = resolve(&repo, "/music/old_song.mp3").unwrap();

    // Moved AND modified: different name and size, so the fingerprint phase
    // (size pre-filter) cannot match it.
    std::fs::remove_file(root.join("music/old_song.mp3")).unwrap();
    write_file(&root, "music/old_song_v2.mp3", &vec![b'b'; 1100]);

    // Without a threshold the new file is just created (v1 behaviour).
    let v1 = reconcile::reconcile(&repo).unwrap();
    assert!(v1.candidates.is_empty(), "no similarity phase without a threshold");
    assert_eq!(v1.created, 1);
    // The orphan keeps its stale path.
    assert!(field_value(&repo, uuid, "mfr_path").is_some());
}

#[test]
fn test_similarity_candidate_carries_a_score() {
    let (repo, root) = setup("sim_score");
    write_file(&root, "music/old_song.mp3", &vec![b'a'; 1000]);
    run(&repo);
    let uuid = resolve(&repo, "/music/old_song.mp3").unwrap();

    std::fs::remove_file(root.join("music/old_song.mp3")).unwrap();
    write_file(&root, "music/old_song_v2.mp3", &vec![b'b'; 1100]);

    let result = reconcile::reconcile_full(&repo, Some(0.6), false, false, false).unwrap();
    assert_eq!(result.moved, 0);
    assert_eq!(result.candidates.len(), 1, "{:?}", result.candidates);
    let candidate = &result.candidates[0];
    assert_eq!(candidate.metarecord_uuid, uuid);
    let m = &candidate.matches[0];
    assert_eq!(m.path, "/music/old_song_v2.mp3");
    assert_eq!(m.fingerprint, "similarity");
    assert!(m.score.unwrap() >= 0.6, "score {:?}", m.score);
    // The candidate file is not auto-created.
    assert!(resolve(&repo, "/music/old_song_v2.mp3").is_none());
    assert_eq!(result.created, 0);
}

#[test]
fn test_reconcile_mismatched_partial_creates_new_metarecord() {
    let (repo, root) = setup("mismatch");
    write_file(&root, "a.bin", b"AAAAA");
    run(&repo);
    let uuid = resolve(&repo, "/a.bin").unwrap();
    set_field(&repo, uuid, "mfr_partial_hash", Value::String("not-the-real-hash".into()));
    set_field(&repo, uuid, "mfr_full_hash", Value::String("nope".into()));

    std::fs::remove_file(root.join("a.bin")).unwrap();
    write_file(&root, "b.bin", b"BBBBB"); // Same size, different content.
    let result = run(&repo);

    // Partial hash mismatch → discarded, so b.bin is a brand new entry.
    assert_eq!(result.moved, 0);
    assert!(result.candidates.is_empty());
    assert_eq!(result.created, 1);
    assert!(resolve(&repo, "/b.bin").is_some());
}

#[test]
fn cancelled_reconcile_bails_and_rolls_back() {
    // A cancellation probe that is already true makes the reconcile bail at its
    // first checkpoint (doc "Cancelling a task"). The single transaction is
    // dropped without committing, so nothing is created.
    let (repo, root) = setup("cancel");
    write_file(&root, "a.txt", b"hello");
    write_file(&root, "sub/b.txt", b"world");

    let outcome = reconcile::reconcile_full_reported(
        &repo,
        None,
        false,
        false,
        false,
        &reconcile::Reporter::new(&|_, _, _| {}, &|| true),
    );
    assert!(outcome.is_err(), "a pre-cancelled reconcile must bail");

    // Rolled back: no file metarecords exist.
    assert!(resolve(&repo, "/a.txt").is_none());
    assert!(resolve(&repo, "/sub/b.txt").is_none());

    // A subsequent, non-cancelled reconcile still works (the connection and
    // transaction state are clean).
    let result = run(&repo);
    assert_eq!(result.created, 3); // a.txt, sub/, sub/b.txt
    assert!(resolve(&repo, "/a.txt").is_some());
}

/// The tagged audio fixture (FLAC with Vorbis comments), copied into the repo.
fn copy_fixture(root: &Path, rel: &str) {
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tagged.flac");
    let dest = root.join(rel);
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(src, &dest).unwrap();
}

#[test]
fn metadata_phase_extracts_embedded_fields() {
    let (repo, root) = setup("metadata");
    copy_fixture(&root, "song.flac");

    // metadata on (compute_metadata = true).
    reconcile::reconcile_full(&repo, None, false, true, false).unwrap();
    let uuid = resolve(&repo, "/song.flac").expect("record created");

    assert_eq!(
        field_value(&repo, uuid, "mfr_meta_artist"),
        Some(Value::String("Ada Lovelace".into()))
    );
    assert_eq!(
        field_value(&repo, uuid, "mfr_meta_album"),
        Some(Value::String("Analytical Engine".into()))
    );
    // album_artist is kept distinct from artist by the default map.
    assert_eq!(
        field_value(&repo, uuid, "mfr_meta_album_artist"),
        Some(Value::String("Various Engineers".into()))
    );
    assert_eq!(field_value(&repo, uuid, "mfr_meta_title"), Some(Value::String("Note G".into())));
    assert_eq!(field_value(&repo, uuid, "mfr_meta_track"), Some(Value::Int(7)));
    // Bare year 1998 → 1998-01-01T00:00:00Z.
    assert_eq!(field_value(&repo, uuid, "mfr_meta_date"), Some(Value::DateTime(883_612_800_000)));
    // The stream-property synthetic key is mapped too.
    assert!(matches!(field_value(&repo, uuid, "mfr_meta_duration"), Some(Value::Int(_))));
    // The analysed marker is set.
    assert_eq!(field_value(&repo, uuid, "mfr_meta_extracted"), Some(Value::Bool(true)));
}

#[test]
fn metadata_extraction_is_idempotent() {
    let (repo, root) = setup("metadata_idem");
    copy_fixture(&root, "song.flac");

    reconcile::reconcile_full(&repo, None, false, true, false).unwrap();
    let uuid = resolve(&repo, "/song.flac").unwrap();
    let version_after_first = {
        let conn = repo.conn.lock().unwrap();
        metafolder_daemon::store::Rows::version(&*conn, uuid).unwrap()
    };

    // A second metadata reconcile must not re-parse (marker present) — the
    // record's version is unchanged, so the log did not grow.
    reconcile::reconcile_full(&repo, None, false, true, false).unwrap();
    let version_after_second = {
        let conn = repo.conn.lock().unwrap();
        metafolder_daemon::store::Rows::version(&*conn, uuid).unwrap()
    };
    assert_eq!(version_after_first, version_after_second);
}

#[test]
fn metadata_off_extracts_nothing() {
    let (repo, root) = setup("metadata_off");
    copy_fixture(&root, "song.flac");

    // compute_metadata = false: no mfr_meta_* fields, no marker.
    reconcile::reconcile_full(&repo, None, false, false, false).unwrap();
    let uuid = resolve(&repo, "/song.flac").unwrap();
    assert_eq!(field_value(&repo, uuid, "mfr_meta_artist"), None);
    assert_eq!(field_value(&repo, uuid, "mfr_meta_extracted"), None);
}

#[test]
fn reconcile_records_and_then_removes_mfr_links() {
    // `mfr_links`' presence marks a hard-linked file. A stat set is applied as
    // "set these fields", so its disappearance has to be written explicitly —
    // otherwise a file that lost its second name keeps claiming to be linked
    // and the reclaimable space is over-reported (doc "What counts as a duplicate").
    let (repo, root) = setup("inode");
    write_file(&root, "a.txt", b"shared");
    std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
    reconcile::reconcile(&repo).unwrap();

    let a = resolve(&repo, "/a.txt").unwrap();
    let b = resolve(&repo, "/b.txt").unwrap();
    assert_eq!(field_value(&repo, a, "mfr_links"), Some(Value::Int(2)));
    let inode = field_value(&repo, a, "mfr_inode");
    assert!(inode.is_some(), "every file carries mfr_inode");
    assert_eq!(inode, field_value(&repo, b, "mfr_inode"), "both names, one inode");

    std::fs::remove_file(root.join("b.txt")).unwrap();
    // The removal is written by the *refresh* pass, which is opt-in.
    reconcile::reconcile_full(&repo, None, false, false, true).unwrap();
    assert_eq!(
        field_value(&repo, a, "mfr_links"),
        None,
        "back to a single name ⇒ the field must be gone, not stale"
    );
    assert_eq!(field_value(&repo, a, "mfr_inode"), inode, "the identity stays");
}

/// A repository from before every entry carried its identity: the next
/// reconcile writes `mfr_inode` on a file whose size and mtime did not change
/// (doc "mfr_inode").
#[test]
fn reconcile_gives_an_older_record_its_mfr_inode() {
    let (repo, root) = setup("inode_fill");
    write_file(&root, "a.txt", b"older");
    run(&repo);
    let a = resolve(&repo, "/a.txt").unwrap();
    {
        let mut conn = repo.conn.lock().unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.clear_field_as(metafolder_daemon::log::OpType::FileModified, a, "mfr_inode").unwrap();
        w.commit().unwrap();
    }
    assert_eq!(field_value(&repo, a, "mfr_inode"), None);
    // With the refresh pass, as `mf reconcile` runs it by default.
    reconcile::reconcile_full(&repo, None, false, false, true).unwrap();
    assert!(field_value(&repo, a, "mfr_inode").is_some());
}

/// A broken symlink is a file that is *present* — the walk tracks it (it stats
/// with `symlink_metadata`, which does not follow the link), and `orphans.rs`
/// says so in as many words ("a broken symlink still counts"). The reconcile
/// scan used `Path::exists()`, which follows the link and so reported a file
/// that is right there as gone, handing it to the fingerprint phase as an
/// orphan to re-attach somewhere else.
#[cfg(unix)]
#[test]
fn broken_symlink_is_not_scanned_as_an_orphan() {
    let (repo, root) = setup("brokenlink");
    write_file(&root, "kept.txt", b"k");
    std::os::unix::fs::symlink("does-not-exist", root.join("link")).unwrap();

    // First pass: both entries are tracked (the link included).
    reconcile::reconcile(&repo).unwrap();

    // Second pass: nothing moved, so the fingerprint phase has no orphan to
    // chase — its reported total is the orphan count.
    let phases = std::sync::Mutex::new(Vec::<(String, Option<u64>, Option<u64>)>::new());
    reconcile::reconcile_full_reported(
        &repo,
        None,
        false,
        false,
        false,
        &reconcile::Reporter::new(
            &|phase, done, total| {
                phases.lock().unwrap().push((phase.to_string(), done, total));
            },
            &|| false,
        ),
    )
    .unwrap();

    let phases = phases.into_inner().unwrap();
    let orphans =
        phases.iter().find(|(p, _, _)| p == "fingerprint").expect("fingerprint reported").2;
    assert_eq!(orphans, Some(0), "the broken symlink is present on disk, not an orphan");
}

/// The single-metarecord reconcile gated its walk on `Path::exists()`, which
/// follows the link — so for a broken symlink (which the full reconcile tracks
/// happily, target and all, see above) it walked nothing and refreshed nothing.
/// Re-targeting the link left the stale `mfr_symlink_target` in place.
#[cfg(unix)]
#[test]
fn targeted_reconcile_refreshes_a_broken_symlink() {
    let (repo, root) = setup("relinktarget");
    std::os::unix::fs::symlink("/target-one", root.join("link")).unwrap();
    reconcile::reconcile(&repo).unwrap();
    let uuid = resolve(&repo, "/link").expect("the symlink is tracked");
    assert_eq!(
        field_value(&repo, uuid, "mfr_symlink_target"),
        Some(Value::String("/target-one".into()))
    );

    // The link now points somewhere else (still nowhere real).
    std::fs::remove_file(root.join("link")).unwrap();
    std::os::unix::fs::symlink("/target-two", root.join("link")).unwrap();

    reconcile::reconcile_metarecord(&repo, uuid, false, false, true).unwrap();

    assert_eq!(
        field_value(&repo, uuid, "mfr_symlink_target"),
        Some(Value::String("/target-two".into())),
        "the targeted reconcile must re-stat a link that is present on disk"
    );
}

/// A reconcile with every optional pass, its slow-log entry captured whatever
/// its duration: its phases count what it did.
fn captured_reconcile(repo: &RepoState) -> metafolder_core::slowlog::Entry {
    let (outcome, entry) = metafolder_core::slowlog::capture("task reconcile", || {
        reconcile::reconcile_full_reported(
            repo,
            None,
            true,
            true,
            true,
            &reconcile::Reporter::silent(),
        )
    });
    outcome.unwrap();
    entry
}

#[test]
fn a_reconcile_with_nothing_to_do_resolves_each_path_once_and_rereads_none() {
    // On 50 000 files, a reconcile with nothing to do read ≈ 75 keys a file:
    // its index, refresh, MIME and metadata passes each resolved every path
    // again, and its orphan scan read back the path of every file the walk had
    // just found on disk.
    let (repo, root) = setup("nothing_to_do");
    for d in 0..4 {
        for f in 0..10 {
            write_file(&root, &format!("d{d}/f{f}.txt"), b"content");
        }
    }
    let on_disk = 4 + 40;
    captured_reconcile(&repo);
    let entry = captured_reconcile(&repo);
    let count = |name: &str| entry.phases.iter().find(|p| p.name == name).map_or(0, |p| p.count);
    assert_eq!(count("resolve"), on_disk, "one resolution per path on disk: {entry:?}");
    // The root alone, which the walk does not list: a path found on disk is
    // not read back to learn whether it is on disk.
    assert_eq!(count("path_of"), 1, "a path found by the walk is present: {entry:?}");
}

/// The keys an idle reconcile of `dirs` folders of `per` files reads per path
/// on disk, and those its phases do not name.
fn idle_reconcile_reads(dirs: usize, per: usize) -> (f64, u64) {
    let (repo, root) = setup("idle_reads");
    for d in 0..dirs {
        for f in 0..per {
            write_file(&root, &format!("d{d}/f{f}.txt"), b"content");
        }
    }
    captured_reconcile(&repo);
    let entry = captured_reconcile(&repo);
    let named: u64 = entry.phases.iter().map(|p| p.reads).sum();
    (entry.reads as f64 / (dirs * per + dirs) as f64, entry.reads - named)
}

#[test]
fn an_idle_reconcile_reads_the_same_keys_per_path_and_names_them() {
    // A reconcile must look at every file, so it is linear in them; what must
    // not grow is the cost of each (a path's resolution once compared it with
    // all its siblings: 1 200 keys a file on 50 000). And the slow log must say
    // where the keys go: the refresh, MIME and metadata passes were unnamed.
    let (small, small_unnamed) = idle_reconcile_reads(5, 40);
    let (large, large_unnamed) = idle_reconcile_reads(5, 320);
    assert!(large <= small * 1.05, "per path: {small:.1} keys, then {large:.1} on 8x the files");
    assert!(small_unnamed <= 10, "{small_unnamed} keys read outside any phase");
    assert!(large_unnamed <= 10, "{large_unnamed} keys read outside any phase on 8x the files");
}

/// A tracked file the walk does not meet — here made ineligible — is asked of
/// the disk directly; for a name that is not UTF-8 that question must carry the
/// exact bytes, or the file reads as gone and a copy of it elsewhere is
/// offered as where it went.
#[cfg(unix)]
#[test]
fn test_reconcile_does_not_take_an_unwalked_non_utf8_file_for_an_orphan() {
    use std::os::unix::ffi::OsStrExt;
    let (repo, root) = setup("non-utf8-unwalked");
    std::fs::write(root.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9.mp4")), b"movie")
        .unwrap();
    run(&repo);
    let uuid = resolve(&repo, "/caf%E9.mp4").unwrap();
    set_field(&repo, uuid, "mf_watch", Value::Bool(false));
    write_file(&root, "copy.mp4", b"movie");

    let result = run(&repo);
    assert!(result.candidates.is_empty(), "the file is still there: {:?}", result.candidates);
    assert_eq!(result.created, 1, "the copy is a new file");
}
