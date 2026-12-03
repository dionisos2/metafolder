//! A filesystem entry's identity: what tells two names of the same file from
//! two files, on every platform.
//!
//! On Unix it is the device and inode a `stat` gives. On Windows `std` gives
//! neither (unstable), so the entry is opened for its attributes alone and
//! asked its volume's serial and 128-bit file id — the identity the daemon's
//! `mfr_inode` records there too (doc "Platform").
//!
//! An identity compares two names *at the same moment*, or one name over a
//! moment it was not moved: on FAT and exFAT a move changes it, which is why
//! `mfr_inode` is not recorded there — a question this module does not ask.

use std::path::Path;

/// Where an entry lies, and which one it is there: `(st_dev, st_ino)` on
/// Unix, `(volume serial, file id)` on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub volume: u64,
    pub file: u128,
}

/// The identity of the entry at `path`, following a symlink there when
/// `follow` is set, the link itself otherwise; `None` when it cannot be read.
pub fn of(path: &Path, follow: bool) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta =
            if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }.ok()?;
        Some(FileIdentity { volume: meta.dev(), file: u128::from(meta.ino()) })
    }
    #[cfg(windows)]
    {
        of_handle(&open_for_attributes(path, follow)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, follow);
        None
    }
}

/// Whether `a` and `b` name the same entry, not following a symlink at
/// either: two names of one file — a hard link, or one name in another case
/// on a filesystem that ignores case.
pub fn same_entry(a: &Path, b: &Path) -> bool {
    match (of(a, false), of(b, false)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Opens `path` for its attributes alone, sharing everything — a directory
/// too, and the link itself unless `follow`.
#[cfg(windows)]
pub fn open_for_attributes(path: &Path, follow: bool) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let reparse = if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | reparse)
        .open(path)
        .ok()
}

/// The identity of the entry `file` holds open.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn of_handle(file: &std::fs::File) -> Option<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    // SAFETY: FILE_ID_INFO is plain data, all-zero a valid value.
    let mut id: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: an out-structure of the size given, on a handle held open for
    // the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then(|| FileIdentity {
        volume: id.VolumeSerialNumber,
        file: u128::from_le_bytes(id.FileId.Identifier),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp() -> Dir {
        let p = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-identity-{}", uuid::Uuid::new_v4().as_simple()));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }

    #[test]
    fn two_names_of_one_file_are_the_same_entry_and_two_files_are_not() {
        let dir = tmp();
        let d = &dir.0;
        std::fs::write(d.join("a"), b"same").unwrap();
        std::fs::write(d.join("b"), b"same").unwrap();
        std::fs::hard_link(d.join("a"), d.join("a2")).unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();

        assert!(same_entry(&d.join("a"), &d.join("a2")));
        // Same size, and as like as not the same mtime: still two files.
        assert!(!same_entry(&d.join("a"), &d.join("b")));
        assert!(same_entry(&d.join("sub"), &d.join("sub/../sub")));
        assert!(!same_entry(&d.join("a"), &d.join("missing")));
        assert_eq!(of(&d.join("a"), true), of(&d.join("a2"), true));
        assert!(of(d, true).is_some(), "a directory has one");
    }

    #[test]
    fn a_file_keeps_its_identity_when_renamed() {
        let dir = tmp();
        let d = &dir.0;
        std::fs::write(d.join("a"), b"x").unwrap();
        let before = of(&d.join("a"), false).unwrap();
        std::fs::rename(d.join("a"), d.join("b")).unwrap();
        assert_eq!(of(&d.join("b"), false), Some(before));
    }

    #[cfg(unix)]
    #[test]
    fn following_a_link_is_asked_for() {
        let dir = tmp();
        let d = &dir.0;
        std::fs::write(d.join("target"), b"x").unwrap();
        std::os::unix::fs::symlink("target", d.join("link")).unwrap();
        assert_eq!(of(&d.join("link"), true), of(&d.join("target"), false));
        assert_ne!(of(&d.join("link"), false), of(&d.join("target"), false));
        assert!(!same_entry(&d.join("link"), &d.join("target")));
    }
}
