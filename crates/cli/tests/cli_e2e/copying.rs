use super::moving::{field_of, relative_path, set_field, tracked_file};
use super::*;

// ── mf metarecord copy: a record's fields onto a new file ──────────────────
// (doc "Copying a metarecord")

/// A file made outside the repository — what a re-encoder writes.
fn outside_file(dir: &std::path::Path, name: &str, content: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

fn copy(repo: &str, uuid: &str, file: &std::path::Path, to: &std::path::Path) -> Out {
    mf(&[
        "-u",
        repo,
        "metarecord",
        "-i",
        uuid,
        "copy",
        "--file",
        file.to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ])
}

fn count(repo: &str, query: &str) -> String {
    let out = mf(&["-u", repo, "metarecord", "-q", query, "get", "--count"]);
    assert_ok(&out);
    out.stdout.trim().to_string()
}

#[test]
fn test_copy_puts_the_file_in_place_with_the_records_fields() {
    let (a, root) = init_repo("cp_basic");
    let original = tracked_file(&a, &root, "videos/film.webm", b"original bytes");
    set_field(&a, &original, "rating:int=5");
    let outside = temp_dir("cp_basic_out");
    let file = outside_file(&outside, "film.mkv", b"reencoded");

    let out = copy(&a, &original, &file, &root.join("videos/film.1080p.mkv"));
    assert_ok(&out);

    let new = out.stdout.trim().to_string();
    assert!(is_hex_uuid(&new) && new != original, "prints the new uuid: {}", out.stdout);
    assert!(!file.exists(), "the file left its temporary place");
    assert_eq!(std::fs::read(root.join("videos/film.1080p.mkv")).unwrap(), b"reencoded");
    assert_eq!(relative_path(&a, &new), "/videos/film.1080p.mkv");
    assert_eq!(field_of(&a, &new, "rating"), serde_json::json!(5), "the user's fields follow");
    assert_eq!(field_of(&a, &new, "mfr_size"), serde_json::json!(9), "read from the new file");
    // The original is untouched.
    assert_eq!(relative_path(&a, &original), "/videos/film.webm");
    assert_eq!(field_of(&a, &original, "mfr_size"), serde_json::json!(14));
}

#[test]
fn test_copy_leaves_behind_what_describes_the_original_file() {
    let (a, root) = init_repo("cp_behind");
    let original = tracked_file(&a, &root, "film.webm", b"original");
    for spec in ["mfr_full_hash:string=0123abcd", "mfr_meta_codec:string=av1"] {
        assert_ok(&mf(&["-u", &a, "metarecord", "-i", &original, "field", "set", "-f", spec]));
    }
    let outside = temp_dir("cp_behind_out");
    let file = outside_file(&outside, "film.mkv", b"new");

    let out = copy(&a, &original, &file, &root.join("film.hevc.mkv"));
    assert_ok(&out);

    let new = out.stdout.trim().to_string();
    assert_eq!(field_of(&a, &new, "mfr_full_hash"), serde_json::Value::Null);
    assert_eq!(field_of(&a, &new, "mfr_meta_codec"), serde_json::Value::Null);
}

#[test]
fn test_copy_refuses_a_taken_path_and_touches_nothing() {
    let (a, root) = init_repo("cp_taken");
    let original = tracked_file(&a, &root, "videos/film.webm", b"original");
    set_field(&a, &original, "rating:int=5");
    std::fs::write(root.join("videos/taken.mkv"), b"theirs").unwrap();
    let outside = temp_dir("cp_taken_out");
    let file = outside_file(&outside, "film.mkv", b"reencoded");

    let out = copy(&a, &original, &file, &root.join("videos/taken.mkv"));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("taken.mkv"), "names the path: {}", out.stderr);
    assert!(file.exists(), "the file stays where it was");
    assert_eq!(std::fs::read(root.join("videos/taken.mkv")).unwrap(), b"theirs");
    assert_eq!(count(&a, "rating = 5"), "1", "no record was made");
}

#[test]
fn test_copy_refuses_a_directory_with_no_record() {
    let (a, root) = init_repo("cp_noparent");
    let original = tracked_file(&a, &root, "film.webm", b"original");
    std::fs::create_dir_all(root.join("elsewhere")).unwrap();
    let outside = temp_dir("cp_noparent_out");
    let file = outside_file(&outside, "film.mkv", b"reencoded");

    let out = copy(&a, &original, &file, &root.join("elsewhere/film.mkv"));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("--parents"), "says how to record it: {}", out.stderr);
    assert!(file.exists() && !root.join("elsewhere/film.mkv").exists());
}

#[cfg(unix)] // a read-only directory is a Unix mode
#[test]
fn test_copy_takes_its_record_back_when_the_file_cannot_move() {
    use std::os::unix::fs::PermissionsExt as _;
    let (a, root) = init_repo("cp_rollback");
    let original = tracked_file(&a, &root, "videos/film.webm", b"original");
    set_field(&a, &original, "rating:int=5");
    let outside = temp_dir("cp_rollback_out");
    let file = outside_file(&outside, "film.mkv", b"reencoded");
    let videos = root.join("videos");
    std::fs::set_permissions(&videos, std::fs::Permissions::from_mode(0o555)).unwrap();

    let out = copy(&a, &original, &file, &videos.join("film.1080p.mkv"));
    std::fs::set_permissions(&videos, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(file.exists(), "the file stays where it was");
    assert_eq!(count(&a, "rating = 5"), "1", "the record made for it is gone");
}
