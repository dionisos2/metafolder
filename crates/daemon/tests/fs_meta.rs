//! Tests for file fingerprints (doc "File fingerprint") and
//! the stat-derived `mfr_*` field values (doc "File metadata fields").

use std::path::PathBuf;

use metafolder_core::metarecord::Value;
use metafolder_daemon::fingerprint;
use metafolder_daemon::fs_meta;
use uuid::Uuid;

mod common;
use common::{TempDir, TempFile};

fn temp_file(content: &[u8]) -> TempFile {
    TempFile::new("fp", content)
}

// ── Fingerprints ──────────────────────────────────────────────────────────────

#[test]
fn test_full_hash_is_deterministic_and_content_sensitive() {
    let a1 = temp_file(b"hello world");
    let a2 = temp_file(b"hello world");
    let b = temp_file(b"hello worle");

    let h1 = fingerprint::full_hash(&a1).unwrap();
    let h2 = fingerprint::full_hash(&a2).unwrap();
    let h3 = fingerprint::full_hash(&b).unwrap();
    assert_eq!(h1, h2);
    assert_ne!(h1, h3);
    assert!(h1.chars().all(|c| c.is_ascii_hexdigit()), "hex encoding expected: {h1}");

    for p in [a1, a2, b] {
        std::fs::remove_file(p).unwrap();
    }
}

#[test]
fn test_partial_hash_covers_head_and_tail() {
    // Two 1 MiB files differing only in the middle: same partial hash,
    // different full hash.
    let mut content_a = vec![0u8; 1 << 20];
    let mut content_b = content_a.clone();
    content_a[1 << 19] = 1;
    content_b[1 << 19] = 2;
    let a = temp_file(&content_a);
    let b = temp_file(&content_b);

    assert_eq!(fingerprint::partial_hash(&a).unwrap(), fingerprint::partial_hash(&b).unwrap());
    assert_ne!(fingerprint::full_hash(&a).unwrap(), fingerprint::full_hash(&b).unwrap());

    // Differences in the first or last 4 KiB change the partial hash.
    let mut content_c = content_a.clone();
    content_c[100] = 9;
    let c = temp_file(&content_c);
    assert_ne!(fingerprint::partial_hash(&a).unwrap(), fingerprint::partial_hash(&c).unwrap());

    let mut content_d = content_a.clone();
    let len = content_d.len();
    content_d[len - 100] = 9;
    let d = temp_file(&content_d);
    assert_ne!(fingerprint::partial_hash(&a).unwrap(), fingerprint::partial_hash(&d).unwrap());

    for p in [a, b, c, d] {
        std::fs::remove_file(p).unwrap();
    }
}

#[test]
fn test_partial_hash_of_small_file() {
    let small = temp_file(b"tiny");
    assert!(fingerprint::partial_hash(&small).is_ok());
    std::fs::remove_file(small).unwrap();
}

// ── Stat fields ───────────────────────────────────────────────────────────────

#[test]
fn test_stat_fields_for_a_file() {
    let path = temp_file(b"0123456789");
    let fields = fs_meta::stat_fields(&path).unwrap();
    let get = |name: &str| {
        fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("missing field {name}"))
            .value
            .clone()
    };

    assert_eq!(get("mfr_type"), Value::String("file".into()));
    assert_eq!(get("mfr_size"), Value::Int(10));
    match get("mfr_mtime") {
        // Unix ms; expect a plausible recent instant (after the year 2000).
        Value::DateTime(ms) => {
            assert!(ms > 946_684_800_000, "plausible recent ms expected: {ms}");
        }
        other => panic!("mfr_mtime must be a DateTime, got {other:?}"),
    }
    #[cfg(unix)]
    {
        match get("mfr_permissions") {
            Value::String(p) => assert!(
                p.len() == 4 && p.chars().all(|c| c.is_digit(8)),
                "octal string expected: {p}"
            ),
            other => panic!("mfr_permissions must be a String, got {other:?}"),
        }
        assert!(matches!(get("mfr_uid"), Value::Int(_)));
        assert!(matches!(get("mfr_gid"), Value::Int(_)));
    }

    std::fs::remove_file(path).unwrap();
}

#[test]
fn test_btime_present_when_platform_supports_it() {
    // Probe under the cargo target tmp dir (a real on-disk filesystem that,
    // unlike some `/tmp` tmpfs mounts, usually records a birth time) so the
    // positive branch is actually exercised where the platform supports it.
    let path =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("mf_btime_{}", Uuid::new_v4()));
    std::fs::write(&path, b"birthday").unwrap();
    // `mfr_btime` mirrors `std::fs::Metadata::created()`, which is itself
    // platform/filesystem dependent (doc "File metadata fields").
    let supported = std::fs::metadata(&path).unwrap().created().is_ok();
    let fields = fs_meta::stat_fields(&path).unwrap();
    let btime = fields.iter().find(|f| f.name == "mfr_btime");
    match (supported, btime) {
        (true, Some(f)) => match &f.value {
            Value::DateTime(ms) => {
                assert!(*ms > 946_684_800_000, "plausible recent ms expected: {ms}");
            }
            other => panic!("mfr_btime must be a DateTime, got {other:?}"),
        },
        (true, None) => panic!("mfr_btime should be present when created() is supported"),
        (false, btime) => assert!(btime.is_none(), "mfr_btime must be absent when unsupported"),
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn test_stat_fields_for_a_directory() {
    let dir = TempDir::new("statdir");
    let fields = fs_meta::stat_fields(&dir).unwrap();
    let mfr_type = fields.iter().find(|f| f.name == "mfr_type").unwrap();
    assert_eq!(mfr_type.value, Value::String("dir".into()));
    std::fs::remove_dir(dir).unwrap();
}

// ── Identity (mfr_inode) and hard links (mfr_links) ─────────────────────────
// Unix and Windows both keep a stable identity on the filesystems the tests
// run on (a local disk; NTFS on the Windows runner).

fn field_of(p: &std::path::Path, name: &str) -> Option<Value> {
    fs_meta::stat_fields(p).unwrap().into_iter().find(|f| f.name == name).map(|f| f.value)
}

#[test]
fn test_mfr_inode_on_every_entry_and_no_mfr_links_with_one_name() {
    // The identity is what re-pairs a move (doc "Event semantics"): every
    // entry carries it, a file or a directory.
    let dir = TempDir::new("inode_all");
    let file = dir.join("file");
    std::fs::write(&file, b"alone").unwrap();
    let sub = dir.join("sub");
    std::fs::create_dir(&sub).unwrap();
    for p in [&file, &sub] {
        assert!(matches!(field_of(p, "mfr_inode"), Some(Value::String(_))), "{p:?}");
        // One name, or a directory (whose link count is its subdirectories'):
        // no mark.
        assert_eq!(field_of(p, "mfr_links"), None, "{p:?}");
    }
}

#[cfg(unix)]
#[test]
fn test_mfr_inode_is_the_device_and_inode_on_unix() {
    use std::os::unix::fs::MetadataExt;
    let dir = TempDir::new("inode_unix");
    let file = dir.join("file");
    std::fs::write(&file, b"x").unwrap();
    let link = dir.join("link");
    std::os::unix::fs::symlink("file", &link).unwrap();
    for p in [&file, &link] {
        let meta = std::fs::symlink_metadata(p).unwrap();
        let expected = Value::String(format!("{}:{}", meta.dev(), meta.ino()));
        assert_eq!(field_of(p, "mfr_inode"), Some(expected), "{p:?}");
    }
}

#[test]
fn test_mfr_inode_survives_a_move() {
    let dir = TempDir::new("inode_move");
    std::fs::create_dir(dir.join("a")).unwrap();
    std::fs::create_dir(dir.join("b")).unwrap();
    let (from, to) = (dir.join("a").join("f"), dir.join("b").join("g"));
    std::fs::write(&from, b"moving").unwrap();
    let before = field_of(&from, "mfr_inode");
    std::fs::rename(&from, &to).unwrap();
    assert!(before.is_some());
    assert_eq!(field_of(&to, "mfr_inode"), before, "a move keeps the identity");
}

#[test]
fn test_mfr_links_counts_the_names_of_a_hard_linked_file() {
    let dir = TempDir::new("inode");
    let first = dir.join("first");
    let second = dir.join("second");
    std::fs::write(&first, b"shared bytes").unwrap();
    std::fs::hard_link(&first, &second).unwrap();

    // Both names report the same identity — that is what lets the duplicate
    // scan count them as one file — and the number of names.
    assert!(field_of(&first, "mfr_inode").is_some());
    assert_eq!(field_of(&first, "mfr_inode"), field_of(&second, "mfr_inode"));
    assert_eq!(field_of(&first, "mfr_links"), Some(Value::Int(2)));
    assert_eq!(field_of(&second, "mfr_links"), Some(Value::Int(2)));

    // Drop one link: the survivor is an ordinary file again, same identity.
    let before = field_of(&first, "mfr_inode");
    std::fs::remove_file(&second).unwrap();
    assert_eq!(field_of(&first, "mfr_links"), None, "nlink back to 1 ⇒ no mfr_links");
    assert_eq!(field_of(&first, "mfr_inode"), before);
}

#[test]
fn test_mfr_inode_distinguishes_two_separate_files() {
    let dir = TempDir::new("inode2");
    let a = dir.join("a");
    let b = dir.join("b");
    std::fs::write(&a, b"same bytes").unwrap();
    std::fs::write(&b, b"same bytes").unwrap();
    // Identical content, distinct identities.
    assert!(field_of(&a, "mfr_inode").is_some());
    assert_ne!(field_of(&a, "mfr_inode"), field_of(&b, "mfr_inode"));
}
