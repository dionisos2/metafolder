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

/// Whether a diagnostic since `since` announced, for `repo`, a gap in the
/// watcher's stream (it names the way back, `mf reconcile`).
fn gap_announced(repo: &RepoState, since: u64) -> bool {
    let repo = repo.uuid().as_simple().to_string();
    metafolder_daemon::diagnostics::read(since, 10_000).entries.iter().any(|e| {
        e.scope == "watcher"
            && e.repo.as_deref() == Some(&repo)
            && e.message.contains("mf reconcile")
    })
}

/// The paths of `paths` the store holds no record at.
fn untracked(repo: &RepoState, paths: &[String]) -> usize {
    paths.iter().filter(|p| resolve(repo, p).is_none()).count()
}

/// A burst the source may not keep up with — `ReadDirectoryChangesW`'s buffer
/// overflowing on a large copy, inotify's queue here — never loses changes
/// silently: either every file is recorded, or the gap is announced, and a
/// reconcile then closes it (doc "Watch sources and regimes"). Run by the
/// Windows CI, where the buffer is what the roadmap asks to see.
#[test]
#[ignore = "timing: may fail on a loaded machine, see the note Tests that fail under load"]
fn test_a_burst_the_tree_source_cannot_keep_up_with_is_never_lost_silently() {
    const DIRS: usize = 20;
    const FILES: usize = 1000;
    let (repo, root) = setup("burst");
    // What was there before (the repository's own files): tracked already.
    metafolder_daemon::reconcile::reconcile(&repo).unwrap();
    let since = metafolder_daemon::diagnostics::read(0, 0).next_since;
    let executor = executor::spawn(&repo, Duration::from_millis(25));
    let _handle = watcher::start_tree(&repo, executor.pinger()).unwrap();

    // As fast as the disk takes it: a large copy.
    let mut paths = Vec::with_capacity(DIRS * FILES);
    for d in 0..DIRS {
        std::fs::create_dir_all(root.join(format!("d{d}"))).unwrap();
        for f in 0..FILES {
            std::fs::write(root.join(format!("d{d}/f{f}")), b"x").unwrap();
            paths.push(format!("/d{d}/f{f}"));
        }
    }

    // Settled: everything recorded, or the gap announced and the executor
    // quiet (nothing recorded for a second).
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut last = usize::MAX;
    let announced = loop {
        let missing = untracked(&repo, &paths);
        if missing == 0 {
            break gap_announced(&repo, since);
        }
        if gap_announced(&repo, since) && missing == last {
            break true;
        }
        assert!(Instant::now() < deadline, "{missing} of {} never recorded", paths.len());
        last = missing;
        std::thread::sleep(Duration::from_secs(1));
    };
    let missing = untracked(&repo, &paths);
    eprintln!(
        "burst of {} files: {}, {missing} left to the reconcile",
        paths.len(),
        if announced { "the source lost events and said so" } else { "the source kept up" }
    );
    assert!(announced || missing == 0, "{missing} files lost, and nothing said");

    let result = metafolder_daemon::reconcile::reconcile(&repo).unwrap();
    assert_eq!(result.created, missing, "the reconcile closes the gap");
    assert_eq!(untracked(&repo, &paths), 0);
}
