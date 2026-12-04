//! The storage boundary's contract (doc "The storage boundary"): what any backend of
//! `metafolder_daemon::store::Store` must
//! answer, asked only through the traits. The key-value store is the one
//! backend; a second one would run this same file.

use metafolder_core::metarecord::{Field, Value};
use metafolder_daemon::forest::NameFolding;
use metafolder_daemon::kvstore::KvStore;
use metafolder_daemon::log::Writer;
use metafolder_daemon::store::Handle;
use metafolder_daemon::store::Store;
use uuid::Uuid;

mod common;
use common::TempDir;

/// An empty store, and the directory it lives in (removed when dropped).
fn open() -> (Handle, TempDir) {
    let dir = TempDir::new("store-contract-kv");
    (Box::new(KvStore::open_unsynced(dir.path()).unwrap()), dir)
}

fn tref(parent: Option<Uuid>, name: &str) -> Field {
    Field::new("loc", Value::TreeRef { parent, name: name.into() })
}

/// A root, a child with two string rows, and a later write rewriting one
/// field: three operations over two writes.
fn fixture() -> (Handle, TempDir, Uuid, Uuid) {
    let (mut conn, dir) = open();
    let mut w = Writer::begin(&mut conn, None).unwrap();
    let root = w.create_metarecord(vec![tref(None, "root")]).unwrap().uuid;
    let child = w
        .create_metarecord(vec![
            tref(Some(root), "child"),
            Field::new("tag", Value::String("a".into())),
            Field::new("tag", Value::String("b".into())),
        ])
        .unwrap()
        .uuid;
    w.commit().unwrap();
    let mut w = Writer::begin(&mut conn, None).unwrap();
    w.set_field(child, "rating", Value::Int(3)).unwrap();
    w.commit().unwrap();
    (conn, dir, root, child)
}

#[test]
fn rows_answer_what_was_written() {
    let (conn, _dir, root, child) = fixture();
    let store: &dyn Store = &conn;

    let rows = store.rows(child).unwrap();
    // The order of a metarecord's rows is unspecified (doc "Fields and values").
    let mut names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["loc", "rating", "tag", "tag"]);
    let tags = store.rows_named(child, "tag").unwrap();
    let mut tag_values: Vec<String> = tags.iter().map(|r| format!("{:?}", r.value)).collect();
    tag_values.sort();
    assert_eq!(
        tag_values,
        [format!("{:?}", Value::String("a".into())), format!("{:?}", Value::String("b".into()))]
    );
    assert!(store.rows_named(child, "none").unwrap().is_empty());
    let mut field: Vec<(Uuid, String)> = store
        .holders("tag")
        .unwrap()
        .into_iter()
        .flat_map(|u| {
            store
                .rows_named(u, "tag")
                .unwrap()
                .into_iter()
                .map(move |r| (u, format!("{:?}", r.value)))
        })
        .collect();
    field.sort();
    assert_eq!(
        field,
        [
            (child, format!("{:?}", Value::String("a".into()))),
            (child, format!("{:?}", Value::String("b".into())))
        ]
    );
    assert!(store.rows(Uuid::new_v4()).unwrap().is_empty());

    assert!(store.version(child).unwrap().is_some());
    assert_eq!(store.version(Uuid::new_v4()).unwrap(), None);

    let mut all = store.metarecords().unwrap();
    all.sort();
    let mut want = vec![root, child];
    want.sort();
    assert_eq!(all, want);
}

#[test]
fn scans_cover_every_row() {
    let (conn, _dir, root, child) = fixture();
    let store: &dyn Store = &conn;
    let mut seen = Vec::new();
    store
        .for_each_row(&mut |uuid, row| {
            seen.push((uuid, row.name));
            Ok(())
        })
        .unwrap();
    assert_eq!(seen.len(), 5);
    assert_eq!(seen.iter().filter(|(u, _)| *u == root).count(), 1);
    assert_eq!(seen.iter().filter(|(u, _)| *u == child).count(), 4);

    let forest = store.forest().unwrap();
    let mut placed: Vec<(Uuid, Option<Uuid>)> = forest.iter().map(|t| (t.uuid, t.parent)).collect();
    placed.sort();
    let mut want = vec![(root, None), (child, Some(root))];
    want.sort();
    assert_eq!(placed, want);
}

#[test]
fn the_log_walks_back_from_head() {
    let (conn, _dir, _, child) = fixture();
    let store: &dyn Store = &conn;
    let head = store.head().unwrap().expect("a head after three writes");
    let last = store.op(head).unwrap().expect("the head operation");
    assert_eq!(last.entity_uuid, child);
    assert_eq!(last.field_name.as_deref(), Some("rating"));
    // The log keeps what a write took off: no state a write left, and no
    // version (doc "Log storage").
    assert!(store.before_rows(head).unwrap().is_empty(), "no rating before");
    assert!(store.added(head).unwrap().is_empty(), "not an append");

    // The read back from HEAD: newest first, bounded or whole.
    let back = store.ops_back(head, None).unwrap();
    assert_eq!(back.len(), 3);
    assert_eq!(back[0].id, head, "newest first");
    assert!(back.windows(2).all(|w| w[0].id > w[1].id));
    assert_eq!(store.ops_back(head, Some(2)).unwrap().len(), 2, "bounded");
    assert_eq!(store.ops_back(back[1].id, None).unwrap().len(), 2, "from an older operation");
    assert_eq!(store.first_op().unwrap(), Some(back[2].id), "the oldest operation");
}

// ── Writing ───────────────────────────────────────────────────────────────────

use metafolder_daemon::log::{OpType, Retention};
use metafolder_daemon::store::{Begin, LogContextMeta, NewOp};

fn empty() -> (Handle, TempDir) {
    open()
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

#[test]
fn a_row_is_deleted_by_its_value() {
    let (mut conn, _dir) = empty();
    let m = Uuid::new_v4();
    {
        let tx = conn.begin_write().unwrap();
        tx.create_metarecord(m).unwrap();
        tx.insert_row(m, "k", &s("a")).unwrap();
        tx.insert_row(m, "k", &s("b")).unwrap();
        tx.insert_row(m, "j", &s("b")).unwrap();
        tx.delete_row(m, "k", &s("b")).unwrap();
        // A value the metarecord does not hold under that name: nothing goes.
        tx.delete_row(m, "k", &s("zzz")).unwrap();
        tx.delete_row(m, "other", &s("b")).unwrap();
        tx.commit().unwrap();
    }
    let tx = conn.begin_write().unwrap();
    let mut rows: Vec<(String, String)> =
        tx.rows(m).unwrap().iter().map(|r| (r.name.clone(), format!("{:?}", r.value))).collect();
    rows.sort();
    assert_eq!(
        rows,
        [("j".to_string(), format!("{:?}", s("b"))), ("k".to_string(), format!("{:?}", s("a")))]
    );
    // What was deleted can be written again.
    tx.insert_row(m, "k", &s("b")).unwrap();
    assert_eq!(tx.rows_named(m, "k").unwrap().len(), 2);
    tx.commit().unwrap();
}

#[test]
fn a_forest_position_and_a_path_are_taken_once() {
    let (mut conn, _dir) = empty();
    let (root, x, y) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let tx = conn.begin_write().unwrap();
    for u in [root, x, y] {
        tx.create_metarecord(u).unwrap();
    }
    tx.insert_row(root, "loc", &Value::TreeRef { parent: None, name: "r".into() }).unwrap();
    let under = |name: &str| Value::TreeRef { parent: Some(root), name: name.into() };
    tx.insert_row(x, "loc", &under("n")).unwrap();
    assert!(tx.insert_row(y, "loc", &under("n")).is_err(), "position taken");
    tx.insert_row(y, "loc", &under("m")).unwrap();
    let path = |name: &str| Value::TreeRef { parent: None, name: name.into() };
    tx.insert_row(x, "mfr_path", &path("p")).unwrap();
    assert!(tx.insert_row(x, "mfr_path", &path("q")).is_err(), "one path per metarecord");
    let mut kids = tx.children("loc", root).unwrap();
    kids.sort();
    let mut want = vec![(x, "n".to_string()), (y, "m".to_string())];
    want.sort();
    assert_eq!(kids, want);
}

#[test]
fn removing_a_metarecord_takes_its_rows() {
    let (mut conn, _dir) = empty();
    let m = Uuid::new_v4();
    let tx = conn.begin_write().unwrap();
    tx.create_metarecord(m).unwrap();
    let empty = tx.version(m).unwrap().expect("a metarecord without rows has a version");
    tx.insert_row(m, "k", &Value::Int(1)).unwrap();
    assert_ne!(tx.version(m).unwrap(), Some(empty), "the version follows the rows");
    tx.insert_row(m, "j", &Value::Int(2)).unwrap();
    assert_eq!(tx.holders("k").unwrap(), [m]);
    assert_eq!(tx.value_types("k").unwrap(), ["int"]);
    tx.delete_rows(m, Some("j")).unwrap();
    assert_eq!(tx.rows(m).unwrap().len(), 1);
    tx.remove_metarecord(m).unwrap();
    assert_eq!(tx.version(m).unwrap(), None);
    assert!(tx.holders("k").unwrap().is_empty());
}

#[test]
fn appended_operations_chain_from_head() {
    let (mut conn, _dir) = empty();
    let m = Uuid::new_v4();
    let op = |field: &str| NewOp {
        op_type: OpType::AppendField,
        entity: m,
        field_name: Some(field.into()),
        before: Vec::new(),
        after: vec![metafolder_daemon::rows::FieldRow { name: field.into(), value: Value::Int(3) }],
        reverts_op_id: None,
        origin: None,
    };
    let log_context = |name: &str| LogContextMeta {
        name: name.into(),
        description: None,
        parent: None,
        created: 1_000,
    };
    let first = {
        let tx = conn.begin_write().unwrap();
        let rev = tx.create_log_context(&log_context("one")).unwrap();
        let last = tx.append_ops(rev, 1_000, &[op("a"), op("b")]).unwrap();
        tx.set_head(Some(last)).unwrap();
        tx.commit().unwrap();
        last
    };
    let tx = conn.begin_write().unwrap();
    assert_eq!(tx.head().unwrap(), Some(first));
    let rev = tx.create_log_context(&log_context("two")).unwrap();
    let last = tx.append_ops(rev, 2_000, &[op("c")]).unwrap();
    tx.set_head(Some(last)).unwrap();
    let c = tx.op(last).unwrap().unwrap();
    assert_eq!((c.id, c.log_context_id, c.field_name.as_deref()), (first + 1, rev, Some("c")));
    assert_eq!(c.timestamp, 2_000);
    assert_eq!(tx.added(last).unwrap()[0].value, Value::Int(3));
    let b = tx.op(first).unwrap().unwrap();
    assert_eq!(b.field_name.as_deref(), Some("b"));
    assert_eq!(tx.op(first - 1).unwrap().unwrap().field_name.as_deref(), Some("a"));
    assert_eq!(tx.trim(Retention::UNLIMITED, last).unwrap(), 0);
    tx.commit().unwrap();
}

#[test]
fn an_uncommitted_transaction_leaves_nothing() {
    let (mut conn, _dir) = empty();
    let m = Uuid::new_v4();
    {
        let tx = conn.begin_write().unwrap();
        tx.create_metarecord(m).unwrap();
        tx.insert_row(m, "k", &Value::Int(1)).unwrap();
    }
    let store: &dyn Store = &conn;
    assert_eq!(store.version(m).unwrap(), None);
    assert!(store.metarecords().unwrap().is_empty());
}

#[test]
fn clearing_takes_every_metarecord() {
    let (mut conn, _dir, _, _) = fixture();
    let tx = conn.begin_write().unwrap();
    tx.clear_metarecords().unwrap();
    assert!(tx.metarecords().unwrap().is_empty());
}

#[test]
fn the_log_lists_its_lines_and_log_contexts() {
    let (conn, _dir, _, _) = fixture();
    let store: &dyn Store = &conn;
    let head = store.head().unwrap().unwrap();
    let back = store.ops_back(head, None).unwrap();
    assert_eq!(back.len(), 3);
    let all = store.all_ops().unwrap();
    assert_eq!(
        all.iter().map(|o| o.id).rev().collect::<Vec<_>>(),
        back.iter().map(|o| o.id).collect::<Vec<_>>()
    );

    let log_contexts: Vec<i64> = {
        let mut r: Vec<i64> = all.iter().map(|o| o.log_context_id).collect();
        r.dedup();
        r
    };
    assert_eq!(log_contexts.len(), 2);
    let meta = store.log_contexts(&[log_contexts[0], log_contexts[1], 999_999]).unwrap();
    assert_eq!(meta.len(), 2, "an id naming no log context is left out");
    assert!(meta[&log_contexts[0]].created <= meta[&log_contexts[1]].created);
    assert_eq!(all[0].origin, None, "a client's write");
    assert!(all[0].timestamp <= all[2].timestamp);
    // Counted by entry: the two creations, alike but for their target, are one
    // (doc "Log storage").
    assert_eq!(store.counts().unwrap(), (2, 2));
}

#[test]
fn a_log_context_names_its_operations_and_its_children() {
    let (mut conn, _dir, _, child) = fixture();
    let store: &dyn Store = &conn;
    let all = store.all_ops().unwrap();
    let (first, second) = (all[0].log_context_id, all[2].log_context_id);
    let ids =
        |ops: Vec<metafolder_daemon::log::OpRow>| ops.iter().map(|o| o.id).collect::<Vec<_>>();
    assert_eq!(ids(store.log_context_ops(first).unwrap()), [all[0].id, all[1].id]);
    assert_eq!(ids(store.log_context_ops(second).unwrap()), [all[2].id]);
    assert!(store.log_context_ops(999_999).unwrap().is_empty());
    assert_eq!(store.log_context_first_op(first).unwrap(), Some(all[0].id));
    assert_eq!(store.log_context_first_op(999_999).unwrap(), None);
    assert_eq!(ids(store.entity_ops_after(child, 0).unwrap()), [all[1].id, all[2].id]);
    assert_eq!(ids(store.entity_ops_after(child, all[1].id).unwrap()), [all[2].id]);

    let tx = conn.begin_write().unwrap();
    let meta = |parent| LogContextMeta { name: "x".into(), description: None, parent, created: 0 };
    let run = tx.create_log_context(&meta(None)).unwrap();
    let (a, b) = (
        tx.create_log_context(&meta(Some(run))).unwrap(),
        tx.create_log_context(&meta(Some(run))).unwrap(),
    );
    assert_eq!(tx.log_context_children(run).unwrap(), [a, b]);
    tx.drop_log_context(a).unwrap();
    assert_eq!(tx.log_context_children(run).unwrap(), [b]);
    assert!(tx.log_contexts(&[a]).unwrap().is_empty());
    tx.set_watcher_log_context(run).unwrap();
    assert_eq!(tx.watcher_log_context().unwrap(), Some(run));
}

#[test]
fn a_child_is_found_by_its_bytes_or_its_text() {
    let (mut conn, _dir) = empty();
    let (root, a, e) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let tx = conn.begin_write().unwrap();
    for u in [root, a, e] {
        tx.create_metarecord(u).unwrap();
    }
    tx.insert_row(root, "loc", &Value::TreeRef { parent: None, name: "".into() }).unwrap();
    let under = |name: &str| Value::TreeRef { parent: Some(root), name: name.into() };
    tx.insert_row(a, "loc", &under("Photos")).unwrap();
    tx.insert_row(e, "loc", &under("Été")).unwrap();

    assert_eq!(tx.child_by_bytes("loc", None, b"").unwrap(), Some(root));
    assert_eq!(tx.child_by_bytes("loc", Some(root), b"Photos").unwrap(), Some(a));
    assert_eq!(tx.child_by_bytes("loc", Some(root), b"photos").unwrap(), None);
    assert_eq!(tx.child_by_text("loc", Some(root), "Photos", NameFolding::EXACT).unwrap(), Some(a));
    assert_eq!(tx.child_by_text("loc", Some(root), "photos", NameFolding::EXACT).unwrap(), None);
    assert_eq!(tx.child_by_text("loc", Some(root), "PHOTOS", NameFolding::CASE).unwrap(), Some(a));
    // The fold is Unicode, as the watch rule index's (doc "Case sensitivity"),
    // not SQLite's ASCII-only NOCASE.
    assert_eq!(tx.child_by_text("loc", Some(root), "ÉTÉ", NameFolding::CASE).unwrap(), Some(e));
    assert_eq!(tx.child_by_text("loc", Some(root), "ÉTÉ", NameFolding::EXACT).unwrap(), None);
    assert_eq!(tx.child_by_text("loc", Some(root), "Été", NameFolding::CASE).unwrap(), Some(e));
    // Normalisation folds the decomposed form onto the composed one stored
    // (doc "Unicode normalisation of names"); case folding alone does not.
    let nfd = "E\u{301}te\u{301}";
    let norm = NameFolding { case: false, normalization: true };
    assert_eq!(tx.child_by_text("loc", Some(root), nfd, norm).unwrap(), Some(e));
    assert_eq!(tx.child_by_text("loc", Some(root), nfd, NameFolding::CASE).unwrap(), None);
    assert_eq!(tx.child_by_text("loc", Some(root), "ÉTÉ", norm).unwrap(), None);

    assert_eq!(tx.positions("loc", a).unwrap(), [(Some(root), "Photos".to_string())]);
    assert_eq!(tx.positions("loc", root).unwrap(), [(None, String::new())]);
    assert!(tx.positions("other", a).unwrap().is_empty());
}

#[test]
fn targets_are_found_in_the_log() {
    let (conn, _dir, _, _) = fixture();
    let store: &dyn Store = &conn;
    let all = store.all_ops().unwrap();
    let head = store.head().unwrap().unwrap();
    assert_eq!(store.ops_after(all[0].id).unwrap().len(), 2);
    assert_eq!(store.ops_after_count(all[0].id, 10).unwrap(), 2);
    assert_eq!(store.ops_after_count(head, 10).unwrap(), 0);
    assert_eq!(store.ops_after_count(all[0].id, 1).unwrap(), 1, "counted up to the cap");
    let first_ts = all[0].timestamp;
    assert_eq!(store.last_op_at_or_before(i64::MAX).unwrap(), Some(head));
    assert_eq!(store.last_op_at_or_before(first_ts - 1).unwrap(), None);
    assert!(store.last_op_at_or_before(first_ts).unwrap().is_some());
}

#[test]
fn pruning_removes_operations_not_their_log_contexts() {
    let (mut conn, _dir, _, _) = fixture();
    let all = (&conn as &dyn Store).all_ops().unwrap();
    let tx = conn.begin_write().unwrap();
    assert_eq!(tx.delete_ops(&[all[1].id, all[0].id]).unwrap(), 2);
    tx.commit().unwrap();
    let store: &dyn Store = &conn;
    // The log context left empty stays until a reindex (doc "Log contexts").
    assert_eq!(store.counts().unwrap(), (1, 2));
    assert!(store.op(all[2].id).unwrap().is_some());
    assert!(store.added(all[0].id).unwrap().is_empty(), "snapshots go too");
}

/// A name too long to key whole (LMDB caps a key at 511 bytes) is still one
/// position: found by its bytes, listed and read back whole — and a name
/// sharing its first bytes is another position.
#[test]
fn a_long_name_is_a_position_like_any() {
    let (mut conn, _dir) = open();
    let long = "x".repeat(1_000);
    let (twin, sibling) = (format!("{long}-twin"), format!("{long}-sibling"));
    let mut w = Writer::begin(&mut conn, None).unwrap();
    let root = w.create_metarecord(vec![tref(None, "root")]).unwrap().uuid;
    let node = w.create_metarecord(vec![tref(Some(root), &twin)]).unwrap().uuid;
    w.commit().unwrap();
    let store: &dyn Store = &conn;
    assert_eq!(store.child_by_bytes("loc", Some(root), twin.as_bytes()).unwrap(), Some(node));
    assert_eq!(store.child_by_bytes("loc", Some(root), sibling.as_bytes()).unwrap(), None);
    assert_eq!(store.children("loc", root).unwrap(), vec![(node, twin.clone())]);
    let names: Vec<String> =
        store.forest().unwrap().iter().map(|r| r.name.display().into_owned()).collect();
    assert!(names.contains(&twin), "the forest reads the whole name back");

    let mut w = Writer::begin(&mut conn, None).unwrap();
    let other = w.create_metarecord(vec![tref(Some(root), &sibling)]).unwrap().uuid;
    w.commit().unwrap();
    let store: &dyn Store = &conn;
    assert_eq!(store.child_by_bytes("loc", Some(root), sibling.as_bytes()).unwrap(), Some(other));
    assert_eq!(store.children("loc", root).unwrap().len(), 2);
}

/// A folder's children come a page at a time, in name order either way.
#[test]
fn children_come_a_page_at_a_time() {
    let (mut conn, _dir) = open();
    let mut w = Writer::begin(&mut conn, None).unwrap();
    let root = w.create_metarecord(vec![tref(None, "root")]).unwrap().uuid;
    let mut by_name = std::collections::BTreeMap::new();
    for name in ["delta", "alpha", "echo", "charlie", "bravo"] {
        by_name.insert(name, w.create_metarecord(vec![tref(Some(root), name)]).unwrap().uuid);
    }
    w.commit().unwrap();
    let store: &dyn Store = &conn;
    let names = |page: Vec<(Uuid, Vec<u8>)>| -> Vec<String> {
        page.into_iter()
            .map(|(u, n)| {
                let n = String::from_utf8(n).unwrap();
                assert_eq!(by_name[n.as_str()], u);
                n
            })
            .collect()
    };
    assert_eq!(
        names(store.children_page("loc", root, None, false, 2).unwrap()),
        ["alpha", "bravo"]
    );
    assert_eq!(
        names(store.children_page("loc", root, Some(b"bravo"), false, 10).unwrap()),
        ["charlie", "delta", "echo"]
    );
    assert_eq!(names(store.children_page("loc", root, None, true, 2).unwrap()), ["echo", "delta"]);
    assert_eq!(
        names(store.children_page("loc", root, Some(b"charlie"), true, 10).unwrap()),
        ["bravo", "alpha"]
    );
}

// ── The key-value store's map ───────────────────────────────────────────────
//
// LMDB maps its whole file into the address space, reserving `map_size` up
// front. A daemon holds one map per loaded repository, so a fixed large map
// runs a process out of virtual address space long before it runs out of
// memory: 1 TiB each exhausted the 128 TiB of x86-64 at ~120 repositories.

/// Enough stores at once that a map of 1 TiB each could not all be reserved.
#[test]
fn many_kv_stores_are_open_at_once() {
    let dirs: Vec<TempDir> = (0..200).map(|_| TempDir::new("kv-many")).collect();
    let stores: Vec<KvStore> = dirs.iter().map(|d| KvStore::open(d.path()).unwrap()).collect();
    assert_eq!(stores.len(), 200);
}

/// A store starting on a map smaller than what it will hold grows it: the
/// map is a reservation, not a quota on the repository's size.
#[test]
fn a_kv_store_grows_past_its_initial_map() {
    let dir = TempDir::new("kv-grow");
    let mut store: Handle = Box::new(KvStore::open_with_map_size(dir.path(), 1 << 20).unwrap());
    let blob = "x".repeat(64 * 1024);
    let mut written = Vec::new();
    for _ in 0..64 {
        let mut w = Writer::begin(&mut store, None).unwrap();
        written.push(
            w.create_metarecord(vec![Field::new("blob", Value::String(blob.clone()))])
                .unwrap()
                .uuid,
        );
        w.commit().unwrap();
    }
    assert_eq!(store.metarecord_count().unwrap(), 64);
    drop(store);

    let store = KvStore::open_with_map_size(dir.path(), 1 << 20).unwrap();
    let last =
        metafolder_daemon::store::Rows::string_field(&store, *written.last().unwrap(), "blob")
            .unwrap();
    assert_eq!(last.map(|s| s.len()), Some(blob.len()), "reopened below its size, it reads it all");
}

/// One write far larger than the map the store began on — a first
/// reconcile of a big tree, a conversion — must still commit: the room a
/// write transaction starts with is the free space of the disk (up to a
/// cap), not twice what the store happens to hold. Before, it failed whole
/// with MDB_MAP_FULL.
#[test]
fn a_kv_revision_larger_than_the_map_commits() {
    let dir = TempDir::new("kv-big-revision");
    let mut store: Handle = Box::new(KvStore::open_with_map_size(dir.path(), 1 << 20).unwrap());
    let blob = "x".repeat(64 * 1024);
    let mut w = Writer::begin(&mut store, None).unwrap();
    for _ in 0..64 {
        // 4 MiB in one transaction, on a 1 MiB map.
        w.create_metarecord(vec![Field::new("blob", Value::String(blob.clone()))]).unwrap();
    }
    w.commit().unwrap();
    assert_eq!(store.metarecord_count().unwrap(), 64);
}

/// The store's lock is an `flock`, which a `fork` shares with the child
/// until its `exec` closes it: a process that spawns anything holds its own
/// lock, briefly, from another descriptor. Opening waits such a transient
/// holder out — and still refuses a lasting one (a second daemon).
#[test]
fn a_kv_store_waits_out_a_transient_lock_holder() {
    let dir = TempDir::new("kv-lock");
    drop(KvStore::open(dir.path()).unwrap());
    let holder = std::fs::File::open(dir.path().join("daemon.lock")).unwrap();
    holder.try_lock().expect("the lock is free once the store is closed");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(holder);
    });
    KvStore::open(dir.path()).expect("the transient holder is waited out");
    release.join().unwrap();

    let _open = KvStore::open(dir.path()).unwrap();
    assert!(KvStore::open(dir.path()).is_err(), "a lasting holder is refused");
}

/// A healthy store checks clean, and stays so once reindexed.
#[test]
fn a_healthy_store_checks_clean() {
    let (mut conn, _dir, _, _) = fixture();
    assert!(conn.check().unwrap().is_empty());
    conn.reindex().unwrap();
    assert!(conn.check().unwrap().is_empty());
}

/// The schema check's candidate questions (doc "Schema"), answered off the
/// indexes, hold to a derivation from every record's rows ([`oracle`]) — as
/// sets, and within a limit, a part of that set.
#[test]
fn the_schema_questions_answer_like_their_derivation() {
    use std::collections::BTreeSet;

    // Written below the `Writer`, which keeps one type per field: mixed types
    // are what an older store or a forced write can leave, and the answers
    // must hold there too.
    let (mut conn, _dir) = open();
    let tx = conn.begin_write().unwrap();
    let film = || ("mf_schema", s("film"));
    let rating = |v: Value| ("rating", v);
    let mk = |fields: Vec<(&str, Value)>| {
        let m = Uuid::new_v4();
        tx.create_metarecord(m).unwrap();
        for (name, value) in fields {
            tx.insert_row(m, name, &value).unwrap();
        }
    };
    mk(vec![rating(Value::Int(1)), ("label", s("one"))]);
    mk(vec![film(), rating(Value::Int(2)), ("label", s("two"))]);
    mk(vec![rating(Value::Float(1.5))]);
    mk(vec![film(), rating(s("high"))]);
    mk(vec![rating(Value::Nothing), ("label", Value::Nothing)]);
    mk(vec![rating(Value::Int(3)), rating(Value::Nothing)]);
    mk(vec![rating(Value::Int(4)), rating(Value::Int(5))]);
    mk(vec![film(), rating(Value::Int(6)), rating(Value::Float(7.0)), rating(Value::Int(8))]);
    mk(vec![film()]);
    mk(vec![("mf_schema", s("song"))]);
    mk(vec![("other", Value::Bool(true))]);
    tx.commit().unwrap();
    let store: &dyn Store = &conn;
    let kv = store.as_kv().expect("a key-value store");
    let all = i64::MAX;

    let same = |what: &str, got: Vec<Uuid>, want: Vec<Uuid>| {
        let got_set: BTreeSet<Uuid> = got.iter().copied().collect();
        assert_eq!(got.len(), got_set.len(), "{what}: no uuid twice");
        let want: BTreeSet<Uuid> = want.into_iter().collect();
        assert_eq!(got_set, want, "{what}");
    };
    for allowed in ["int", "float", "string", "bool", "tree_ref"] {
        for field in ["rating", "label", "none"] {
            same(
                &format!("wrong_type {field} {allowed}"),
                kv.wrong_type(field, allowed, all).unwrap(),
                oracle::wrong_type(store, field, allowed, all).unwrap(),
            );
        }
    }
    for n in 0..4 {
        same(
            &format!("count_over {n}"),
            kv.count_over("rating", n, all).unwrap(),
            oracle::count_over(store, "rating", n, all).unwrap(),
        );
        same(
            &format!("count_under {n}"),
            kv.count_under("rating", n, all).unwrap(),
            oracle::count_under(store, "rating", n, all).unwrap(),
        );
    }
    for field in ["rating", "none", "mf_schema"] {
        same(
            &format!("missing {field}"),
            kv.missing(field, all).unwrap(),
            oracle::missing(store, field, all).unwrap(),
        );
    }
    for types in [vec![], vec!["film"], vec!["film", "song"], vec!["book"]] {
        let types: Vec<String> = types.into_iter().map(String::from).collect();
        same(
            &format!("typed_missing {types:?}"),
            kv.typed_missing(&types, "rating", all).unwrap(),
            oracle::typed_missing(store, &types, "rating", all).unwrap(),
        );
    }

    // A limit takes part of the answer, never more.
    let whole: BTreeSet<Uuid> = kv.missing("rating", all).unwrap().into_iter().collect();
    let part = kv.missing("rating", 2).unwrap();
    assert_eq!(part.len(), 2);
    assert!(part.iter().all(|u| whole.contains(u)), "{part:?} within {whole:?}");
    let part = kv.count_under("rating", 2, 1).unwrap();
    assert_eq!(part.len(), 1);
}

/// The schema check's candidate questions derived from every record's rows:
/// what the indexes' answers are held to.
mod oracle {
    use anyhow::Result;
    use metafolder_core::metarecord::Value;
    use metafolder_daemon::store::Store;
    use uuid::Uuid;

    fn type_name(v: &Value) -> &'static str {
        match v {
            Value::Nothing => "nothing",
            Value::String(_) => "string",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::DateTime(_) => "datetime",
            Value::Ref(_) => "ref",
            Value::TreeRef { .. } => "tree_ref",
            Value::HierarchyRef { .. } => "hierarchy_ref",
            Value::RefBase(_) => "refbase",
            Value::ExternalRef { .. } => "externalref",
        }
    }

    /// Each metarecord with its values of `field`.
    fn values(s: &dyn Store, field: &str) -> Result<Vec<(Uuid, Vec<Value>)>> {
        let mut out = Vec::new();
        for u in s.metarecords()? {
            let vs = s.rows_named(u, field)?.into_iter().map(|r| r.value).collect();
            out.push((u, vs));
        }
        Ok(out)
    }

    fn take(it: impl Iterator<Item = Uuid>, limit: i64) -> Vec<Uuid> {
        it.take(limit.max(0) as usize).collect()
    }

    pub fn wrong_type(s: &dyn Store, field: &str, allowed: &str, limit: i64) -> Result<Vec<Uuid>> {
        let bad = |vs: &[Value]| vs.iter().any(|v| *v != Value::Nothing && type_name(v) != allowed);
        Ok(take(values(s, field)?.into_iter().filter(|(_, vs)| bad(vs)).map(|(u, _)| u), limit))
    }

    pub fn count_over(s: &dyn Store, field: &str, max: i64, limit: i64) -> Result<Vec<Uuid>> {
        let over = |vs: &[Value]| vs.len() as i64 > max;
        Ok(take(values(s, field)?.into_iter().filter(|(_, vs)| over(vs)).map(|(u, _)| u), limit))
    }

    pub fn count_under(s: &dyn Store, field: &str, min: i64, limit: i64) -> Result<Vec<Uuid>> {
        let under = |vs: &[Value]| !vs.is_empty() && (vs.len() as i64) < min;
        Ok(take(values(s, field)?.into_iter().filter(|(_, vs)| under(vs)).map(|(u, _)| u), limit))
    }

    pub fn missing(s: &dyn Store, field: &str, limit: i64) -> Result<Vec<Uuid>> {
        Ok(take(
            values(s, field)?.into_iter().filter(|(_, vs)| vs.is_empty()).map(|(u, _)| u),
            limit,
        ))
    }

    pub fn typed_missing(
        s: &dyn Store,
        types: &[String],
        field: &str,
        limit: i64,
    ) -> Result<Vec<Uuid>> {
        let mut out = Vec::new();
        for (u, vs) in values(s, field)? {
            let declared = s
                .rows_named(u, "mf_schema")?
                .into_iter()
                .any(|r| matches!(&r.value, Value::String(t) if types.contains(t)));
            if declared && vs.is_empty() {
                out.push(u);
            }
        }
        Ok(take(out.into_iter(), limit))
    }
}
