//! The desktop's trash (doc "Trash"): a path no repository holds goes to the
//! trash of the freedesktop.org specification, where any file manager restores
//! it. A test binary of its own: one test points `XDG_DATA_HOME` somewhere
//! disposable, and the environment is the process's.

mod common;

use common::TempDir;

#[test]
fn a_path_outside_any_repository_goes_to_the_desktop_trash() {
    let data = TempDir::new("desktop_trash_data");
    let files = TempDir::new("desktop_trash_files");
    // SAFETY: the only test of this binary that reads or writes the environment.
    unsafe { std::env::set_var("XDG_DATA_HOME", data.path()) };

    let file = files.join("notes.txt");
    std::fs::write(&file, b"x").unwrap();
    let name = metafolder_gui::trash::trash_to_desktop(&file).unwrap();

    assert_eq!(name, "notes.txt");
    assert!(!file.exists(), "the file left its folder");
    // The freedesktop.org trash; Windows has its recycle bin, macOS its Trash.
    if cfg!(not(all(unix, not(target_os = "macos")))) {
        return;
    }
    let trash = data.join("Trash");
    assert_eq!(std::fs::read(trash.join("files/notes.txt")).unwrap(), b"x");
    let info = std::fs::read_to_string(trash.join("info/notes.txt.trashinfo")).unwrap();
    assert!(info.contains("Path=") && info.contains("DeletionDate="), "{info}");
}

/// The Recycle Bin is reached through the Shell, which may refuse a path past
/// `MAX_PATH` — read in the `trash` crate's code — or take it, as on the
/// Windows CI's runner (December 2026). Either way the file is never lost: it
/// goes to the Recycle Bin and leaves its folder, or it is refused, with an
/// error, and stays where it is (doc "The desktop trash").
#[cfg(windows)]
#[test]
fn a_file_past_max_path_goes_to_the_recycle_bin_or_is_kept() {
    let files = TempDir::new("desktop_trash_long");
    let deep = (0..6).fold(files.to_path_buf(), |p, i| p.join(format!("{i}{}", "d".repeat(49))));
    std::fs::create_dir_all(&deep).unwrap();
    let file = deep.join("notes.txt");
    std::fs::write(&file, b"x").unwrap();
    assert!(file.as_os_str().len() > 260, "past MAX_PATH");

    match metafolder_gui::trash::trash_to_desktop(&file) {
        Ok(name) => {
            assert_eq!(name, "notes.txt");
            assert!(!file.exists(), "taken by the Recycle Bin, the file left its folder");
        }
        Err(_) => assert_eq!(std::fs::read(&file).unwrap(), b"x", "refused, the file stays"),
    }
}

#[test]
fn only_a_path_under_the_root_is_the_repository_s() {
    use metafolder_gui::trash::in_repository;
    use std::path::Path;
    let root = Path::new("/data/music");
    assert!(in_repository(root, Path::new("/data/music/a.mp3")));
    assert!(in_repository(root, Path::new("/data/music")));
    assert!(!in_repository(root, Path::new("/data/musicals/a.mp3")));
    assert!(!in_repository(root, Path::new("/home/me/a.txt")));
}
