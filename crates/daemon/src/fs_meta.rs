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
    let kind = if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "dir"
    } else {
        "file"
    };
    let mut fields = vec![
        Field::new("mfr_type", Value::String(kind.to_string())),
        Field::new("mfr_size", Value::Int(meta.len() as i64)),
    ];
    if file_type.is_symlink() {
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
        // `mfr_inode` is the entry's identity, which a rename or a move within
        // its filesystem keeps: the watcher re-pairs a move delivered in two
        // unrelated halves with it (doc "Event semantics"). The device is part
        // of the value because an inode number is unique only within one
        // filesystem, and a repository may span several. Everything it needs
        // is already in the `stat` above, so it costs no syscall.
        fields
            .push(Field::new("mfr_inode", Value::String(format!("{}:{}", meta.dev(), meta.ino()))));
        // `mfr_links` marks a *hard-linked* file by its presence alone (the
        // `mfr_mount` convention), so it is written only when there is more
        // than one name for the bytes — nothing at all for the overwhelming
        // majority of files (doc "What counts as a duplicate"). Never on a
        // directory, whose link count is its subdirectories'.
        if !file_type.is_dir() && meta.nlink() > 1 {
            fields.push(Field::new("mfr_links", Value::Int(meta.nlink() as i64)));
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {

    use super::*;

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
