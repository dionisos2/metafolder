//! Paths past Windows' `MAX_PATH` (260 characters), on every platform (doc
//! "Platform", "Long paths"): `std` adds the `\\?\` prefix such a path needs,
//! so a file that deep is tracked, watched, moved and trashed like any other;
//! only LMDB opens its files without it, so a store's path is held under the
//! limit on Windows — opened just below it, refused past it, saying why.

use std::path::{Path, PathBuf};

mod common;
use common::journey::{journey_repo, reconcile_agrees, settle_on};
use common::{Regime, TempDir};

/// Six folders of 50 characters: 306 beneath the root, past `MAX_PATH`
/// wherever the root is.
fn deep_folders() -> Vec<String> {
    (0..6).map(|i| format!("{i}{}", "d".repeat(49))).collect()
}

/// Every path from the root down to `file` in the deep folders, as the
/// tracked paths read them.
fn chain(file: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut rel = String::new();
    for folder in deep_folders() {
        rel = if rel.is_empty() { folder } else { format!("{rel}/{folder}") };
        out.push(rel.clone());
    }
    out.push(format!("{rel}/{file}"));
    out
}

fn deep_dir(root: &Path) -> PathBuf {
    deep_folders().iter().fold(root.to_path_buf(), |p, f| p.join(f))
}

#[test]
fn a_file_past_max_path_is_tracked_watched_and_moved() {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
        let (app, repo, root) = journey_repo("long", Regime::Inotify).await;
        let deep = deep_dir(&root);
        assert!(deep.join("notes.txt").as_os_str().len() > 260, "past MAX_PATH");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("notes.txt"), b"x").unwrap();

        let expected = chain("notes.txt");
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        settle_on(&app, &repo, &expected).await;
        reconcile_agrees(&app, &repo, "a file past MAX_PATH").await;

        std::fs::rename(deep.join("notes.txt"), deep.join("renamed.txt")).unwrap();
        let moved = chain("renamed.txt");
        let moved: Vec<&str> = moved.iter().map(String::as_str).collect();
        settle_on(&app, &repo, &moved).await;
        reconcile_agrees(&app, &repo, "renamed past MAX_PATH").await;
    });
}

#[test]
fn a_file_past_max_path_goes_to_the_repository_trash_and_back() {
    use metafolder_core::trash::{Reason, TrashDir};
    let root = TempDir::new("long_trash");
    let deep = deep_dir(&root);
    std::fs::create_dir_all(&deep).unwrap();
    let file = deep.join("notes.txt");
    std::fs::write(&file, b"x").unwrap();

    let trash = TrashDir::new(root.join("trash"));
    let entry = trash.trash_path(&file, Reason::Manual, None, None, None).unwrap();
    assert!(!file.exists(), "moved into the trash");
    assert_eq!(trash.restore(&entry.id).unwrap(), file);
    assert_eq!(std::fs::read(&file).unwrap(), b"x");
}

/// LMDB opens `lock.mdb` and `data.mdb` without the prefix: their path must
/// stay under 260 units, the NUL included. Measured at the limit itself, on
/// the real library, so the bound `kvstore::open_env` enforces is the one
/// Windows has.
#[cfg(windows)]
#[test]
fn a_store_opens_just_under_max_path_and_is_refused_past_it() {
    use metafolder_daemon::repo;
    let base = metafolder_core::fsentry::canonical(&TempDir::new("long_store")).unwrap();
    // The root whose `…\.metafolder\internal\kv\lock.mdb` is `units` long:
    // `base`, a separator, the root's name, then the store's own path (all
    // ASCII here, a byte a unit).
    let root_for = |units: usize| {
        let fixed =
            base.as_os_str().len() + 1 + r"\.metafolder\internal\kv".len() + r"\lock.mdb".len();
        base.join("r".repeat(units - fixed))
    };

    let under = root_for(259);
    std::fs::create_dir_all(&under).unwrap();
    common::seed_config(&under);
    let opened = repo::init_repository(&under, None, None, false);
    assert!(opened.is_ok(), "259 units: {:?}", opened.err());
    drop(opened);

    let past = root_for(260);
    std::fs::create_dir_all(&past).unwrap();
    common::seed_config(&past);
    let err = repo::init_repository(&past, None, None, false).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("LMDB opens none"), "{text}");
}
