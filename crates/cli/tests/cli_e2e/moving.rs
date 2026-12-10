use super::*;

// ── mf move: records and their files to another repository ─────────────────
// (doc "Moving records to another repository")

/// Puts `rel` (with `content`) in `root` and records it, parents included;
/// returns its metarecord's uuid.
pub(crate) fn tracked_file(
    repo: &str,
    root: &std::path::Path,
    rel: &str,
    content: &[u8],
) -> String {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    let out = mf(&["-u", repo, "metarecord", "add", "--parents", "--path", path.to_str().unwrap()]);
    assert_ok(&out);
    out.stdout.trim().to_string()
}

pub(crate) fn set_field(repo: &str, uuid: &str, spec: &str) {
    assert_ok(&mf(&["-u", repo, "metarecord", "-i", uuid, "field", "set", spec]));
}

fn exists_in(repo: &str, uuid: &str) -> bool {
    mf(&["-u", repo, "metarecord", "-i", uuid, "get"]).code == 0
}

/// The value of `uuid`'s `field` (its first row), as the daemon renders it.
pub(crate) fn field_of(repo: &str, uuid: &str, field: &str) -> serde_json::Value {
    let got = mf(&["-u", repo, "metarecord", "-i", uuid, "get", "--select", "*"]);
    assert_ok(&got);
    let m: serde_json::Value = serde_json::from_str(&got.stdout).expect("json");
    let record = if m.is_array() { m[0].clone() } else { m };
    record["fields"]
        .as_array()
        .and_then(|fs| fs.iter().find(|f| f["name"] == field))
        .map(|f| f["value"]["value"].clone())
        .unwrap_or(serde_json::Value::Null)
}

pub(crate) fn relative_path(repo: &str, uuid: &str) -> String {
    let out = mf(&["-u", repo, "path", "--relative", uuid]);
    assert_ok(&out);
    out.stdout.trim().to_string()
}

#[test]
fn test_move_carries_the_file_its_record_and_its_fields() {
    let (a, root_a) = init_repo("mv_basic_a");
    let (b, root_b) = init_repo("mv_basic_b");
    let uuid = tracked_file(&a, &root_a, "photos/2024/a.jpg", b"jpeg");
    set_field(&a, &uuid, "rating:int=5");

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_ok(&out);

    assert!(!root_a.join("photos/2024/a.jpg").exists(), "the file left A");
    assert_eq!(std::fs::read(root_b.join("photos/2024/a.jpg")).unwrap(), b"jpeg");
    assert!(!exists_in(&a, &uuid), "the record left A");
    assert_eq!(relative_path(&b, &uuid), "/photos/2024/a.jpg", "same uuid, same relative path");
    assert_eq!(field_of(&b, &uuid, "rating"), serde_json::json!(5));
    // What described it in A is left behind, and B writes its own.
    assert_ne!(field_of(&b, &uuid, "mfr_inode"), serde_json::Value::Null, "refreshed in B");
}

#[test]
fn test_move_with_a_path_lands_under_it() {
    let (a, root_a) = init_repo("mv_dest_a");
    let (b, root_b) = init_repo("mv_dest_b");
    let uuid = tracked_file(&a, &root_a, "photos/a.jpg", b"jpeg");

    let out = mf(&["-u", &a, "move", "--to", &b, "--path", "inbox/new", &uuid]);
    assert_ok(&out);

    assert_eq!(std::fs::read(root_b.join("inbox/new/a.jpg")).unwrap(), b"jpeg");
    assert_eq!(relative_path(&b, &uuid), "/inbox/new/a.jpg");
}

#[test]
fn test_move_takes_a_directory_whole() {
    let (a, root_a) = init_repo("mv_dir_a");
    let (b, root_b) = init_repo("mv_dir_b");
    let one = tracked_file(&a, &root_a, "album/one.flac", b"1");
    let two = tracked_file(&a, &root_a, "album/disc2/two.flac", b"2");
    let album = uuids_at(&a, "album")[0].clone();

    let out = mf(&["-u", &a, "move", "--to", &b, &album]);
    assert_ok(&out);

    assert!(!root_a.join("album").exists());
    assert_eq!(std::fs::read(root_b.join("album/disc2/two.flac")).unwrap(), b"2");
    for u in [&album, &one, &two] {
        assert!(!exists_in(&a, u) && exists_in(&b, u), "{u} moved");
    }
    assert_eq!(relative_path(&b, &two), "/album/disc2/two.flac");
}

#[test]
fn test_move_refuses_a_collision_and_touches_nothing() {
    let (a, root_a) = init_repo("mv_coll_a");
    let (b, root_b) = init_repo("mv_coll_b");
    let first = tracked_file(&a, &root_a, "x/first.txt", b"first");
    let taken = tracked_file(&a, &root_a, "x/taken.txt", b"mine");
    std::fs::create_dir_all(root_b.join("x")).unwrap();
    std::fs::write(root_b.join("x/taken.txt"), b"theirs").unwrap();

    let out = mf(&["-u", &a, "move", "--to", &b, &format!("uuid_in({first}, {taken})")]);
    assert_eq!(out.code, 1, "a collision refuses the move: {}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("/x/taken.txt"), "names the path: {}", out.stderr);
    assert!(exists_in(&a, &first) && exists_in(&a, &taken), "nothing moved");
    assert!(root_a.join("x/first.txt").exists(), "not even the item that was free");
    assert_eq!(std::fs::read(root_b.join("x/taken.txt")).unwrap(), b"theirs");
}

#[test]
fn test_move_refuses_an_inbound_reference_unless_forced() {
    let (a, root_a) = init_repo("mv_ref_a");
    let (b, _root_b) = init_repo("mv_ref_b");
    let uuid = tracked_file(&a, &root_a, "f.txt", b"f");
    let referrer = create_metarecord(&a, &[&format!("see:ref={uuid}")]);

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains(&referrer), "names the referrer: {}", out.stderr);
    assert!(exists_in(&a, &uuid));

    let out = mf(&["-u", &a, "move", "--to", &b, "--force", &uuid]);
    assert_ok(&out);
    assert!(exists_in(&b, &uuid));
}

#[test]
fn test_move_translates_a_tag_by_its_path_and_makes_it_when_absent() {
    let (a, root_a) = init_repo("mv_tag_a");
    let (b, _root_b) = init_repo("mv_tag_b");
    let music = create_metarecord(&a, &["category:tree_ref=/music"]);
    let jazz = create_metarecord(&a, &[&format!("category:tree_ref={music}/jazz")]);
    let uuid = tracked_file(&a, &root_a, "song.flac", b"s");
    set_field(&a, &uuid, &format!("genre:ref={jazz}"));

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_ok(&out);

    assert!(exists_in(&a, &jazz), "the tag stays in A");
    let target = field_of(&b, &uuid, "genre");
    let target = target.as_str().expect("a ref").to_string();
    assert_ne!(target, jazz, "B's own tag, not A's uuid");
    let out = mf(&["-u", &b, "metarecord", "-q", "category:path = \"music/jazz\"", "get"]);
    assert_ok(&out);
    assert!(out.stdout.contains(&target), "the ref names music/jazz in B: {}", out.stdout);
}

#[test]
fn test_move_refuses_a_reference_to_a_record_with_no_position() {
    let (a, root_a) = init_repo("mv_abs_a");
    let (b, _root_b) = init_repo("mv_abs_b");
    let collection = create_metarecord(&a, &["title:string=best of"]);
    let uuid = tracked_file(&a, &root_a, "f.txt", b"f");
    set_field(&a, &uuid, &format!("in:ref={collection}"));

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains(&collection), "names the target: {}", out.stderr);
    assert!(exists_in(&a, &uuid) && root_a.join("f.txt").exists());

    // Moved together, the reference needs no translation.
    let out = mf(&["-u", &a, "move", "--to", &b, &format!("uuid_in({uuid}, {collection})")]);
    assert_ok(&out);
    assert_eq!(field_of(&b, &uuid, "in"), serde_json::json!(collection));
}

#[test]
fn test_move_checks_the_target_schema_first() {
    let (a, root_a) = init_repo("mv_schema_a");
    let (b, root_b) = init_repo("mv_schema_b");
    let uuid = tracked_file(&a, &root_a, "f.txt", b"f");
    set_field(&a, &uuid, "rating:string=great");
    std::fs::write(
        root_b.join(".metafolder/config/schema.json"),
        r#"{"version": 1, "groups": [{"targets": "*", "constraints": [{"field": "rating", "type": "int"}]}]}"#,
    )
    .unwrap();
    assert_ok(&mf(&["-u", &b, "schema", "reload"]));

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("rating"), "names the field: {}", out.stderr);
    assert!(exists_in(&a, &uuid) && root_a.join("f.txt").exists());
    assert!(!root_b.join("f.txt").exists());
}

#[test]
fn test_move_refuses_a_sync_link_unless_unlinked() {
    let (a, root_a) = init_repo("mv_sync_a");
    let (b, _root_b) = init_repo("mv_sync_b");
    let (c, _root_c) = init_repo("mv_sync_c");
    let uuid = tracked_file(&a, &root_a, "f.txt", b"f");
    let other = create_metarecord(&c, &["tag:string=x"]);
    let out = mf(&["sync", "link", &a, &c, &uuid, &other]);
    assert_ok(&out);
    let link = out.stdout.trim().to_string();

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("--unlink"), "says how: {}", out.stderr);

    let out = mf(&["-u", &a, "move", "--to", &b, "--unlink", &uuid]);
    assert_ok(&out);
    assert!(exists_in(&b, &uuid) && exists_in(&c, &other), "C's record is left alone");
    let out = mf(&["sync", "status", &a, &c]);
    assert_ok(&out);
    assert!(!out.stdout.contains(&link), "the link is gone: {}", out.stdout);
}

/// When the file cannot be moved, its records go back where they were: each is
/// wholly in A or wholly in B.
#[cfg(unix)]
#[test]
fn test_move_puts_the_records_back_when_the_file_cannot_move() {
    use std::os::unix::fs::PermissionsExt;
    let (a, root_a) = init_repo("mv_fail_a");
    let (b, root_b) = init_repo("mv_fail_b");
    let uuid = tracked_file(&a, &root_a, "locked/f.txt", b"f");
    set_field(&a, &uuid, "rating:int=3");
    let locked = root_b.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(locked.join("probe"), b"").is_ok() {
        // Running as root: permissions do not stop anything.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }

    let out = mf(&["-u", &a, "move", "--to", &b, &uuid]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(root_a.join("locked/f.txt").exists(), "the file stayed");
    assert!(exists_in(&a, &uuid) && !exists_in(&b, &uuid), "and so did its record");
    assert_eq!(relative_path(&a, &uuid), "/locked/f.txt");
    assert_eq!(field_of(&a, &uuid, "rating"), serde_json::json!(3));
}

/// A tag moved with a record placed under it: the target needs the tag first,
/// the source must not lose it before the record — so the two move as one.
#[test]
fn test_move_takes_a_tag_with_the_records_placed_under_it() {
    let (a, root_a) = init_repo("mv_tree_a");
    let (b, _root_b) = init_repo("mv_tree_b");
    let mut pairs = Vec::new();
    for i in 0..4 {
        let tag = create_metarecord(&a, &[&format!("category:tree_ref=/t{i}")]);
        let file = tracked_file(&a, &root_a, &format!("f{i}.txt"), b"f");
        set_field(&a, &file, &format!("category:tree_ref={tag}/f{i}"));
        let ref_holder = create_metarecord(&a, &[&format!("about:ref={file}")]);
        pairs.push((tag, file, ref_holder));
    }
    let all: Vec<&str> =
        pairs.iter().flat_map(|(t, f, r)| [t.as_str(), f.as_str(), r.as_str()]).collect();
    let out = mf(&["-u", &a, "move", "--to", &b, &format!("uuid_in({})", all.join(", "))]);
    assert_ok(&out);
    for u in all {
        assert!(!exists_in(&a, u) && exists_in(&b, u), "{u} moved");
    }
}
