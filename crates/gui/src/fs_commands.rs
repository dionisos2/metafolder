//! `metafolder.fs` backend: direct filesystem access for panel types
//! (doc "The metafolder API"). Not routed through the daemon.

use metafolder_core::metarecord::TreePath;
use metafolder_core::trash::{copy_path, move_path};
use serde::Serialize;
use std::ffi::OsStr;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::fs_path::{from_handle, is_escaped, to_handle};

#[derive(Serialize, Debug, PartialEq)]
pub struct DirEntry {
    /// The name as shown and typed: itself when it is text, its `%XX`
    /// escaped form otherwise. For display — never to act on.
    pub name: String,
    /// The handle: the exact bytes, in the wire form (`fs_path`).
    pub path: TreePath,
    pub is_dir: bool,
    /// The name holds bytes no text can represent, so what is shown is its
    /// escaped form and not literally what the disk says (doc "Tree names").
    /// The panel marks such a row.
    pub escaped: bool,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct StatInfo {
    pub path: TreePath,
    pub is_dir: bool,
    pub size: u64,
    /// Milliseconds since the Unix epoch.
    pub mtime: u64,
    /// How a panel shows the file — `image`, `gif`, `video`, `audio`,
    /// `document` — told from its first bytes (`file_kind`); `None` for a
    /// directory, and for anything else (text has no magic bytes).
    pub kind: Option<&'static str>,
}

#[tauri::command]
pub fn fs_read_dir(path: TreePath) -> Result<Vec<DirEntry>, String> {
    let dir = from_handle(&path);
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut listed = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        listed.push(DirEntry {
            // The name is shown escaped, so a name that no text can represent
            // is still shown and typeable; the path is the exact handle.
            name: to_handle(Path::new(&entry.file_name())).display().into_owned(),
            path: to_handle(&entry_path),
            is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
            // The name's own bytes: a folder that is not text holds names
            // that are.
            escaped: is_escaped(Path::new(&entry.file_name())),
        });
    }
    // By the name shown, then by bytes: two names can show alike.
    listed.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    Ok(listed)
}

/// The user's home directory, used as the default starting point for the
/// folder picker. Falls back to the filesystem root when `$HOME` is unset —
/// on Windows, which seldom sets it, to `%USERPROFILE%` first.
#[tauri::command]
pub fn fs_home_dir() -> TreePath {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| {
        if cfg!(windows) {
            std::env::var_os("USERPROFILE")
        } else {
            None
        }
    });
    home_dir_from(home.as_deref())
}

fn home_dir_from(home: Option<&OsStr>) -> TreePath {
    home.filter(|h| !h.is_empty())
        .map(|h| to_handle(Path::new(h)))
        .unwrap_or_else(|| TreePath::from("/"))
}

#[tauri::command]
pub fn fs_stat(path: TreePath) -> Result<StatInfo, String> {
    let metadata =
        std::fs::metadata(from_handle(&path)).map_err(|e| format!("cannot stat {path}: {e}"))?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let kind = crate::file_kind::detect(&from_handle(&path)).map(crate::file_kind::Kind::as_str);
    Ok(StatInfo { path, is_dir: metadata.is_dir(), size: metadata.len(), mtime, kind })
}

// ── Write operations (doc "file-manager panel") ────────────────────
//
// The file-manager panel edits the disk directly, the same way it reads it: the
// daemon is never involved. A tracked metarecord therefore goes stale until the
// watcher (`mf_watch = true` subtrees) or a reconcile catches up — deliberate,
// matching the panel's disk-only nature. None of these clobber an existing
// destination: the panel de-duplicates the target name before calling.

/// Whether a path already exists (following no symlink, so a dangling symlink
/// still counts as present — we must not silently overwrite it).
fn exists(path: &TreePath) -> bool {
    std::fs::symlink_metadata(from_handle(path)).is_ok()
}

/// Is there anything at `path` — the entry itself, a broken symlink included?
///
/// Distinct from `fs_stat`, which follows links on purpose (the file-manager
/// needs a link to a directory to *be* a directory so it can descend into it).
/// Asking "is it still there?" through `fs_stat` reported a broken symlink as
/// gone, which is how the orphan colouring came to flag files that are right
/// there — the daemon's own scan says the opposite (`orphans.rs`,
/// "a broken symlink still counts").
#[tauri::command]
pub fn fs_exists(path: TreePath) -> bool {
    exists(&path)
}

/// Refuses `path`, a path about to be created, when its last name is one
/// Windows cannot hold and this is Windows (doc "Platform"): created anyway,
/// it would reach a device, a stream of another file, or the name without
/// its trailing dot. The folders it goes in exist already, so only the last
/// name is new.
fn new_name(path: &Path) -> Result<(), String> {
    new_name_on(path, cfg!(windows))
}

/// [`new_name`], for Windows when `windows`: tested anywhere.
fn new_name_on(path: &Path, windows: bool) -> Result<(), String> {
    let Some(name) = path.file_name().filter(|_| windows) else { return Ok(()) };
    let bytes = metafolder_core::os_bytes::to_bytes(name);
    match metafolder_core::fsentry::windows_refusal(&bytes) {
        Some(why) => {
            Err(format!("{:?} cannot be a file name on Windows: it {why}", name.to_string_lossy()))
        }
        None => Ok(()),
    }
}

/// Creates a single new directory `path` (its parent must already exist).
/// Errors if it already exists.
#[tauri::command]
pub fn fs_mkdir(path: TreePath) -> Result<(), String> {
    new_name(&from_handle(&path))?;
    std::fs::create_dir(from_handle(&path))
        .map_err(|e| format!("cannot create directory {path}: {e}"))
}

/// Creates a new empty file `path`. Errors if it already exists (never
/// truncates an existing file).
#[tauri::command]
pub fn fs_create_file(path: TreePath) -> Result<(), String> {
    new_name(&from_handle(&path))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(from_handle(&path))
        .map(|_| ())
        .map_err(|e| format!("cannot create file {path}: {e}"))
}

/// Replaces the content of the existing file `path` with `text` (doc "Editing a
/// text file"). In place, and not by a rename over it: the watcher reads a rename
/// onto a tracked path as that file destroyed, and would orphan its metarecord; a
/// write keeps the inode, so also the permissions, the hard links and a symlink.
#[tauri::command]
pub fn fs_write_text(path: TreePath, text: String) -> Result<(), String> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(from_handle(&path))
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| format!("cannot write {path}: {e}"))
}

/// Moves/renames `from` to `to` (cross-filesystem safe). Refuses to overwrite an
/// existing `to`.
#[tauri::command]
pub fn fs_move(from: TreePath, to: TreePath) -> Result<(), String> {
    new_name(&from_handle(&to))?;
    if exists(&to) {
        return Err(format!("{to} already exists"));
    }
    move_path(&from_handle(&from), &from_handle(&to))
        .map_err(|e| format!("cannot move {from} to {to}: {e}"))
}

/// Copies `from` (a file or a whole directory) to `to`, leaving the source in
/// place. Refuses to overwrite an existing `to`.
#[tauri::command]
pub fn fs_copy(from: TreePath, to: TreePath) -> Result<(), String> {
    new_name(&from_handle(&to))?;
    if exists(&to) {
        return Err(format!("{to} already exists"));
    }
    copy_path(&from_handle(&from), &from_handle(&to))
        .map_err(|e| format!("cannot copy {from} to {to}: {e}"))
}

/// Permanently deletes `path` (a file, symlink, or whole directory). The
/// file-manager only reaches this when no repository is active; with a repo the
/// panel routes deletions through the trash instead.
#[tauri::command]
pub fn fs_delete(path: TreePath) -> Result<(), String> {
    let target = from_handle(&path);
    let is_dir = std::fs::symlink_metadata(&target)
        .map_err(|e| format!("cannot stat {path}: {e}"))?
        .file_type()
        .is_dir();
    let result =
        if is_dir { std::fs::remove_dir_all(&target) } else { std::fs::remove_file(&target) };
    result.map_err(|e| format!("cannot delete {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_dir_lists_sorted_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("a-dir")).unwrap();

        let entries = fs_read_dir(to_handle(dir.path())).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a-dir");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "b.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].path, to_handle(&dir.path().join("b.txt")));
    }

    #[test]
    fn test_read_dir_unknown_path_errors() {
        assert!(fs_read_dir("/definitely/not/here".into()).is_err());
    }

    #[test]
    fn test_stat_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.bin");
        std::fs::write(&file, [0u8; 5]).unwrap();

        let info = fs_stat(to_handle(&file)).unwrap();
        assert!(!info.is_dir);
        assert_eq!(info.size, 5);
        assert!(info.mtime > 0);

        let dir_info = fs_stat(to_handle(dir.path())).unwrap();
        assert!(dir_info.is_dir);
    }

    /// The kind is the content's (doc "GUI file endpoints"): a name says nothing.
    #[test]
    fn test_stat_tells_the_kind_from_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let stat = |name: &str, bytes: &[u8]| {
            let file = dir.path().join(name);
            std::fs::write(&file, bytes).unwrap();
            fs_stat(to_handle(&file)).unwrap().kind
        };
        assert_eq!(stat("report.bin", b"%PDF-1.4\n"), Some("document"));
        assert_eq!(stat("main.ts", b"export const answer = 42;\n"), None);
        assert_eq!(stat("anim", b"GIF89a\x01\x00\x01\x00"), Some("gif"));
        assert_eq!(fs_stat(to_handle(dir.path())).unwrap().kind, None);
    }

    #[test]
    fn test_stat_unknown_path_errors() {
        assert!(fs_stat("/definitely/not/here".into()).is_err());
    }

    #[test]
    fn test_home_dir_from_env() {
        assert_eq!(home_dir_from(Some(OsStr::new("/home/alice"))), "/home/alice");
    }

    #[test]
    fn test_home_dir_falls_back_to_root() {
        assert_eq!(home_dir_from(None), "/");
        assert_eq!(home_dir_from(Some(OsStr::new(""))), "/");
    }

    fn p(base: &Path, name: &str) -> std::path::PathBuf {
        base.join(name)
    }

    #[test]
    fn test_mkdir_creates_and_refuses_existing() {
        let dir = tempfile::tempdir().unwrap();
        let sub = p(dir.path(), "new-dir");
        fs_mkdir(to_handle(&sub)).unwrap();
        assert!(Path::new(&sub).is_dir());
        // A second time is an error (never silently succeeds on an existing dir).
        assert!(fs_mkdir(to_handle(&sub)).is_err());
    }

    #[test]
    fn test_mkdir_missing_parent_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(fs_mkdir(to_handle(&p(dir.path(), "no/such/parent"))).is_err());
    }

    #[test]
    fn test_create_file_creates_empty_and_refuses_existing() {
        let dir = tempfile::tempdir().unwrap();
        let file = p(dir.path(), "note.txt");
        fs_create_file(to_handle(&file)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap().len(), 0);
        // Must never truncate an existing file.
        std::fs::write(&file, b"keep").unwrap();
        assert!(fs_create_file(to_handle(&file)).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    }

    /// A new name Windows cannot hold is refused there before anything is
    /// written — `notes:old` would land in a stream of `notes`, `CON` on the
    /// console — and taken as it is elsewhere.
    #[test]
    fn test_a_new_name_windows_cannot_hold_is_refused_there() {
        for bad in ["/d/CON", "/d/notes:old.txt", "/d/draft.", "/d/a?b"] {
            let err = new_name_on(Path::new(bad), true).unwrap_err();
            assert!(err.contains("Windows"), "{err}");
            assert_eq!(new_name_on(Path::new(bad), false), Ok(()));
        }
        assert_eq!(new_name_on(Path::new("/d/song.mp3"), true), Ok(()));
        // Only the new name: the folders it goes in exist already.
        assert_eq!(new_name_on(Path::new("/CON./song.mp3"), true), Ok(()));
    }

    #[test]
    fn test_move_renames_and_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let from = p(dir.path(), "a.txt");
        let to = p(dir.path(), "b.txt");
        std::fs::write(&from, b"x").unwrap();
        fs_move(to_handle(&from), to_handle(&to)).unwrap();
        assert!(!Path::new(&from).exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"x");

        // A destination that already exists is refused, source left intact.
        let other = p(dir.path(), "c.txt");
        std::fs::write(&other, b"y").unwrap();
        assert!(fs_move(to_handle(&other), to_handle(&to)).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"y");
        assert_eq!(std::fs::read(&to).unwrap(), b"x");
    }

    #[test]
    fn test_copy_file_and_dir_leaves_source() {
        let dir = tempfile::tempdir().unwrap();
        let from = p(dir.path(), "src.txt");
        let to = p(dir.path(), "dst.txt");
        std::fs::write(&from, b"data").unwrap();
        fs_copy(to_handle(&from), to_handle(&to)).unwrap();
        assert_eq!(std::fs::read(&from).unwrap(), b"data");
        assert_eq!(std::fs::read(&to).unwrap(), b"data");
        // Refuses to overwrite.
        assert!(fs_copy(to_handle(&from), to_handle(&to)).is_err());

        // A whole directory tree is copied recursively.
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("inner.txt"), b"deep").unwrap();
        let tree_copy = p(dir.path(), "tree-copy");
        fs_copy(to_handle(&tree), to_handle(&tree_copy)).unwrap();
        assert_eq!(std::fs::read(Path::new(&tree_copy).join("inner.txt")).unwrap(), b"deep");
        assert!(tree.join("inner.txt").exists()); // source kept
    }

    #[test]
    fn test_delete_file_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = p(dir.path(), "gone.txt");
        std::fs::write(&file, b"x").unwrap();
        fs_delete(to_handle(&file)).unwrap();
        assert!(!Path::new(&file).exists());

        let tree = dir.path().join("d");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("c.txt"), b"x").unwrap();
        fs_delete(to_handle(&tree)).unwrap();
        assert!(!tree.exists());

        assert!(fs_delete(to_handle(&p(dir.path(), "nope"))).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn write_text_replaces_the_content_in_place() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "a longer content").unwrap();
        let inode = std::fs::metadata(&file).unwrap().ino();
        fs_write_text(to_handle(&file), "short".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "short");
        // Same file: a rename over it would orphan its metarecord (doc "Editing
        // a text file").
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), inode);
    }

    #[test]
    #[cfg(unix)]
    fn write_text_goes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        let link = dir.path().join("l.txt");
        std::fs::write(&file, "old").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        fs_write_text(to_handle(&link), "new".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn write_text_never_creates_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gone.txt");
        assert!(fs_write_text(to_handle(&file), "x".into()).is_err());
        assert!(!file.exists());
    }

    /// `fs_stat` follows the link and fails; `fs_exists` answers about the entry.
    #[cfg(unix)]
    #[test]
    fn test_exists_sees_a_broken_symlink_that_stat_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        let link = to_handle(&link);

        assert!(fs_exists(link.clone()), "the link itself is on disk");
        assert!(fs_stat(link.clone()).is_err(), "…while stat follows it to nothing");
    }

    /// Only a name that is not text is marked, not every name of a folder
    /// whose own name is not.
    #[cfg(unix)]
    #[test]
    fn test_only_the_name_marks_a_row() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("plain.txt"), b"x").unwrap();
        let entries = fs_read_dir(to_handle(&folder)).unwrap();
        let listed: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.escaped)).collect();
        assert_eq!(listed, [("plain.txt", false)]);
    }

    /// A name that is not text is listed with its exact handle, and acting on
    /// it reaches that file — not a sibling really named like its escape.
    #[cfg(unix)]
    #[test]
    fn test_a_name_that_is_not_text_is_acted_on_at_its_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(OsStr::from_bytes(b"caf\xe9.txt"));
        let literal = dir.path().join("caf%E9.txt");
        std::fs::write(&raw, b"raw").unwrap();
        std::fs::write(&literal, b"literal").unwrap();

        let entries = fs_read_dir(to_handle(dir.path())).unwrap();
        let listed: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.escaped)).collect();
        assert_eq!(listed, [("caf%E9.txt", false), ("caf%E9.txt", true)], "both shown alike");
        let handle = entries.iter().find(|e| e.escaped).unwrap().path.clone();
        fs_move(handle, to_handle(&p(dir.path(), "renamed.txt"))).unwrap();
        assert_eq!(std::fs::read(dir.path().join("renamed.txt")).unwrap(), b"raw");
        assert_eq!(std::fs::read(&literal).unwrap(), b"literal", "the sibling untouched");
    }
}
