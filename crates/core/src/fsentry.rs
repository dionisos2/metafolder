//! Asking about a filesystem entry *itself*, never about what a symlink there
//! resolves to.
//!
//! `Path::exists()` and `Path::is_dir()` follow links. That is the wrong
//! question everywhere metafolder decides "is this still here?" or "can I move
//! something onto it?", because a **broken symlink** is a perfectly ordinary
//! tracked file: the reconcile walk stats with `symlink_metadata` and records it
//! (target and all), the watcher sees it, the user can move it and lose it.
//! Asking `exists()` made a file that is right there read as absent — which
//! variously reported it as an orphan, skipped its re-stat, left it behind on a
//! revert, and let a rename destroy it instead of trashing it first.
//!
//! These two functions are the vocabulary for that question, so the mistake has
//! one obvious thing to be replaced with.

use std::path::Path;

/// Is there something at `path` — `path` itself, a broken symlink included?
pub fn path_present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Is `path` itself a directory? A symlink pointing at one is **not**: it can be
/// renamed over and trashed like any other single entry, which is the
/// distinction its callers act on.
pub fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

/// Whether the entry at `path`, of type `file_type` (read without following
/// it), is a directory to walk into: a directory, or a folder a volume is
/// mounted in — which std, on Windows, reports as a link, being a reparse
/// point as a junction is (doc "Mount point detection"). A link to a
/// directory is not: it is an entry of its own.
pub fn is_dir_entry(path: &Path, file_type: std::fs::FileType) -> bool {
    file_type.is_dir() || (file_type.is_symlink() && volume_folder(path))
}

/// Whether a volume is mounted in the folder `path` right now, as Windows
/// mounts one (`mountvol`, Disk Management): a reparse point a junction
/// resembles, told apart by the volume it names. Elsewhere `false`: a Unix
/// mount point is an ordinary directory, found by the mount table (the
/// daemon's `mount` module).
pub fn volume_folder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        volume_name(path).is_some()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// The name (`\\?\Volume{…}\`) of the volume mounted in the folder `path`,
/// `None` when none is (a junction, an ordinary folder, nothing there).
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn volume_name(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    // The folder, as the API wants it: backslashes, one at the end.
    let mut wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| if c == u16::from(b'/') { u16::from(b'\\') } else { c })
        .collect();
    if wide.last() != Some(&u16::from(b'\\')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    // `\\?\Volume{GUID}\` is 49 characters; MAX_PATH as the documentation asks.
    let mut name = [0u16; 260];
    // SAFETY: a NUL-terminated string and a buffer of the length given, both
    // alive for the call.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(wide.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    };
    if ok == 0 {
        return None;
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]))
}

/// The absolute, canonical path of the entry `path` names: its directory
/// resolved, its own name kept. `canonicalize` would follow a symlink there and
/// name its target — the wrong file to trash, record or look up, the link being
/// an ordinary tracked entry. A broken link is found; nothing at `path` is an
/// error. A path ending in `..` (or the root) names no single entry to keep
/// and is canonicalised whole.
pub fn entry_path(path: &Path) -> std::io::Result<std::path::PathBuf> {
    std::fs::symlink_metadata(path)?;
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
            Ok(canonical(parent)?.join(name))
        }
        _ => canonical(path),
    }
}

/// `path`, canonicalised: absolute, links and `..` resolved. On Windows
/// `canonicalize` gives the verbatim form (`\\?\C:\…`), which surprises a user
/// and some programs: it is written the ordinary way (`C:\…`) whenever that
/// names the same file (doc "Platform"). Elsewhere it is `canonicalize`.
pub fn canonical(path: &Path) -> std::io::Result<std::path::PathBuf> {
    let resolved = path.canonicalize()?;
    #[cfg(windows)]
    if let Some(plain) = resolved.to_str().and_then(simplify_verbatim) {
        return Ok(std::path::PathBuf::from(plain));
    }
    Ok(resolved)
}

/// The ordinary form of a verbatim Windows path, or `None` when `path` is not
/// verbatim or the ordinary form would name another file — or none: past
/// `MAX_PATH`, holding a reserved device name (`CON`, `NUL.txt`), a name
/// ending in a dot or a space (dropped), a `/` (a separator) or a `.`/`..`
/// (resolved), or on a volume with no drive letter. Pure, so tested anywhere.
#[cfg(any(windows, test))]
pub(crate) fn simplify_verbatim(path: &str) -> Option<String> {
    const MAX_PATH: usize = 260;
    let plain = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        let rest = path.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        if !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':') {
            return None;
        }
        rest.to_string()
    };
    // MAX_PATH counts the terminating NUL.
    if plain.encode_utf16().count() >= MAX_PATH || plain.contains('/') {
        return None;
    }
    let ordinary = plain.split('\\').skip(1).filter(|n| !n.is_empty()).all(|name| {
        name != "." && name != ".." && !name.ends_with(['.', ' ']) && !is_device_name(name)
    });
    ordinary.then_some(plain)
}

/// `root` joined with `rel`, a repository-relative path as `resolve-tree`
/// returns it (leading `/` optional), or `None` when one of its pieces is not a
/// path component — empty, `.`, `..`, or holding a NUL — so the result can
/// never step outside `root`. The daemon refuses such names (doc "Tree
/// names"); this is the clients' own guard, for a store written before it did.
pub fn join_rel(root: &Path, rel: &str) -> Option<std::path::PathBuf> {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() {
        return Some(root.to_path_buf());
    }
    let mut out = root.to_path_buf();
    for piece in rel.split('/') {
        if !crate::metarecord::TreeName::from(piece).is_component(false) {
            return None;
        }
        out.push(piece);
    }
    Some(out)
}

/// [`join_rel`] for a path held as its exact bytes, as the daemon gives one
/// (doc "Tree names"): `root` joined with each name of `rel` — never through
/// a displayed text, which names no file when a name is not UTF-8. The error
/// says why: a name that is no path component, or, on Windows, one it cannot
/// hold ([`windows_refusal`]) — a sync, a revert, a restore fail there rather
/// than write to a device, a stream or another file.
pub fn join_tree(
    root: &Path,
    rel: &crate::metarecord::TreePath,
) -> Result<std::path::PathBuf, String> {
    join_tree_on(root, rel, cfg!(windows))
}

/// [`join_tree`] without the names only Windows refuses.
fn join_tree_any(
    root: &Path,
    rel: &crate::metarecord::TreePath,
) -> Result<std::path::PathBuf, String> {
    let mut out = root.to_path_buf();
    for (i, name) in rel.names().iter().enumerate() {
        if i == 0 && name.is_empty() {
            continue; // the filesystem forest's root, named ""
        }
        if !name.is_component(false) {
            return Err(format!("{:?} is not a path under the root", rel.display()));
        }
        out.push(crate::metarecord::TreePath::from_bytes(name.as_bytes().to_vec()).to_path_buf());
    }
    Ok(out)
}

/// Whether Windows reserves `name` for a device — `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`–`COM9`, `LPT1`–`LPT9` (the superscripts `¹²³` too), in any case and
/// with any extension: `NUL.txt` opens the device, not a file.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    let port = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "\u{b9}"
                    | "\u{b2}"
                    | "\u{b3}"
            )
        })
    };
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || port("COM") || port("LPT")
}

/// Why Windows cannot hold `name` (one path component, at its bytes) as a
/// file name, or `None` when it can. Opened there anyway, such a name reaches
/// something else: a device (`CON`, `NUL.txt`), a stream of another file
/// (`a:b`), the name without its trailing dot or space, a separator (`\\`).
/// The bytes of a Windows name are WTF-8 ([`crate::os_bytes`]), so bytes that
/// are not — a latin-1 name — name no file there. Pure, so tested anywhere.
pub fn windows_refusal(name: &[u8]) -> Option<String> {
    let Some(units) = crate::os_bytes::wide_from_wtf8(name) else {
        return Some("holds bytes that are not text".into());
    };
    if let Some(&unit) = units.iter().find(|u| **u < 0x20) {
        return Some(format!("holds a control character (U+{unit:04X})"));
    }
    if let Some(c) = units.iter().find_map(|u| {
        char::from_u32(u32::from(*u))
            .filter(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
    }) {
        return Some(format!("holds {c:?}"));
    }
    match units.last() {
        Some(0x2E) => return Some("ends with a dot".into()),
        Some(0x20) => return Some("ends with a space".into()),
        _ => {}
    }
    // A device name is ASCII: an unpaired surrogate is never one.
    if std::str::from_utf8(name).is_ok_and(is_device_name) {
        return Some("is a device name".into());
    }
    None
}

/// [`join_tree`], refusing the names Windows cannot hold when `windows`.
pub(crate) fn join_tree_on(
    root: &Path,
    rel: &crate::metarecord::TreePath,
    windows: bool,
) -> Result<std::path::PathBuf, String> {
    if windows {
        for name in rel.names() {
            if let Some(why) = windows_refusal(name.as_bytes()).filter(|_| !name.is_empty()) {
                return Err(format!(
                    "{:?} cannot be a file on Windows: {:?} {why}",
                    rel.display(),
                    name.display()
                ));
            }
        }
    }
    join_tree_any(root, rel)
}

/// The inverse of [`join_tree`]: the repository path of `abs` under `root`
/// (`/a/b`, `""` for the root itself) as its exact bytes, or `None` when `abs`
/// is not under `root`. Both must be in the same form (canonical, or neither).
pub fn tree_path_under(root: &Path, abs: &Path) -> Option<crate::metarecord::TreePath> {
    let rel = abs.strip_prefix(root).ok()?;
    let mut bytes = Vec::new();
    for component in rel.components() {
        if let std::path::Component::Normal(name) = component {
            bytes.push(b'/');
            bytes.extend_from_slice(
                crate::metarecord::TreePath::from_path(Path::new(name)).as_bytes(),
            );
        }
    }
    Some(crate::metarecord::TreePath::from_bytes(bytes))
}

#[cfg(test)]
mod tests {

    /// A verbatim path is written the ordinary way when that names the same
    /// file (doc "Platform"); otherwise it stays as it is.
    #[test]
    fn a_verbatim_path_is_simplified_only_when_that_changes_nothing() {
        use super::simplify_verbatim as s;
        assert_eq!(s(r"\\?\C:\Users\u\Music").as_deref(), Some(r"C:\Users\u\Music"));
        assert_eq!(s(r"\\?\C:\").as_deref(), Some(r"C:\"));
        assert_eq!(s(r"\\?\UNC\nas\share\a").as_deref(), Some(r"\\nas\share\a"));
        // Not verbatim: nothing to do.
        assert_eq!(s(r"C:\Users"), None);
        // Kept verbatim: what the ordinary form would read otherwise.
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(s(&long), None, "past MAX_PATH");
        assert_eq!(s(r"\\?\C:\dir\CON"), None, "a reserved name");
        assert_eq!(s(r"\\?\C:\dir\nul.txt"), None, "a reserved name with an extension");
        assert_eq!(s(r"\\?\C:\dir\trailing."), None, "a trailing dot is dropped");
        assert_eq!(s(r"\\?\C:\dir\trailing "), None, "so is a trailing space");
        assert_eq!(s(r"\\?\C:\a/b"), None, "a slash is a separator");
        assert_eq!(s(r"\\?\C:\a\..\b"), None, "a dot-dot is resolved");
        assert_eq!(s(r"\\?\Volume{0b1c}\a"), None, "no drive letter to write");
        // A name merely starting like a reserved one is ordinary.
        assert_eq!(s(r"\\?\C:\console").as_deref(), Some(r"C:\console"));
    }
    use super::*;

    fn tmp() -> std::path::PathBuf {
        let p = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-fsentry-{}", uuid::Uuid::new_v4().as_simple()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn entry_path_names_a_link_not_its_target() {
        let dir = super::canonical(&tmp()).unwrap();
        std::fs::write(dir.join("target"), b"x").unwrap();
        std::os::unix::fs::symlink("target", dir.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", dir.join("broken")).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("sub/up")).unwrap();

        assert_eq!(entry_path(&dir.join("link")).unwrap(), dir.join("link"));
        assert_eq!(entry_path(&dir.join("broken")).unwrap(), dir.join("broken"));
        // A link in the directory part is resolved: only the last name is kept.
        assert_eq!(entry_path(&dir.join("sub/up/link")).unwrap(), dir.join("link"));
        assert_eq!(entry_path(&dir.join("sub/..")).unwrap(), dir);
        assert_eq!(entry_path(&dir.join("sub/.")).unwrap(), dir.join("sub"));
        assert!(entry_path(&dir.join("missing")).is_err());
        assert!(entry_path(&dir.join("broken/x")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory is one to walk into; a file, and a link to a directory,
    /// are not; an ordinary folder holds no volume (doc "Mount point
    /// detection"). The positive side — a volume mounted in a folder, which
    /// std reports as a link on Windows — is `mount_volumes.rs`'s.
    #[test]
    fn only_a_directory_or_a_volume_folder_is_walked_into() {
        let dir = tmp();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        let ft = |name: &str| std::fs::symlink_metadata(dir.join(name)).unwrap().file_type();
        assert!(is_dir_entry(&dir.join("sub"), ft("sub")));
        assert!(!is_dir_entry(&dir.join("file"), ft("file")));
        assert!(!volume_folder(&dir.join("sub")));
        assert!(!volume_folder(&dir.join("file")));
        assert!(!volume_folder(&dir.join("missing")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("sub"), dir.join("link")).unwrap();
            assert!(!is_dir_entry(&dir.join("link"), ft("link")));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entry_path_resolves_a_bare_name_against_the_working_directory() {
        let cwd = super::canonical(&std::env::current_dir().unwrap()).unwrap();
        let name = std::fs::read_dir(&cwd).unwrap().next().unwrap().unwrap().file_name();
        assert_eq!(entry_path(Path::new(&name)).unwrap(), cwd.join(&name));
    }

    #[test]
    fn join_tree_keeps_the_exact_bytes_and_stays_under_the_root() {
        use crate::metarecord::TreePath;
        let root = Path::new("/repo");
        assert_eq!(join_tree(root, &TreePath::from("")), Ok(root.to_path_buf()));
        assert_eq!(join_tree(root, &TreePath::from("/a/b.txt")), Ok(root.join("a/b.txt")));
        assert!(join_tree(root, &TreePath::from("/a/../b")).is_err());
        assert!(join_tree(root, &TreePath::from("/a//b")).is_err(), "an empty name");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let got = join_tree(root, &TreePath::from_bytes(b"/caf\xe9".to_vec())).unwrap();
            assert_eq!(got.as_os_str().as_bytes(), b"/repo/caf\xe9");
        }
    }

    /// What Windows cannot hold as a file name (doc "Platform"): opened
    /// there, a device name reaches the device, `a:b` a stream of `a`, a
    /// trailing dot or space is dropped (another file), and `\\` is a
    /// separator — `a\\..\\..\\x` would leave the root.
    #[test]
    fn windows_refuses_the_names_it_cannot_hold() {
        use super::windows_refusal as r;
        let ordinary: [&[u8]; 11] = [
            b"song.mp3",
            b"console",
            b"CON1",
            b"COM0",
            b"LPT",
            b".hidden",
            b"a b",
            "vid\u{e9}o.mp4".as_bytes(),
            b"nul-ish.txt",
            b"a..b",
            b"a\xED\xA0\x80", // an unpaired surrogate: a legal NTFS name
        ];
        for name in ordinary {
            assert_eq!(r(name), None, "{:?}", String::from_utf8_lossy(name));
        }
        let refused: [&[u8]; 20] = [
            b"CON",
            b"con",
            b"NUL.txt",
            b"nul.tar.gz",
            b"COM1",
            b"lpt9.log",
            "COM\u{b9}".as_bytes(),
            b"PRN",
            b"AUX.mp3",
            b"a:b",
            b"a<b",
            b"a>b",
            b"a\"b",
            b"a|b",
            b"a?b",
            b"a*b",
            b"a\\b",
            b"a\x01b",
            b"name.",
            b"name ",
        ];
        for name in refused {
            assert!(r(name).is_some(), "{:?}", String::from_utf8_lossy(name));
        }
        assert!(r(b"caf\xE9.mp4").is_some(), "latin-1: no UTF-16 name");
    }

    /// A repository path with a name Windows cannot hold is refused there,
    /// naming it — and joined as ever elsewhere.
    #[test]
    fn join_tree_refuses_on_windows_a_name_it_cannot_hold() {
        use crate::metarecord::TreePath;
        let root = Path::new("/repo");
        for bad in ["/a/CON", "/a\\..\\..\\x", "/notes:old.txt", "/dir./f"] {
            let err = join_tree_on(root, &TreePath::from(bad), true).unwrap_err();
            assert!(err.contains("Windows"), "{err}");
            assert_eq!(join_tree_on(root, &TreePath::from(bad), false), Ok(root.join(&bad[1..])));
        }
        assert_eq!(join_tree_on(root, &TreePath::from("/a/b"), true), Ok(root.join("a/b")));
    }

    #[test]
    fn tree_path_under_is_the_inverse_of_join_tree() {
        use crate::metarecord::TreePath;
        let root = Path::new("/repo");
        assert_eq!(tree_path_under(root, root), Some(TreePath::from("")));
        assert_eq!(tree_path_under(root, &root.join("a/b.txt")), Some(TreePath::from("/a/b.txt")));
        assert_eq!(tree_path_under(root, Path::new("/elsewhere/a")), None);
        assert_eq!(tree_path_under(root, Path::new("/repository/a")), None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let abs = root.join(std::ffi::OsStr::from_bytes(b"d/caf\xe9"));
            let rel = tree_path_under(root, &abs).unwrap();
            assert_eq!(rel.as_bytes(), b"/d/caf\xe9");
            assert_eq!(join_tree(root, &rel), Ok(abs));
        }
    }

    #[test]
    fn join_rel_stays_under_the_root() {
        let root = Path::new("/repo");
        assert_eq!(join_rel(root, "/a/b.txt"), Some(root.join("a/b.txt")));
        assert_eq!(join_rel(root, "a/b.txt"), Some(root.join("a/b.txt")));
        assert_eq!(join_rel(root, "/"), Some(root.to_path_buf()));
        assert_eq!(join_rel(root, ""), Some(root.to_path_buf()));
        assert_eq!(join_rel(root, "/.hidden/..."), Some(root.join(".hidden/...")));
        for bad in ["/..", "/a/../../etc", "/a/./b", "/a//b", "/a/", "/a\0b"] {
            assert_eq!(join_rel(root, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn present_covers_files_directories_and_absence() {
        let dir = tmp();
        std::fs::write(dir.join("f"), b"x").unwrap();
        assert!(path_present(&dir.join("f")));
        assert!(path_present(&dir));
        assert!(!path_present(&dir.join("nope")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The whole reason this module exists: `Path::exists()` answers `false`
    /// here, and every caller that believed it got something wrong.
    #[cfg(unix)]
    #[test]
    fn a_broken_symlink_is_present_though_exists_denies_it() {
        let dir = tmp();
        let link = dir.join("link");
        std::os::unix::fs::symlink("nowhere-at-all", &link).unwrap();

        assert!(path_present(&link), "the link itself is on disk");
        assert!(!link.exists(), "…while exists() follows it to nothing");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_directory_is_not_a_real_dir() {
        let dir = tmp();
        let target = dir.join("real");
        std::fs::create_dir(&target).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(is_real_dir(&target));
        assert!(!is_real_dir(&link), "a link to a directory is a single entry");
        assert!(link.is_dir(), "…which is exactly what is_dir() gets wrong");
        assert!(!is_real_dir(&dir.join("nope")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
