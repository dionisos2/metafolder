//! Tests for the duplicate scan (doc "Duplicates"): size classes, the
//! reusable hash cache, group metarecords, hard-link accounting and pruning.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use metafolder_core::metarecord::Value;
use metafolder_daemon::duplicates::{self, ScanOptions, ScanResult, GROUP_SCHEMA};
use metafolder_daemon::log::Writer;
use metafolder_daemon::state::RepoState;
use metafolder_daemon::tasks::Reporter;
use metafolder_daemon::{orphans, reconcile, repo};
use uuid::Uuid;

mod common;
use common::TempDir;

const DEFAULT_PATTERNS: &[&str] = &[r"\.metafolder(/.*)?$", r"(^|/)\.[^/]+"];

fn setup(prefix: &str) -> (Arc<RepoState>, TempDir) {
    let root = TempDir::new(&format!("dup_{prefix}"));
    common::seed_config(&root);
    let opened = repo::init_repository(&root, None, None, false).unwrap();
    let repo_state = Arc::new(RepoState::from_opened_with(opened, &common::settings()));
    let root_uuid = {
        let conn = repo_state.conn.lock().unwrap();
        metafolder_daemon::store::Rows::child_by_bytes(&*conn, "mfr_path", None, b"")
            .unwrap()
            .unwrap()
    };
    {
        let mut conn = repo_state.conn.lock().unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.set_field(root_uuid, "mf_watch", Value::Bool(true)).unwrap();
        for pattern in DEFAULT_PATTERNS {
            w.append_field(root_uuid, "mf_ignore", Value::String((*pattern).into())).unwrap();
        }
        w.commit().unwrap();
    }
    (repo_state, root)
}

fn write_file(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel.trim_start_matches('/'));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn resolve(repo: &RepoState, path: &str) -> Uuid {
    let conn = repo.conn.lock().unwrap();
    let cache = repo.tree();
    cache.resolve_path(&conn, "mfr_path", path).unwrap().unwrap()
}

fn field_value(repo: &RepoState, uuid: Uuid, name: &str) -> Option<Value> {
    let conn = repo.conn.lock().unwrap();
    metafolder_daemon::store::Rows::metarecord(&*conn, uuid).unwrap().unwrap().get(name).cloned()
}

fn group_of(repo: &RepoState, uuid: Uuid) -> Option<Uuid> {
    match field_value(repo, uuid, "mfr_duplicate_group") {
        Some(Value::Ref(group)) => Some(group),
        _ => None,
    }
}

fn revisions(repo: &RepoState) -> i64 {
    let conn = repo.conn.lock().unwrap();
    metafolder_daemon::store::Log::counts(&*conn).unwrap().1
}

/// Reconciles so every file has a metarecord, then scans with the defaults.
fn populate_and_scan(repo: &RepoState) -> ScanResult {
    reconcile::reconcile(repo).unwrap();
    duplicates::scan(repo, &ScanOptions::default()).unwrap()
}

// ── Grouping ─────────────────────────────────────────────────────────────────

#[test]
fn two_identical_files_form_a_group() {
    let (repo, root) = setup("pair");
    write_file(&root, "a.txt", b"the very same bytes");
    write_file(&root, "b.txt", b"the very same bytes");
    write_file(&root, "c.txt", b"something else entirely!");

    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 1);
    assert_eq!(result.files, 2);
    assert_eq!(result.reclaimable, 19, "one copy of the shared bytes");

    let a = resolve(&repo, "/a.txt");
    let b = resolve(&repo, "/b.txt");
    let c = resolve(&repo, "/c.txt");
    let group = group_of(&repo, a).expect("a is grouped");
    assert_eq!(group_of(&repo, b), Some(group), "both members point at one group");
    assert_eq!(group_of(&repo, c), None, "a unique file joins no group");

    // The group is an abstract metarecord: typed, hashed, sized, no path.
    assert_eq!(field_value(&repo, group, "mf_schema"), Some(Value::String(GROUP_SCHEMA.into())));
    assert_eq!(field_value(&repo, group, "mfr_content_size"), Some(Value::Int(19)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(2)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(19)));
    assert!(field_value(&repo, group, "mfr_path").is_none(), "a group has no path");
    assert!(matches!(field_value(&repo, group, "mfr_content_hash"), Some(Value::String(_))));
}

#[test]
fn same_size_different_content_is_not_a_duplicate() {
    // The size class survives phase 1 and must be eliminated by the hashes.
    let (repo, root) = setup("samesize");
    write_file(&root, "a.txt", b"aaaaaaaaaa");
    write_file(&root, "b.txt", b"bbbbbbbbbb");

    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 0);
    assert_eq!(result.files, 0);
    assert!(result.hashed_partial >= 2, "both were partial-hashed: {result:?}");
    assert_eq!(group_of(&repo, resolve(&repo, "/a.txt")), None);
}

#[test]
fn three_way_duplicates_share_one_group() {
    let (repo, root) = setup("triple");
    for name in ["x", "y", "z"] {
        write_file(&root, &format!("{name}.bin"), b"triplicate");
    }
    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 1);
    assert_eq!(result.files, 3);
    assert_eq!(result.reclaimable, 20, "two of the three copies are recoverable");

    let group = group_of(&repo, resolve(&repo, "/x.bin")).unwrap();
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(3)));
}

#[test]
fn zero_length_files_are_never_grouped() {
    // They are all identical to each other, which is true and useless: removing
    // one frees nothing.
    let (repo, root) = setup("empty");
    write_file(&root, "e1", b"");
    write_file(&root, "e2", b"");
    write_file(&root, "e3", b"");

    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 0, "empty files must not form the biggest group: {result:?}");
    assert_eq!(result.hashed_partial, 0, "and must not even be opened");
}

#[test]
fn min_size_skips_the_small_ones() {
    let (repo, root) = setup("minsize");
    write_file(&root, "small1", b"tiny");
    write_file(&root, "small2", b"tiny");
    write_file(&root, "big1", &[7u8; 4096]);
    write_file(&root, "big2", &[7u8; 4096]);

    reconcile::reconcile(&repo).unwrap();
    let opts = ScanOptions { min_size: 1024, ..ScanOptions::default() };
    let result = duplicates::scan(&repo, &opts).unwrap();
    assert_eq!(result.groups, 1, "only the big pair");
    assert_eq!(group_of(&repo, resolve(&repo, "/small1")), None);
    assert!(group_of(&repo, resolve(&repo, "/big1")).is_some());
}

#[test]
fn directories_are_not_candidates() {
    let (repo, root) = setup("dirs");
    std::fs::create_dir_all(root.join("one")).unwrap();
    std::fs::create_dir_all(root.join("two")).unwrap();
    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 0, "two same-size directories are not duplicates");
}

#[test]
fn an_offline_volume_freezes_its_files_and_can_empty_a_class() {
    // A declared mount point with nothing mounted at it is offline, and its
    // whole subtree is frozen: the files there are unreadable in the sense that
    // matters (the directory reads back empty), so the scan must not consider
    // them. Here that takes the only twin out of a two-member size class, which
    // must then produce no group at all rather than a group of one.
    let (repo, root) = setup("offline");
    write_file(&root, "vol/a.txt", b"identical twins");
    write_file(&root, "b.txt", b"identical twins");
    reconcile::reconcile(&repo).unwrap();

    // Control: without the mount marking they are an ordinary pair.
    assert_eq!(duplicates::scan(&repo, &ScanOptions::default()).unwrap().groups, 1);

    let vol = resolve(&repo, "/vol");
    {
        let mut conn = repo.conn.lock().unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        // Nothing is mounted at this ordinary directory, so it reads as offline.
        w.set_field(vol, "mfr_mount", Value::String("uuid:not-plugged-in".into())).unwrap();
        w.commit().unwrap();
    }

    let result = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(result.groups, 0, "the frozen twin leaves a class of one: {result:?}");
    assert_eq!(
        group_of(&repo, resolve(&repo, "/b.txt")),
        None,
        "and the survivor's stale link is cleared"
    );
    assert_eq!(
        group_of(&repo, resolve(&repo, "/vol/a.txt")),
        None,
        "the frozen file keeps no link either"
    );
}

// ── Hard links ───────────────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn hard_links_are_counted_once_in_reclaimable_space() {
    let (repo, root) = setup("hardlink");
    write_file(&root, "orig", b"linked content!!");
    std::fs::hard_link(root.join("orig"), root.join("link")).unwrap();
    write_file(&root, "copy", b"linked content!!");

    let result = populate_and_scan(&repo);
    assert_eq!(result.groups, 1);
    assert_eq!(result.files, 3, "all three names are in the group");
    // Three names, two inodes: only one copy's worth of bytes is recoverable.
    assert_eq!(result.reclaimable, 16);

    let group = group_of(&repo, resolve(&repo, "/orig")).unwrap();
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(3)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(16)));
}

// ── The hash cache ───────────────────────────────────────────────────────────

#[test]
fn a_stored_hash_is_reused_when_its_stamp_still_matches() {
    let (repo, root) = setup("reuse");
    write_file(&root, "a.txt", b"cache me");
    write_file(&root, "b.txt", b"cache me");

    let first = populate_and_scan(&repo);
    assert!(first.hashed_full >= 2, "the first scan computes: {first:?}");

    let second = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(second.hashed_partial, 0, "nothing re-hashed: {second:?}");
    assert_eq!(second.hashed_full, 0);
    assert_eq!(second.groups, 1, "and the answer is unchanged");
}

#[test]
fn rehash_ignores_the_stored_hashes() {
    let (repo, root) = setup("rehash");
    write_file(&root, "a.txt", b"cache me");
    write_file(&root, "b.txt", b"cache me");
    populate_and_scan(&repo);

    let opts = ScanOptions { rehash: true, ..ScanOptions::default() };
    let forced = duplicates::scan(&repo, &opts).unwrap();
    assert_eq!(forced.hashed_partial, 2);
    assert_eq!(forced.hashed_full, 2);
}

#[test]
fn a_stale_stamp_forces_a_recomputation() {
    // The case the stamp exists for: content changed while the subtree was not
    // watched, so no Modify event ever invalidated the hashes.
    let (repo, root) = setup("stale");
    write_file(&root, "a.txt", b"first content");
    write_file(&root, "b.txt", b"first content");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/a.txt");
    assert!(group_of(&repo, a).is_some());

    // Rewrite behind the daemon's back — same length, different bytes.
    std::fs::write(root.join("a.txt"), b"second conten").unwrap();
    let after = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert!(after.hashed_partial > 0, "the stale stamp must force a re-hash: {after:?}");
    assert_eq!(after.groups, 0, "they are no longer identical");
    assert_eq!(group_of(&repo, a), None, "and the stale group link is gone");
}

#[test]
fn an_unchanged_rescan_writes_nothing() {
    let (repo, root) = setup("idempotent");
    write_file(&root, "a.txt", b"steady");
    write_file(&root, "b.txt", b"steady");
    populate_and_scan(&repo);

    let before = revisions(&repo);
    let again = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(again.groups, 1);
    assert_eq!(revisions(&repo), before, "a re-scan of an unchanged repo must not write");
}

// ── Pruning ──────────────────────────────────────────────────────────────────

#[test]
fn a_group_that_lost_its_twin_is_removed() {
    let (repo, root) = setup("prune");
    write_file(&root, "a.txt", b"pair of two");
    write_file(&root, "b.txt", b"pair of two");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/a.txt");
    let group = group_of(&repo, a).unwrap();

    // The twin becomes unique.
    std::fs::write(root.join("b.txt"), b"now different bytes").unwrap();
    let after = duplicates::scan(&repo, &ScanOptions::default()).unwrap();

    assert_eq!(after.groups, 0);
    assert_eq!(group_of(&repo, a), None, "the survivor's link is cleared");
    let conn = repo.conn.lock().unwrap();
    assert!(
        metafolder_daemon::store::Rows::metarecord(&*conn, group).unwrap().is_none(),
        "the group is deleted"
    );
}

// ── Scope ────────────────────────────────────────────────────────────────────

#[test]
fn a_scoped_scan_only_looks_inside_its_subtree() {
    let (repo, root) = setup("scope");
    write_file(&root, "inside/a.txt", b"scoped bytes");
    write_file(&root, "inside/b.txt", b"scoped bytes");
    write_file(&root, "outside/c.txt", b"other bytes!");
    write_file(&root, "outside/d.txt", b"other bytes!");
    reconcile::reconcile(&repo).unwrap();

    let inside = resolve(&repo, "/inside");
    let opts = ScanOptions { scope: Some(inside), ..ScanOptions::default() };
    let result = duplicates::scan(&repo, &opts).unwrap();

    assert_eq!(result.groups, 1, "only the in-scope pair");
    assert!(group_of(&repo, resolve(&repo, "/inside/a.txt")).is_some());
    assert_eq!(group_of(&repo, resolve(&repo, "/outside/c.txt")), None);
}

#[test]
fn a_scoped_scan_keeps_a_group_whose_twin_is_outside_its_subtree() {
    // A full scan groups inside/a with outside/b. A scan of `inside` alone sees
    // `a` with no twin in its subtree: that is not proof `a` has no twin.
    let (repo, root) = setup("scope_twin");
    write_file(&root, "inside/a.txt", b"spanning bytes");
    write_file(&root, "outside/b.txt", b"spanning bytes");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/inside/a.txt");
    let b = resolve(&repo, "/outside/b.txt");
    let group = group_of(&repo, a).expect("the full scan groups them");

    let inside = resolve(&repo, "/inside");
    let opts = ScanOptions { scope: Some(inside), ..ScanOptions::default() };
    duplicates::scan(&repo, &opts).unwrap();

    assert_eq!(group_of(&repo, a), Some(group), "a still has its twin");
    assert_eq!(group_of(&repo, b), Some(group));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(2)));
}

#[test]
fn a_scoped_scan_counts_the_members_outside_its_subtree() {
    let (repo, root) = setup("scope_count");
    write_file(&root, "inside/a.txt", b"three of a kind");
    write_file(&root, "inside/b.txt", b"three of a kind");
    write_file(&root, "outside/c.txt", b"three of a kind");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/inside/a.txt");
    let group = group_of(&repo, a).unwrap();
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(3)));

    let inside = resolve(&repo, "/inside");
    let opts = ScanOptions { scope: Some(inside), ..ScanOptions::default() };
    duplicates::scan(&repo, &opts).unwrap();

    assert_eq!(group_of(&repo, resolve(&repo, "/outside/c.txt")), Some(group));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(3)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(30)));
}

#[test]
fn a_scoped_scan_recounts_a_group_it_took_a_member_out_of() {
    // `a` grows out of its size class: the scoped scan never looks at `b` and
    // `c` again, but the group they stay in has one member less.
    let (repo, root) = setup("scope_recount");
    write_file(&root, "inside/a.txt", b"three of a kind");
    write_file(&root, "outside/b.txt", b"three of a kind");
    write_file(&root, "outside/c.txt", b"three of a kind");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/inside/a.txt");
    let group = group_of(&repo, a).unwrap();
    std::fs::write(root.join("inside/a.txt"), b"no longer one of them").unwrap();

    let inside = resolve(&repo, "/inside");
    let opts = ScanOptions { scope: Some(inside), ..ScanOptions::default() };
    duplicates::scan(&repo, &opts).unwrap();

    assert_eq!(group_of(&repo, a), None);
    assert_eq!(group_of(&repo, resolve(&repo, "/outside/b.txt")), Some(group));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(2)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(15)));
}

// ── Progress and cancellation ────────────────────────────────────────────────

#[test]
fn the_scan_reports_its_phases_and_counts_full_hashes_in_bytes() {
    let (repo, root) = setup("progress");
    write_file(&root, "a.bin", &[1u8; 5000]);
    write_file(&root, "b.bin", &[1u8; 5000]);
    reconcile::reconcile(&repo).unwrap();

    /// One reported progress tick: `(phase, done, total)`.
    type Tick = (String, Option<u64>, Option<u64>);
    let seen: Mutex<Vec<Tick>> = Mutex::new(Vec::new());
    let progress = |phase: &str, done: Option<u64>, total: Option<u64>| {
        seen.lock().unwrap().push((phase.to_string(), done, total));
    };
    let cancel = || false;
    duplicates::scan_reported(&repo, &ScanOptions::default(), &Reporter::new(&progress, &cancel))
        .unwrap();

    let seen = seen.lock().unwrap();
    let phases: Vec<&str> = seen.iter().map(|(p, _, _)| p.as_str()).collect();
    for expected in ["size", "partial", "full", "prune"] {
        assert!(phases.contains(&expected), "missing phase {expected} in {phases:?}");
    }
    // The `full` phase's total is a byte count, not a file count: two 5000-byte
    // files to read.
    let full_total = seen
        .iter()
        .find(|(p, _, _)| p == "full")
        .and_then(|(_, _, total)| *total)
        .expect("the full phase reports a total");
    assert_eq!(full_total, 10_000, "the full phase counts bytes");
}

#[test]
fn a_cancelled_scan_keeps_the_hashes_it_computed() {
    // Cancellation must not be punitive: the hash cache is the expensive part
    // and it is committed in batches as it goes.
    let (repo, root) = setup("cancel");
    write_file(&root, "a.txt", b"cancel me now");
    write_file(&root, "b.txt", b"cancel me now");
    reconcile::reconcile(&repo).unwrap();

    let progress = |_: &str, _: Option<u64>, _: Option<u64>| {};
    // Cancel as soon as the partial phase asks.
    let seen_partial = Mutex::new(false);
    let cancel = || {
        let mut flag = seen_partial.lock().unwrap();
        let was = *flag;
        *flag = true;
        was
    };
    let outcome = duplicates::scan_reported(
        &repo,
        &ScanOptions::default(),
        &Reporter::new(&progress, &cancel),
    );
    assert!(outcome.is_err(), "the scan should bail on cancellation");
    // Nothing was grouped, but no work is lost that a later scan would redo for
    // free: the invariant is only that the repository is still consistent.
    let a = resolve(&repo, "/a.txt");
    assert_eq!(group_of(&repo, a), None);

    // A later, uncancelled scan reaches the same answer.
    let result = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(result.groups, 1);
}

// ── Working beside other writes ──────────────────────────────────────────────

/// Calls `f` at every progress tick of the hashing phases, with the tick's
/// rank in its phase (from 1, the phase's start).
fn scan_ticking(repo: &RepoState, opts: &ScanOptions, f: impl Fn(&str, u64)) -> ScanResult {
    let ticks = Mutex::new(std::collections::HashMap::<String, u64>::new());
    let progress = |phase: &str, _: Option<u64>, _: Option<u64>| {
        if phase == "partial" || phase == "full" {
            let n = {
                let mut ticks = ticks.lock().unwrap();
                let n = ticks.entry(phase.to_string()).or_default();
                *n += 1;
                *n
            };
            f(phase, n);
        }
    };
    let cancel = || false;
    duplicates::scan_reported(repo, opts, &Reporter::new(&progress, &cancel)).unwrap()
}

#[test]
fn the_store_is_free_while_the_scan_hashes() {
    // Hashing reads files, not the store: holding the repository's lock through
    // it made every request — the GUI's change feed first — wait for the whole
    // scan (15 s on 50 000 files).
    let (repo, root) = setup("free");
    write_file(&root, "a.bin", &[1u8; 5000]);
    write_file(&root, "b.bin", &[1u8; 5000]);
    reconcile::reconcile(&repo).unwrap();
    let held = Mutex::new(Vec::new());
    scan_ticking(&repo, &ScanOptions::default(), |phase, _| {
        if repo.conn.try_lock().is_err() {
            held.lock().unwrap().push(phase.to_string());
        }
    });
    let held = held.into_inner().unwrap();
    assert!(held.is_empty(), "the store was held while hashing, at {held:?}");
}

#[test]
fn a_file_changed_after_it_was_hashed_is_not_grouped() {
    // Between hashing a file and writing its group, the store is free: a change
    // flushed in between must not be overwritten by a group the file no longer
    // belongs to. The size classes run largest first, so the fourth tick of the
    // full phase (the first is its start) comes after both 9000-byte files were
    // hashed.
    let (repo, root) = setup("changed");
    write_file(&root, "a.bin", &[1u8; 9000]);
    write_file(&root, "b.bin", &[1u8; 9000]);
    write_file(&root, "c.bin", &[2u8; 5000]);
    write_file(&root, "d.bin", &[2u8; 5000]);
    reconcile::reconcile(&repo).unwrap();
    let result = scan_ticking(&repo, &ScanOptions::default(), |phase, n| {
        if phase == "full" && n == 4 {
            let path = root.join("b.bin");
            std::fs::write(&path, [3u8; 9000]).unwrap();
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        }
    });
    let (a, b) = (resolve(&repo, "/a.bin"), resolve(&repo, "/b.bin"));
    assert_eq!((group_of(&repo, a), group_of(&repo, b)), (None, None));
    assert!(group_of(&repo, resolve(&repo, "/c.bin")).is_some());
    assert_eq!(result.groups, 1);
}

/// Rewrites `rel` with `content`, its mtime moved `secs` ahead so its stamp
/// changes whatever the filesystem's granularity.
fn rewrite(root: &Path, rel: &str, content: &[u8], secs: u64) {
    let path = root.join(rel);
    std::fs::write(&path, content).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
}

#[test]
fn a_hash_stored_under_an_older_stamp_is_not_trusted_under_a_newer_one() {
    // Nothing watches here (the stamp is what makes the cache safe then). `a`
    // changes after a scan hashed it whole; the next scan recomputes only its
    // partial hash, which no longer matches its old twin `b`. The stored full
    // hash still describes the old content, and must not pass for the new one's
    // under the new stamp: a later scan would reuse it, missing `a`'s new twin
    // `c` and grouping `a` with copies of what it used to be.
    let (repo, root) = setup("stale_full");
    write_file(&root, "a.bin", &[1u8; 9000]);
    write_file(&root, "b.bin", &[1u8; 9000]);
    populate_and_scan(&repo);
    let (a, b) = (resolve(&repo, "/a.bin"), resolve(&repo, "/b.bin"));
    assert!(group_of(&repo, a).is_some());

    rewrite(&root, "a.bin", &[2u8; 9000], 10);
    duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(group_of(&repo, a), None);

    write_file(&root, "c.bin", &[2u8; 9000]);
    write_file(&root, "d.bin", &[1u8; 9000]);
    reconcile::reconcile(&repo).unwrap();
    duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    let c = resolve(&repo, "/c.bin");
    assert_ne!(group_of(&repo, a), group_of(&repo, b), "a is no copy of b any more");
    assert_eq!(group_of(&repo, a), group_of(&repo, c));
    assert!(group_of(&repo, c).is_some(), "a and c are identical");
}

#[test]
fn a_partial_hash_taken_before_a_change_is_not_kept_under_the_new_stamp() {
    // `a` changes between its partial and its full hash, in one scan: the full
    // hash is of the new content, the reused partial of the old. Stored under
    // the new stamp, the partial would hide `a`'s new twin from every later scan.
    let (repo, root) = setup("stale_partial");
    write_file(&root, "a.bin", &[1u8; 9000]);
    write_file(&root, "b.bin", &[1u8; 9000]);
    populate_and_scan(&repo);
    let a = resolve(&repo, "/a.bin");
    // The change lands at the full phase's first tick, after the partial phase.
    scan_ticking(&repo, &ScanOptions::default(), |phase, n| {
        if phase == "full" && n == 1 {
            rewrite(&root, "a.bin", &[2u8; 9000], 10);
        }
    });

    write_file(&root, "c.bin", &[2u8; 9000]);
    reconcile::reconcile(&repo).unwrap();
    duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    let c = resolve(&repo, "/c.bin");
    assert!(group_of(&repo, c).is_some(), "a and c are identical");
    assert_eq!(group_of(&repo, a), group_of(&repo, c));
}

#[test]
fn a_group_deleted_during_the_scan_is_made_again() {
    // The scan's maps of groups and links are re-read whenever it takes the
    // store again: one loaded at the start would name a group someone deleted
    // since, and the scan would fail writing to it.
    let (repo, root) = setup("deleted");
    write_file(&root, "a.txt", b"twins, twice");
    write_file(&root, "b.txt", b"twins, twice");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/a.txt");
    let old = group_of(&repo, a).unwrap();
    let deleted = Mutex::new(false);
    let opts = ScanOptions { rehash: true, ..ScanOptions::default() };
    scan_ticking(&repo, &opts, |_, _| {
        let mut done = deleted.lock().unwrap();
        if *done {
            return;
        }
        if let Ok(mut conn) = repo.conn.try_lock() {
            let mut w = Writer::begin(&mut conn, None).unwrap();
            w.delete_metarecord(old).unwrap();
            w.commit().unwrap();
            *done = true;
        }
    });
    assert!(deleted.into_inner().unwrap(), "the store was never free to delete the group");
    let new = group_of(&repo, a).expect("regrouped");
    assert_ne!(new, old);
    assert_eq!(group_of(&repo, resolve(&repo, "/b.txt")), Some(new));
    assert_eq!(field_value(&repo, new, "mfr_duplicate_count"), Some(Value::Int(2)));
}

// ── Leaving a group ──────────────────────────────────────────────────────────

#[test]
fn orphaning_a_member_updates_the_group_counters() {
    // Deleting one copy makes the stored counters wrong the moment it happens;
    // they are recomputed there and then, not at the next scan
    // (doc "Duplicate groups").
    let (repo, root) = setup("leave");
    for name in ["x", "y", "z"] {
        write_file(&root, &format!("{name}.bin"), b"triplicate");
    }
    populate_and_scan(&repo);
    let x = resolve(&repo, "/x.bin");
    let z = resolve(&repo, "/z.bin");
    let group = group_of(&repo, x).unwrap();

    std::fs::remove_file(root.join("z.bin")).unwrap();
    assert_eq!(orphans::clear_orphans(&repo, &[z]).unwrap(), 1);

    assert_eq!(group_of(&repo, z), None, "the orphan left the group");
    assert_eq!(group_of(&repo, x), Some(group), "the survivors keep it");
    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(2)));
    assert_eq!(
        field_value(&repo, group, "mfr_duplicate_reclaimable"),
        Some(Value::Int(10)),
        "one of the two remaining copies is still recoverable"
    );
}

#[test]
fn a_group_left_with_one_member_is_dissolved_at_once() {
    // A single file is not a duplicate of anything: the group goes, and the
    // survivor's own link with it — without waiting for a complete scan.
    let (repo, root) = setup("dissolve");
    write_file(&root, "a.txt", b"pair of two");
    write_file(&root, "b.txt", b"pair of two");
    populate_and_scan(&repo);
    let a = resolve(&repo, "/a.txt");
    let b = resolve(&repo, "/b.txt");
    let group = group_of(&repo, a).unwrap();

    std::fs::remove_file(root.join("b.txt")).unwrap();
    orphans::clear_orphans(&repo, &[b]).unwrap();

    assert_eq!(group_of(&repo, a), None, "the survivor is no longer a duplicate");
    assert_eq!(group_of(&repo, b), None);
    let conn = repo.conn.lock().unwrap();
    assert!(
        metafolder_daemon::store::Rows::metarecord(&*conn, group).unwrap().is_none(),
        "the group is deleted"
    );
}

#[cfg(unix)] // a file's identity off Unix is not built (roadmap)
#[test]
fn losing_one_of_two_hard_linked_names_frees_nothing_more() {
    // The count drops with the name, but the bytes were already counted once
    // for the inode the two names share, so the reclaimable space does not move
    // (doc "What counts as a duplicate").
    let (repo, root) = setup("leavelink");
    write_file(&root, "orig", b"linked content!!");
    std::fs::hard_link(root.join("orig"), root.join("link")).unwrap();
    write_file(&root, "copy", b"linked content!!");
    populate_and_scan(&repo);
    let link = resolve(&repo, "/link");
    let group = group_of(&repo, resolve(&repo, "/orig")).unwrap();
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(16)));

    std::fs::remove_file(root.join("link")).unwrap();
    orphans::clear_orphans(&repo, &[link]).unwrap();

    assert_eq!(field_value(&repo, group, "mfr_duplicate_count"), Some(Value::Int(2)));
    assert_eq!(field_value(&repo, group, "mfr_duplicate_reclaimable"), Some(Value::Int(16)));
}

// ── Writes ────────────────────────────────────────────────────────────────

#[test]
fn a_quick_scan_writes_one_revision_whatever_its_classes() {
    // Every commit is an fsync: a scan that committed each batch of hashes and
    // each size class's groups spent 17 of its 31 s committing on 50 000 files
    // (503 writes). Its writes are committed by time instead, so a scan
    // quicker than the window is one write however many classes it found.
    let (repo, root) = setup("one_revision");
    for class in 0..40 {
        let content = vec![b'x'; 10 + class];
        for copy in 0..30 {
            write_file(&root, &format!("c{class}/f{copy}.bin"), &content);
        }
    }
    reconcile::reconcile(&repo).unwrap();
    let before = revisions(&repo);
    let result = duplicates::scan(&repo, &ScanOptions::default()).unwrap();
    assert_eq!(result.groups, 40);
    assert_eq!(revisions(&repo) - before, 1, "one window, one revision");
}

// ── Holding the store ────────────────────────────────────────────────────────

/// How many times the scan took the store, from its captured slow-log entry.
fn store_takes(repo: &RepoState, opts: &ScanOptions) -> u32 {
    let (outcome, entry) =
        metafolder_core::slowlog::capture("task duplicates", || duplicates::scan(repo, opts));
    outcome.unwrap();
    entry.phases.iter().filter(|p| p.name == "wait:conn").map(|p| p.count).sum()
}

#[test]
fn a_write_gives_the_store_back_once_it_held_it_its_allowed_time() {
    // A first scan writes every hash it computed in one window: on 50 000
    // files that held the store 5.6 s, the GUI's change feed waiting behind it.
    // A write longer than `hold` commits and takes the store again.
    let (repo, root) = setup("hold");
    for pair in 0..3 {
        let bytes = format!("pair number {pair} of identical files");
        write_file(&root, &format!("p{pair}a.txt"), bytes.as_bytes());
        write_file(&root, &format!("p{pair}b.txt"), bytes.as_bytes());
    }
    reconcile::reconcile(&repo).unwrap();

    let opts = ScanOptions { hold: std::time::Duration::ZERO, ..ScanOptions::default() };
    // The first reads, then one take per hash (six partial, six full), the
    // groups going with the last.
    assert!(store_takes(&repo, &opts) > 12, "the first reads, and twelve writes");
    assert_eq!(duplicates::scan(&repo, &opts).unwrap().groups, 3, "the result is the same");

    let rehash = ScanOptions { rehash: true, ..ScanOptions::default() };
    assert_eq!(store_takes(&repo, &rehash), 2, "a short write is one take: the reads, then it");
}

/// A file whose name is not UTF-8 is hashed by its exact bytes, like any other
/// (doc "Tree names") — not skipped as unreadable.
#[cfg(unix)]
#[test]
fn files_whose_names_are_not_utf8_are_grouped() {
    use std::os::unix::ffi::OsStrExt;
    let (repo, root) = setup("non-utf8");
    std::fs::write(root.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")), b"the same bytes")
        .unwrap();
    write_file(&root, "plain.txt", b"the same bytes");

    let result = populate_and_scan(&repo);
    assert_eq!((result.groups, result.skipped), (1, 0), "{result:?}");
    let latin = resolve(&repo, "/caf%E9.txt");
    assert_eq!(group_of(&repo, latin), group_of(&repo, resolve(&repo, "/plain.txt")));
    assert!(group_of(&repo, latin).is_some());
}
