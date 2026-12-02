//! The tree source (doc "Watch sources and regimes"): `notify` watching the
//! root recursively — one registration for the whole tree, the coverage
//! regime. It is the source off Linux (ReadDirectoryChangesW, FSEvents); on
//! Linux notify does it with inotify, which is what lets it be tested here.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use metafolder_core::metarecord::{Field, Value};
use metafolder_daemon::executor;
use metafolder_daemon::log::Writer;
use metafolder_daemon::repo;
use metafolder_daemon::state::RepoState;
use metafolder_daemon::watcher::{self, Regime};
use uuid::Uuid;

mod common;
use common::TempDir;

/// A repository with tracking enabled on the root.
fn setup(name: &str) -> (Arc<RepoState>, TempDir) {
    let root = TempDir::new(&format!("wtree_{name}"));
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    let repo_state = Arc::new(RepoState::from_opened_with(opened, &common::settings()));
    {
        let mut conn = repo_state.conn.lock().unwrap();
        let root_uuid =
            metafolder_daemon::store::Rows::child_by_bytes(&*conn, "mfr_path", None, b"")
                .unwrap()
                .unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.set_field(root_uuid, "mf_watch", Value::Bool(true)).unwrap();
        w.commit().unwrap();
    }
    (repo_state, root)
}

fn write_file(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel.trim_start_matches('/'));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
}

fn resolve(repo: &RepoState, path: &str) -> Option<Uuid> {
    let conn = repo.conn.lock().unwrap();
    let cache = repo.tree();
    cache.resolve_path(&conn, "mfr_path", path).unwrap()
}

/// Waits for `cond`, so a test reads as its outcome and not as its timing.
fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for: {what}");
}

/// Gives `rel` a metarecord carrying `mfr_watch_exceeded = true`.
fn mark_exceeded(repo: &RepoState, rel: &str) {
    let mut conn = repo.conn.lock().unwrap();
    let cache = repo.tree();
    let parent = cache.resolve_path(&conn, "mfr_path", "").unwrap().expect("the root");
    let name = rel.trim_start_matches('/');
    let mut w = Writer::begin(&mut conn, None).unwrap();
    let created = w
        .create_metarecord(vec![
            Field::new("mfr_path", Value::TreeRef { parent: Some(parent), name: name.into() }),
            Field::new("mfr_type", Value::String("dir".into())),
        ])
        .unwrap();
    w.set_field(created.uuid, "mfr_watch_exceeded", Value::Bool(true)).unwrap();
    w.commit().unwrap();
}

#[test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
fn test_the_tree_source_covers_the_whole_tree_as_it_grows() {
    let (repo, root) = setup("grows");
    let executor = executor::spawn(&repo, Duration::from_millis(25));
    let handle = watcher::start_tree(&repo, executor.pinger()).unwrap();
    assert_eq!(handle.regime(), Regime::Coverage, "one registration, no budget");
    assert_eq!(handle.watched(), 0, "no directory is watched one by one");

    // A directory made after the start is covered, without a placement.
    write_file(&root, "new/deeper/x", b"x");
    wait_for("a file in a new directory to be recorded", || {
        resolve(&repo, "/new/deeper/x").is_some()
    });
}

#[test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
fn test_a_rename_under_the_tree_source_keeps_its_metarecord() {
    let (repo, root) = setup("rename");
    let executor = executor::spawn(&repo, Duration::from_millis(25));
    let _handle = watcher::start_tree(&repo, executor.pinger()).unwrap();
    write_file(&root, "a.txt", b"a");
    wait_for("the file to be recorded", || resolve(&repo, "/a.txt").is_some());
    let before = resolve(&repo, "/a.txt").unwrap();

    std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
    wait_for("the rename to land", || resolve(&repo, "/b.txt").is_some());
    assert_eq!(resolve(&repo, "/b.txt"), Some(before), "the same metarecord");
    assert_eq!(resolve(&repo, "/a.txt"), None);
}

#[test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
fn test_an_excluded_subtree_is_not_recorded_under_the_tree_source() {
    let (repo, root) = setup("excluded");
    std::fs::create_dir_all(root.join("dir")).unwrap();
    mark_exceeded(&repo, "/dir");
    let executor = executor::spawn(&repo, Duration::from_millis(25));
    let _handle = watcher::start_tree(&repo, executor.pinger()).unwrap();

    write_file(&root, "dir/hidden", b"h");
    write_file(&root, "seen", b"s");
    wait_for("the visible file to be recorded", || resolve(&repo, "/seen").is_some());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(resolve(&repo, "/dir/hidden"), None, "nothing under the excluded subtree");
}
