//! Stat-derived `mfr_*` field values (doc "Reserved fields",
//! doc "File metadata fields").

use std::path::Path;

use anyhow::{Context, Result};
use metafolder_core::date::ms_from_systemtime;
use metafolder_core::metarecord::{Field, Value};

/// The stat-derived fields of a file, directory or symlink: `mfr_type`
/// (`file`/`dir`/`symlink`), `mfr_size`, `mfr_mtime`, `mfr_btime` (when the
/// platform/filesystem records it), and on Unix `mfr_permissions`, `mfr_uid`,
/// `mfr_gid`. For a symlink, `mfr_symlink_target` records where it points.
/// (`mfr_mime` comes from content, in reconcile.)
///
/// Symlinks are **never dereferenced** (`lstat`, not `stat`): a symlink is a
/// first-class entity described by its own metadata and its target *path*, so
/// the daemon never reads the target's content or stats a location outside the
/// repository through a link (doc "Symbolic links").
/// [`stat_fields`] plus `mfr_mount` when `abs` is a directory that is a mount
/// point right now (doc "Mount points"). Every call site that
/// knows the repository root uses this form; the root itself is never marked,
/// its parent being outside the repository.
pub fn stat_fields_in(root: &Path, abs: &Path) -> Result<Vec<Field>> {
    let mut fields = stat_fields(abs)?;
    // Only a directory can be one, and `stat_fields` already knows the kind —
    // so the mount probe costs nothing on the common path (every file of a
    // reconcile), rather than one extra stat each.
    let is_dir =
        fields.iter().any(|f| f.name == "mfr_type" && f.value == Value::String("dir".to_string()));
    if is_dir && abs != root {
        if let Some(identity) = crate::mount::probe(abs) {
            fields.push(Field::new(crate::mount::FIELD, Value::String(identity)));
        }
    }
    Ok(fields)
}

pub fn stat_fields(path: &Path) -> Result<Vec<Field>> {
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("Failed to stat {path:?}"))?;
    let file_type = meta.file_type();
    // A folder a volume is mounted in is a directory, though std calls it a
    // link on Windows (doc "Mount point detection").
    let kind = if metafolder_core::fsentry::is_dir_entry(path, file_type) {
        "dir"
    } else if file_type.is_symlink() {
        "symlink"
    } else {
        "file"
    };
    let mut fields = vec![
        Field::new("mfr_type", Value::String(kind.to_string())),
        Field::new("mfr_size", Value::Int(meta.len() as i64)),
    ];
    if kind == "symlink" {
        // The link's "content" is where it points — recorded without following.
        if let Ok(target) = std::fs::read_link(path) {
            fields.push(Field::new(
                "mfr_symlink_target",
                Value::String(target.to_string_lossy().into_owned()),
            ));
        }
    }
    if let Ok(mtime) = meta.modified() {
        fields.push(Field::new("mfr_mtime", Value::DateTime(ms_from_systemtime(mtime))));
    }
    // `created()` abstracts the per-OS source (statx/st_birthtime/ftCreationTime);
    // it errors when the filesystem does not record a birth time, in which case
    // `mfr_btime` is simply absent (doc "File metadata fields").
    if let Ok(btime) = meta.created() {
        fields.push(Field::new("mfr_btime", Value::DateTime(ms_from_systemtime(btime))));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fields.push(Field::new(
            "mfr_permissions",
            Value::String(format!("{:04o}", meta.mode() & 0o7777)),
        ));
        fields.push(Field::new("mfr_uid", Value::Int(meta.uid() as i64)));
        fields.push(Field::new("mfr_gid", Value::Int(meta.gid() as i64)));
    }
    // `mfr_inode` is the entry's identity, which a rename or a move within its
    // filesystem keeps: the watcher re-pairs a move delivered in two unrelated
    // halves with it (doc "Event semantics"). Absent where the filesystem keeps
    // no stable one — FAT and exFAT number a file by where its directory entry
    // lies — since an identity a move changes would split a move it should
    // pair.
    if let Some((identity, links)) = identity_of(path, &meta) {
        fields.push(Field::new("mfr_inode", Value::String(identity)));
        // `mfr_links` marks a *hard-linked* file by its presence alone (the
        // `mfr_mount` convention), so it is written only when there is more
        // than one name for the bytes — nothing at all for the overwhelming
        // majority of files (doc "What counts as a duplicate"). Never on a
        // directory, whose link count is its subdirectories'.
        if !file_type.is_dir() && links > 1 {
            fields.push(Field::new("mfr_links", Value::Int(links as i64)));
        }
    }
    Ok(fields)
}

/// What tells an entry from another that took its number: an inode freed by
/// a removal is handed out again, so a same identity alone is no proof
/// (doc "Event semantics"). Read from stat fields or a record's, alike.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntryMark {
    pub identity: Option<String>,
    pub kind: Option<String>,
    pub btime: Option<i64>,
    pub size: Option<i64>,
    pub mtime: Option<i64>,
}

impl EntryMark {
    /// The mark of the fields `get` reads by name.
    pub fn of<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let string = |name| match get(name) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        let int = |name| match get(name) {
            Some(Value::Int(n) | Value::DateTime(n)) => Some(*n),
            _ => None,
        };
        EntryMark {
            identity: string("mfr_inode"),
            kind: string("mfr_type"),
            btime: int("mfr_btime"),
            size: int("mfr_size"),
            mtime: int("mfr_mtime"),
        }
    }

    /// The mark of stat fields.
    pub fn of_fields(fields: &[Field]) -> Self {
        Self::of(|name| fields.iter().find(|f| f.name == name).map(|f| &f.value))
    }

    /// Whether `self` and `other` are one entry: the same identity and kind,
    /// and the same birth time when both have one — a new file holding a
    /// freed number is born later, even with the size and mtime of the old
    /// one (`cp -p`, an archive extracted again). Without both birth times,
    /// the same size and mtime, which a move keeps.
    pub fn is_same_entry(&self, other: &Self) -> bool {
        if self.identity.is_none() || self.identity != other.identity || self.kind != other.kind {
            return false;
        }
        match (self.btime, other.btime) {
            (Some(a), Some(b)) => a == b,
            _ => {
                self.size.is_some()
                    && self.mtime.is_some()
                    && (self.size, self.mtime) == (other.size, other.mtime)
            }
        }
    }
}

/// The entry's identity and its number of names, from the `stat` already
/// made: `<dev>:<ino>`, no extra call — but for the filesystem's type, asked
/// once per device.
#[cfg(unix)]
fn identity_of(path: &Path, meta: &std::fs::Metadata) -> Option<(String, u64)> {
    use std::os::unix::fs::MetadataExt;
    if !stable_device(path, meta) {
        return None;
    }
    Some((format!("{}:{}", meta.dev(), meta.ino()), meta.nlink()))
}

/// Whether the filesystem holding `path` keeps an entry's number across a
/// move, asked once per device.
#[cfg(target_os = "linux")]
fn stable_device(path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, OnceLock};
    static STABLE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    let cache = STABLE.get_or_init(Default::default);
    if let Some(stable) = cache.lock().ok().and_then(|c| c.get(&meta.dev()).copied()) {
        return stable;
    }
    // statfs follows a symlink: its directory is on its device.
    let probe = if meta.file_type().is_symlink() { path.parent() } else { Some(path) };
    let Some(magic) = probe.and_then(|p| rustix::fs::statfs(p).ok()).map(|s| s.f_type as u64)
    else {
        return false; // Unknown: not recorded this time, asked again next.
    };
    let stable = linux_identity_is_stable(magic & 0xFFFF_FFFF);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(meta.dev(), stable);
    }
    stable
}

/// Whether the filesystem holding `path` keeps an entry's number across a
/// move, asked once per device, by the filesystem's name.
#[cfg(target_os = "macos")]
fn stable_device(path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, OnceLock};
    static STABLE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    let cache = STABLE.get_or_init(Default::default);
    if let Some(stable) = cache.lock().ok().and_then(|c| c.get(&meta.dev()).copied()) {
        return stable;
    }
    // statfs follows a symlink: its directory is on its device.
    let probe = if meta.file_type().is_symlink() { path.parent() } else { Some(path) };
    let Some(stat) = probe.and_then(|p| rustix::fs::statfs(p).ok()) else {
        return false; // Unknown: not recorded this time, asked again next.
    };
    // A NUL-terminated name of at most MFSTYPENAMELEN bytes.
    let name: Vec<u8> =
        stat.f_fstypename.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    let stable = macos_identity_is_stable(&String::from_utf8_lossy(&name));
    if let Ok(mut cache) = cache.lock() {
        cache.insert(meta.dev(), stable);
    }
    stable
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn stable_device(_path: &Path, _meta: &std::fs::Metadata) -> bool {
    true
}

/// A Linux filesystem keeps an inode number across a move, but for the FAT
/// family's drivers, which derive it from where the directory entry lies.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_identity_is_stable(magic: u64) -> bool {
    const MSDOS_SUPER_MAGIC: u64 = 0x4d44; // vfat and msdos
    const EXFAT_SUPER_MAGIC: u64 = 0x2011_BAB0;
    !matches!(magic, MSDOS_SUPER_MAGIC | EXFAT_SUPER_MAGIC)
}

/// A macOS filesystem keeps an inode number across a move, but for the FAT
/// family's (`msdos` for FAT12, 16 and 32, and `exfat`), which number a file
/// by where its directory entry lies, as on Linux.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_identity_is_stable(filesystem: &str) -> bool {
    !matches!(filesystem, "msdos" | "exfat")
}

/// The entry's identity — the volume's serial and the file's 128-bit id,
/// from `core::file_identity` — and its number of names. `std` gives neither
/// (unstable), so the entry is opened for its attributes alone, the link
/// itself and not its target: one open per entry, which a `stat` costs
/// nothing of on Unix.
#[cfg(windows)]
fn identity_of(path: &Path, _meta: &std::fs::Metadata) -> Option<(String, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };
    let file = metafolder_core::file_identity::open_for_attributes(path, false)?;
    let id = metafolder_core::file_identity::of_handle(&file)?;
    let handle = file.as_raw_handle();
    if !stable_volume(handle, id.volume) {
        return None;
    }
    // SAFETY: FILE_STANDARD_INFO is plain data, all-zero a valid value.
    let mut standard: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: an out-structure of the size given, on a handle held open for
    // the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&raw mut standard).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    let links = if ok == 0 { 1 } else { u64::from(standard.NumberOfLinks) };
    Some((format!("{:x}:{:032x}", id.volume, id.file), links))
}

/// Whether the volume keeps a file's id across a move, asked once per volume.
#[cfg(windows)]
fn stable_volume(handle: std::os::windows::io::RawHandle, serial: u64) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    static STABLE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    let cache = STABLE.get_or_init(Default::default);
    if let Some(stable) = cache.lock().ok().and_then(|c| c.get(&serial).copied()) {
        return stable;
    }
    let mut name = [0u16; 64];
    // SAFETY: the one buffer asked for is given with its length; every other
    // out-parameter is null, which the call allows.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return false; // Unknown: not recorded this time, asked again next.
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let stable = windows_identity_is_stable(&String::from_utf16_lossy(&name[..len]));
    if let Ok(mut cache) = cache.lock() {
        cache.insert(serial, stable);
    }
    stable
}

/// NTFS and ReFS keep a file's id across a move; FAT and exFAT derive it from
/// where the directory entry lies.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_identity_is_stable(filesystem: &str) -> bool {
    filesystem.eq_ignore_ascii_case("NTFS") || filesystem.eq_ignore_ascii_case("ReFS")
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn an_identity_is_kept_only_where_a_move_keeps_it() {
        // FAT and exFAT derive a file's number from where its directory entry
        // lies: a move between directories changes it.
        assert!(windows_identity_is_stable("NTFS"));
        assert!(windows_identity_is_stable("ReFS"));
        assert!(!windows_identity_is_stable("FAT32"));
        assert!(!windows_identity_is_stable("exFAT"));
        assert!(!windows_identity_is_stable("FAT"));
        assert!(linux_identity_is_stable(0xEF53)); // ext4
        assert!(linux_identity_is_stable(0x9123_683E)); // btrfs
        assert!(!linux_identity_is_stable(0x4d44)); // vfat, msdos
        assert!(!linux_identity_is_stable(0x2011_BAB0)); // exfat
        assert!(macos_identity_is_stable("apfs"));
        assert!(macos_identity_is_stable("hfs"));
        assert!(!macos_identity_is_stable("msdos")); // FAT12, 16 and 32
        assert!(!macos_identity_is_stable("exfat"));
    }

    fn mark(btime: Option<i64>, size: i64, mtime: i64) -> EntryMark {
        EntryMark {
            identity: Some("1:2".into()),
            kind: Some("file".into()),
            btime,
            size: Some(size),
            mtime: Some(mtime),
        }
    }

    #[test]
    fn one_entry_is_its_identity_confirmed_by_its_birth_or_its_stat() {
        let old = mark(Some(10), 5, 20);
        // Moved and edited: born at the same time.
        assert!(old.is_same_entry(&mark(Some(10), 9, 30)));
        // A new file at the freed number, even with the old size and mtime.
        assert!(!old.is_same_entry(&mark(Some(11), 5, 20)));
        // No birth time on one side: the stat a move keeps decides.
        assert!(old.is_same_entry(&mark(None, 5, 20)));
        assert!(!old.is_same_entry(&mark(None, 9, 20)));
        // Another identity, kind, or none at all.
        let other = EntryMark { identity: Some("1:3".into()), ..old.clone() };
        assert!(!old.is_same_entry(&other));
        let dir = EntryMark { kind: Some("dir".into()), ..old.clone() };
        assert!(!old.is_same_entry(&dir));
        let none = EntryMark { identity: None, ..old.clone() };
        assert!(!none.is_same_entry(&none));
    }

    fn field<'a>(fields: &'a [Field], name: &str) -> Option<&'a Value> {
        fields.iter().find(|f| f.name == name).map(|f| &f.value)
    }

    #[test]
    fn stat_fields_in_never_marks_a_plain_directory_or_the_root() {
        let dir = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-statmount-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();

        // An ordinary subdirectory is not a mount point.
        let sub = stat_fields_in(&dir, &dir.join("sub")).unwrap();
        assert_eq!(field(&sub, "mfr_mount"), None);
        // The repository root is never marked: its parent lies outside the
        // repository (doc "Mount point detection").
        let root = stat_fields_in(&dir, &dir).unwrap();
        assert_eq!(field(&root, "mfr_mount"), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_fields_in_marks_a_real_mount_point() {
        let proc = Path::new("/proc");
        if !proc.exists() {
            return;
        }
        let fields = stat_fields_in(Path::new("/"), proc).unwrap();
        match field(&fields, "mfr_mount") {
            Some(Value::String(id)) => assert!(!id.is_empty()),
            other => panic!("expected a mount identity, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stat_fields_describes_a_symlink_without_following_it() {
        let dir = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-statlink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("link");
        // Target does not exist (and is outside any repo): following it would
        // fail to stat; lstat must succeed and describe the link itself.
        let target = "/nonexistent/secret/target";
        std::os::unix::fs::symlink(target, &link).unwrap();

        let fields = stat_fields(&link).unwrap();
        assert_eq!(field(&fields, "mfr_type"), Some(&Value::String("symlink".into())));
        assert_eq!(field(&fields, "mfr_symlink_target"), Some(&Value::String(target.into())));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stat_fields_types_regular_files_and_dirs() {
        let dir = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-stattype-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), b"hi").unwrap();

        let file = stat_fields(&dir.join("f.txt")).unwrap();
        assert_eq!(field(&file, "mfr_type"), Some(&Value::String("file".into())));
        assert_eq!(field(&file, "mfr_symlink_target"), None);

        let d = stat_fields(&dir).unwrap();
        assert_eq!(field(&d, "mfr_type"), Some(&Value::String("dir".into())));

        std::fs::remove_dir_all(&dir).ok();
    }
}
