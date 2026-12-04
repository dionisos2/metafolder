//! Integration tests for repository initialisation and loading.

use metafolder_core::metarecord::Value;
use metafolder_daemon::config::{RepoConfig, Storage};
use metafolder_daemon::repo::{self, RepoLocator};
use metafolder_daemon::state::AppState;
use metafolder_daemon::store::{Log as _, Rows as _};
use uuid::Uuid;

mod common;
use common::TempDir;

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new(&format!("metafolder_{prefix}"))
}

#[test]
fn test_init_writes_no_configuration_file() {
    // The configuration is the clients' (`mf repo init` installs it first,
    // doc "Repository configuration"): the daemon only reads it.
    let root = temp_dir("noseed");
    common::seed_config(&root);
    let before: Vec<_> = std::fs::read_dir(root.join(".metafolder/config")).unwrap().collect();
    AppState::new(common::settings()).init_repo(&root, None, None, false).unwrap();
    let after: Vec<_> = std::fs::read_dir(root.join(".metafolder/config")).unwrap().collect();
    assert_eq!(before.len(), after.len());
    assert!(!root.join(".metafolder/schema.json").exists());
    assert!(!root.join(".metafolder/metadata-map.toml").exists());
}

#[test]
fn test_init_creates_structure_and_root_metarecord() {
    let root = temp_dir("init");
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();

    assert!(root.join(".metafolder/config.json").exists());
    assert!(root.join(".metafolder/internal/kv").is_dir());
    assert_eq!(opened.config.root, metafolder_core::fsentry::canonical(&root).unwrap());
    assert_eq!(opened.config.name, root.file_name().unwrap().to_string_lossy().to_string());

    // The filesystem root entry exists with the spec'd defaults.
    let root_uuid = opened
        .conn
        .child_by_bytes("mfr_path", None, b"")
        .unwrap()
        .expect("filesystem root entry must exist");
    let entry = opened.conn.metarecord(root_uuid).unwrap().unwrap();
    assert_eq!(entry.get("mfr_type"), Some(&Value::String("dir".into())));
    assert_eq!(entry.get("mf_watch"), Some(&Value::Bool(false)));
    // The daemon writes no mf_ignore at init: it carries no built-in ignore
    // policy (doc "No runtime fallback"); the default patterns are
    // applied client-side as the `default` ignore preset by `mf repo init` /
    // the GUI (doc "Ignore presets").
    assert!(entry.get_all("mf_ignore").is_empty(), "no ignore patterns are written at init");

    // The root entry creation went through the event log.
    let ops = opened.conn.all_ops().unwrap();
    assert_eq!(ops.iter().filter(|o| o.op_type == "create_metarecord").count(), 1);

    drop(opened);
}

#[test]
fn test_init_with_explicit_name_overrides_the_derived_one() {
    let root = temp_dir("init_named");
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, Some("My Music"), false).unwrap();
    assert_eq!(opened.config.name, "My Music");
    drop(opened);
}

#[test]
fn test_init_fails_when_already_initialised() {
    let root = temp_dir("reinit");
    common::seed_config(&root);
    let first = repo::init_repository(&root, None, None, false).unwrap();
    drop(first);
    let err = repo::init_repository(&root, None, None, false).unwrap_err();
    assert!(err.to_string().contains("already"), "unexpected error: {err}");
}

#[test]
fn test_init_fails_when_root_missing() {
    let missing = std::env::temp_dir().join(format!("metafolder_missing_{}", Uuid::new_v4()));
    assert!(repo::init_repository(&missing, None, None, false).is_err());
}

#[test]
fn test_init_with_external_metafolder() {
    let root = temp_dir("ext_root");
    let meta = temp_dir("ext_meta").join("meta");

    common::seed_config_at(&meta);
    let opened = repo::init_repository(&root, Some(&meta), None, false).unwrap();
    assert!(meta.join("config.json").exists());
    assert!(meta.join("internal/kv").is_dir());
    assert!(!root.join(".metafolder").exists());
    assert_eq!(opened.config.root, metafolder_core::fsentry::canonical(&root).unwrap());
    drop(opened);

    // Loading by metafolder path re-reads root from config.json.
    let loaded = repo::load_repository(RepoLocator::Metafolder(meta.clone())).unwrap();
    assert_eq!(loaded.config.root, metafolder_core::fsentry::canonical(&root).unwrap());
    // Closed first: Windows removes no file still open.
    drop(loaded);

    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(meta.parent().unwrap()).unwrap();
}

#[test]
fn test_load_standard_form_restores_uuid() {
    let root = temp_dir("load");
    common::seed_config(&root);
    let created = repo::init_repository(&root, None, None, false).unwrap();
    let uuid = created.config.repo_uuid;
    drop(created);

    let loaded = repo::load_repository(RepoLocator::Root(root.to_path_buf())).unwrap();
    assert_eq!(loaded.config.repo_uuid, uuid);
    drop(loaded);
}

#[test]
fn test_a_moved_repository_is_loaded_at_its_new_root() {
    // A removable drive is mounted at another path on another machine: the
    // standard form's root is where `.metafolder/` is, not what config.json
    // remembered.
    let parent = temp_dir("moved");
    let old = parent.join("before");
    std::fs::create_dir(&old).unwrap();
    common::seed_config(&old);
    drop(repo::init_repository(&old, None, None, false).unwrap());
    let new = parent.join("after");
    std::fs::rename(&old, &new).unwrap();

    let loaded = repo::load_repository(RepoLocator::Root(new.clone())).unwrap();
    assert_eq!(loaded.config.root, metafolder_core::fsentry::canonical(&new).unwrap());
    // And config.json says so too, for the next reader.
    let on_disk = RepoConfig::read(&new.join(".metafolder")).unwrap();
    assert_eq!(on_disk.root, metafolder_core::fsentry::canonical(&new).unwrap());
}

#[test]
fn test_load_fails_when_no_repository() {
    let root = temp_dir("noload");
    let err = repo::load_repository(RepoLocator::Root(root.to_path_buf())).unwrap_err();
    assert!(err.to_string().to_lowercase().contains("no repository"), "unexpected error: {err}");
}

#[test]
fn test_case_sensitivity_probe() {
    let root = temp_dir("case");
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    // Standard Linux filesystems (ext4, tmpfs) are case-sensitive; on other
    // platforms the probe may legitimately return true.
    #[cfg(target_os = "linux")]
    assert!(!opened.folding.case);
    // The probe runs inside internal/ and must not leave its file behind.
    for dir in [root.join(".metafolder"), root.join(".metafolder").join("internal")] {
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("case_probe"))
            .collect();
        assert!(leftovers.is_empty(), "probe file must be cleaned up");
    }
    drop(opened);
}

#[test]
fn test_the_case_probe_asks_the_root_filesystem_not_the_metafolder_one() {
    // An external `.metafolder/` may sit on another filesystem than the files
    // (a case-sensitive disk, the files on a case-insensitive drive): the answer
    // must be the root's. No case-insensitive filesystem here, so the root shows
    // what one would — a name reachable through another casing, the same file.
    let root = temp_dir("probe_root");
    let meta = temp_dir("probe_meta");
    std::fs::write(root.join("Photo.jpg"), b"x").unwrap();
    // Already so on a case-insensitive filesystem (Windows, macOS).
    if !root.join("pHOTO.JPG").exists() {
        std::fs::hard_link(root.join("Photo.jpg"), root.join("pHOTO.JPG")).unwrap();
    }

    common::seed_config_at(&meta.join("meta"));
    let opened = repo::init_repository(&root, Some(&meta.join("meta")), None, false).unwrap();
    assert!(opened.folding.case);
    drop(opened);
    let loaded = repo::load_repository(RepoLocator::Metafolder(meta.join("meta"))).unwrap();
    assert!(loaded.folding.case);
}

#[test]
fn test_normalisation_probe() {
    // Linux filesystems tell a composed name from its decomposed twin (doc
    // "Unicode normalisation of names"); macOS ones do not.
    let root = temp_dir("norm");
    std::fs::write(root.join("caf\u{e9}.txt"), b"x").unwrap();
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    #[cfg(target_os = "linux")]
    assert!(!opened.folding.normalization);
    drop(opened);

    // A root with no accented name: the probe writes in internal/, and must
    // not leave its file behind.
    let bare = temp_dir("norm_bare");
    common::seed_config(&bare);
    let opened = repo::init_repository(&bare, None, None, false).unwrap();
    #[cfg(target_os = "linux")]
    assert!(!opened.folding.normalization);
    let internal = bare.join(".metafolder").join("internal");
    let leftovers: Vec<_> = std::fs::read_dir(internal)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("probe"))
        .collect();
    assert!(leftovers.is_empty(), "probe file must be cleaned up: {leftovers:?}");
    drop(opened);
}

#[test]
fn test_the_normalisation_probe_asks_the_root_filesystem() {
    // No normalisation-insensitive filesystem here: the root shows what one
    // would — a name reached through its other form, the same file.
    let root = temp_dir("norm_root");
    let meta = temp_dir("norm_meta");
    let nfc = root.join("caf\u{e9}.txt");
    let nfd = root.join("cafe\u{301}.txt");
    std::fs::write(&nfc, b"x").unwrap();
    // Already so on macOS.
    if !nfd.exists() {
        std::fs::hard_link(&nfc, &nfd).unwrap();
    }
    common::seed_config_at(&meta.join("meta"));
    let opened = repo::init_repository(&root, Some(&meta.join("meta")), None, false).unwrap();
    assert!(opened.folding.normalization);
    drop(opened);
    let loaded = repo::load_repository(RepoLocator::Metafolder(meta.join("meta"))).unwrap();
    assert!(loaded.folding.normalization);
}

#[test]
fn test_config_exists_helper() {
    let root = temp_dir("exists");
    assert!(!RepoConfig::exists(&root.join(".metafolder")));
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    assert!(RepoConfig::exists(&root.join(".metafolder")));
    drop(opened);
}

#[test]
fn test_unload_refused_while_a_task_is_in_flight() {
    use metafolder_daemon::state::AppState;
    use metafolder_daemon::tasks::TaskKind;

    let root = temp_dir("unload_task");
    let state = AppState::new(common::settings());
    common::seed_config(&root);
    let uuid = state.init_repo(&root, None, None, false).unwrap();

    // A running reconcile task blocks the unload.
    let task = state.repo(uuid).unwrap().tasks.start(TaskKind::Reconcile);
    state.repo(uuid).unwrap().tasks.mark_running(task);
    let err = state.unload_repo(uuid).unwrap_err();
    assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
    assert!(state.repo(uuid).is_ok(), "repo stays loaded while the task runs");

    // A transient flush task does NOT block the unload.
    state.repo(uuid).unwrap().tasks.finish(task, None);
    let flush = state.repo(uuid).unwrap().tasks.start(TaskKind::Flush);
    state.repo(uuid).unwrap().tasks.mark_running(flush);
    state.unload_repo(uuid).unwrap();
    assert!(state.repo(uuid).is_err(), "unload succeeds with only a flush active");
}

#[test]
fn test_unload_refused_during_a_coordinated_revert() {
    use metafolder_daemon::state::{AppState, RevertLock};

    let root = temp_dir("unload_revert");
    let state = AppState::new(common::settings());
    common::seed_config(&root);
    let uuid = state.init_repo(&root, None, None, false).unwrap();

    // Simulate an in-progress coordinated revert.
    *state.repo(uuid).unwrap().revert_lock.lock().unwrap() =
        Some(RevertLock { ops: vec![], log_context: None });

    // Unload is refused with a 409 while the revert holds the lock.
    let err = state.unload_repo(uuid).unwrap_err();
    assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
    // Still loaded.
    assert!(state.repo(uuid).is_ok());

    // Once the revert is over, unload succeeds.
    *state.repo(uuid).unwrap().revert_lock.lock().unwrap() = None;
    state.unload_repo(uuid).unwrap();
    assert!(state.repo(uuid).is_err());
}

// ── Storage backend (doc "How the storage backend was built") ─────────────

/// A repository initialised on the key-value backend says so in its config,
/// keeps its data under `internal/kv/` (no SQLite file), and reads it back
/// after a reload — the root metarecord and a write included.
#[test]
fn a_repository_on_the_kv_backend_reloads_its_data() {
    use metafolder_daemon::log::Writer;
    use metafolder_daemon::store::Rows;

    let root = temp_dir("kv_backend");
    let written = {
        common::seed_config(&root);
        let mut opened = repo::init_repository(root.path(), None, None, false).unwrap();
        assert_eq!(opened.config.storage, Storage::Kv);
        let mut w = Writer::begin(&mut opened.conn, None).unwrap();
        let made = w
            .create_metarecord(vec![metafolder_core::metarecord::Field::new(
                "note",
                Value::String("kept".into()),
            )])
            .unwrap();
        w.commit().unwrap();
        made.uuid
    };
    let meta = root.path().join(".metafolder");
    assert!(meta.join("internal/kv").is_dir());
    assert!(!meta.join("internal/db.sqlite").exists());

    let opened = repo::load_repository(RepoLocator::Root(root.path().to_path_buf())).unwrap();
    assert_eq!(opened.config.storage, Storage::Kv);
    let note = Rows::string_field(&opened.conn, written, "note").unwrap();
    assert_eq!(note.as_deref(), Some("kept"));
    assert_eq!(Rows::metarecord_count(&opened.conn).unwrap(), 2, "the root and the note");
}

/// The KV store's "one daemon per repository": a second load of a repository
/// that is open fails instead of sharing it.
#[test]
fn a_kv_repository_cannot_be_opened_twice() {
    let root = temp_dir("kv_lock");
    common::seed_config(&root);
    let opened = repo::init_repository(root.path(), None, None, false).unwrap();
    let second = repo::load_repository(RepoLocator::Root(root.path().to_path_buf()));
    assert!(second.is_err(), "a second opening must be refused");
    drop(opened);
    assert!(repo::load_repository(RepoLocator::Root(root.path().to_path_buf())).is_ok());
}

/// A repository written before the key-value store — its `config.json` names
/// no store, or SQLite — is refused with what to do about it, and its files
/// are left as they are.
#[test]
fn a_sqlite_repository_is_refused_at_load() {
    let root = temp_dir("sqlite_refused");
    common::seed_config(&root);
    let opened = repo::init_repository(root.path(), None, None, false).unwrap();
    let meta = opened.metafolder_dir.clone();
    drop(opened);
    for config in [
        |mut c: serde_json::Value| {
            c.as_object_mut().unwrap().remove("storage");
            c
        },
        |mut c: serde_json::Value| {
            c["storage"] = "sqlite".into();
            c
        },
    ] {
        let path = meta.join("config.json");
        let current: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let old = config(current.clone());
        std::fs::write(&path, old.to_string()).unwrap();
        let err = repo::load_repository(RepoLocator::Root(root.path().to_path_buf())).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("SQLite repository"), "{message}");
        assert!(message.contains("mf repo convert --to kv"), "{message}");
        assert_eq!(RepoConfig::read(&meta).unwrap().storage, Storage::Sqlite);
        std::fs::write(&path, current.to_string()).unwrap();
    }
    assert!(repo::load_repository(RepoLocator::Root(root.path().to_path_buf())).is_ok());
}

/// The `root` key of `config.json`, as written.
fn root_on_disk(metafolder: &std::path::Path) -> String {
    let raw = std::fs::read_to_string(metafolder.join("config.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json["root"].as_str().unwrap().to_string()
}

#[test]
fn test_standard_form_records_a_relative_root() {
    // The root is the directory holding `.metafolder/`: written as that, the
    // repository names no absolute path and can be moved as a whole.
    let root = temp_dir("relroot");
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    assert_eq!(
        opened.config.root,
        metafolder_core::fsentry::canonical(&root).unwrap(),
        "absolute in memory"
    );
    assert_eq!(root_on_disk(&root.join(".metafolder")), ".");
}

#[test]
fn test_external_form_records_an_absolute_root() {
    let root = temp_dir("absroot");
    let meta_parent = temp_dir("absroot_meta");
    let meta = meta_parent.join("meta");
    common::seed_config_at(&meta);
    drop(repo::init_repository(&root, Some(&meta), None, false).unwrap());
    assert_eq!(
        root_on_disk(&meta),
        metafolder_core::fsentry::canonical(&root).unwrap().to_str().unwrap()
    );
}

#[test]
fn test_a_moved_repository_loads_by_its_metafolder_too() {
    // Nothing tells this load where the root is but config.json: a relative
    // root follows the directory, where an absolute one stayed behind.
    let parent = temp_dir("moved_meta");
    let old = parent.join("before");
    std::fs::create_dir(&old).unwrap();
    common::seed_config(&old);
    drop(repo::init_repository(&old, None, None, false).unwrap());
    let new = parent.join("after");
    std::fs::rename(&old, &new).unwrap();

    let loaded = repo::load_repository(RepoLocator::Metafolder(new.join(".metafolder"))).unwrap();
    assert_eq!(loaded.config.root, metafolder_core::fsentry::canonical(&new).unwrap());
}

#[test]
fn test_a_relative_root_resolves_against_the_metafolders_parent() {
    // Hand-written in an external repository: `<base>/meta` next to
    // `<base>/data`, movable together.
    let base = temp_dir("relext");
    let data = base.join("data");
    std::fs::create_dir(&data).unwrap();
    let meta = base.join("meta");
    common::seed_config_at(&meta);
    drop(repo::init_repository(&data, Some(&meta), None, false).unwrap());
    let raw = std::fs::read_to_string(meta.join("config.json")).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json["root"] = "data".into();
    std::fs::write(meta.join("config.json"), json.to_string()).unwrap();

    let loaded = repo::load_repository(RepoLocator::Metafolder(meta.clone())).unwrap();
    assert_eq!(loaded.config.root, metafolder_core::fsentry::canonical(&data).unwrap());
    // Rewriting the config (a rename does) keeps what was written.
    loaded.config.write(&meta).unwrap();
    assert_eq!(root_on_disk(&meta), "data");
    drop(loaded);

    let moved = TempDir::new("metafolder_relext_moved");
    let there = moved.join("base");
    std::fs::rename(&*base, &there).unwrap();
    let loaded = repo::load_repository(RepoLocator::Metafolder(there.join("meta"))).unwrap();
    assert_eq!(
        loaded.config.root,
        metafolder_core::fsentry::canonical(&there.join("data")).unwrap()
    );
}

#[test]
fn test_a_stale_absolute_root_is_corrected_to_the_relative_one() {
    // A repository created before the relative root, then moved: the load by
    // root corrects config.json, and writes the form that needs no correcting.
    let parent = temp_dir("stale");
    let root = parent.join("repo");
    std::fs::create_dir(&root).unwrap();
    common::seed_config(&root);
    drop(repo::init_repository(&root, None, None, false).unwrap());
    let meta = root.join(".metafolder");
    let raw = std::fs::read_to_string(meta.join("config.json")).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json["root"] = "/somewhere/else".into();
    std::fs::write(meta.join("config.json"), json.to_string()).unwrap();

    let loaded = repo::load_repository(RepoLocator::Root(root.clone())).unwrap();
    assert_eq!(loaded.config.root, metafolder_core::fsentry::canonical(&root).unwrap());
    assert_eq!(root_on_disk(&meta), ".");
}

/// A test's store commits without an `fsync` (doc "Testing conventions"):
/// nobody needs it back after a crash, and the syncs were most of the time
/// the daemon's tests took. `tests_root` turns it on for the whole process.
#[test]
fn a_store_a_test_opens_commits_without_fsync() {
    let dir = temp_dir("unsynced");
    let store = metafolder_daemon::kvstore::KvStore::open(&dir).unwrap();
    assert!(!store.durable(), "a test's store syncs each commit");
}
