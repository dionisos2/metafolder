//! Cost assertions for the key-value store's query source (doc "Storage":
//! scale is tested by counting, not timing). The same query runs
//! on a repository and on one eight times larger; a query whose answer does
//! not grow must not read more keys. Counting keys cannot flake under load,
//! and needs no large data set.

use metafolder_core::metarecord::{Field, Value};
use metafolder_core::query::FollowTarget;
use metafolder_core::query::{Aspect, OsmMode, Query};
use metafolder_daemon::forest::{Forest, SortKeys};
use metafolder_daemon::forest_query;
use metafolder_daemon::index::{collect_path_targets, Eval, PageStrategy, QueryRoots, SortBy};
use metafolder_daemon::kvstore::KvStore;
use metafolder_daemon::log::Writer;
use metafolder_daemon::store::{Log, Rows};
use uuid::Uuid;

mod common;
use common::TempDir;

/// The uuids of a store's records, the same on every run. A page sorted on
/// a value breaks its ties by uuid, so what it reads depends on where the
/// uuids fall; drawn at random, two runs of one test read up to half again as
/// many keys as each other, and a bound between two sizes failed now and then.
/// Spread like random ones (splitmix64), but fixed.
#[derive(Default)]
struct Uuids(u64);

impl Uuids {
    fn next(&mut self) -> Uuid {
        let mut half = || {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let (hi, lo) = (half(), half());
        uuid::Builder::from_random_bytes(((u128::from(hi) << 64) | u128::from(lo)).to_be_bytes())
            .into_uuid()
    }
}

/// The files of a store built once in this run, by the name of what built it.
type Built = Vec<(std::path::PathBuf, Vec<u8>)>;

/// A copy of the store `build` makes, which is built once per run and per
/// `key`: most tests ask for the same few repositories, and building one of
/// 16 000 records takes seconds where reading it takes milliseconds. Each test
/// gets a store of its own — its own counter of keys read, and its writes its
/// own. The built store is kept in memory, not in a directory: nothing runs
/// when the test binary exits, and a directory would outlive it.
fn shared(key: String, build: impl FnOnce() -> (KvStore, TempDir)) -> (KvStore, TempDir) {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static BUILT: OnceLock<Mutex<HashMap<String, Arc<OnceLock<Built>>>>> = OnceLock::new();
    let slot = BUILT.get_or_init(Default::default).lock().unwrap().entry(key).or_default().clone();
    let files = slot.get_or_init(|| {
        let (kv, dir) = build();
        drop(kv);
        let mut files = Vec::new();
        let mut todo = vec![dir.path().to_path_buf()];
        while let Some(at) = todo.pop() {
            for entry in std::fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    todo.push(path);
                } else {
                    let rel = path.strip_prefix(dir.path()).unwrap().to_path_buf();
                    files.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        files
    });
    let dir = TempDir::new("kv-cost");
    for (rel, bytes) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    (KvStore::open(dir.path()).unwrap(), dir)
}

/// `n` files named `file000000.txt`…, `per_folder` per directory (`d0`, …);
/// a `kind` of three common values, and ten files of a rare one.
fn repository_in(n: usize, per_folder: usize) -> (KvStore, TempDir) {
    repository_with(n, per_folder, 0)
}

/// [`repository_in`] whose files each carry `extra` more fields, as a real
/// file carries its `mfr_*` and metadata fields.
fn repository_with(n: usize, per_folder: usize, extra: usize) -> (KvStore, TempDir) {
    shared(format!("repository {n} {per_folder} {extra}"), || {
        build_repository(n, per_folder, extra)
    })
}

fn build_repository(n: usize, per_folder: usize, extra: usize) -> (KvStore, TempDir) {
    let dir = TempDir::new("kv-cost");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let tree = |parent: Option<Uuid>, name: &str| {
        Field::new("loc", Value::TreeRef { parent, name: name.into() })
    };
    let root = w.create_metarecord_with_uuid(uuids.next(), vec![tree(None, "")]).unwrap().uuid;
    let mut folder = root;
    for i in 0..n {
        if i % per_folder == 0 {
            folder = w
                .create_metarecord_with_uuid(uuids.next(), vec![tree(Some(root), &format!("d{i}"))])
                .unwrap()
                .uuid;
        }
        let kind = if i % (n / 10) == 7 { "rare" } else { ["note", "photo", "song"][i % 3] };
        w.create_metarecord_with_uuid(
            uuids.next(),
            vec![
                tree(Some(folder), &format!("file{i:06}.txt")),
                Field::new("name", Value::String(format!("file{i:06}.txt"))),
                Field::new("kind", Value::String(kind.into())),
                Field::new("rating", Value::Int((i % 10) as i64)),
            ]
            .into_iter()
            .chain(
                (0..extra).map(|j| Field::new(format!("extra{j:02}"), Value::Int((i + j) as i64))),
            )
            .collect(),
        )
        .unwrap();
    }
    w.commit().unwrap();
    // A settled repository: the names' trigrams are built (doc "Text search
    // in the store"), as they are once the daemon had a quiet moment.
    kv.fold().unwrap();
    (kv, dir)
}

/// The keys one page of `q` reads (sorted on `sort`, counted when `count`):
/// the query source's and the store's own (the forest, read by the path
/// resolution and the path sort keys), prepared as the route prepares it.
fn reads(kv: &KvStore, q: &Query, sort: &[(&str, bool)], count: bool) -> (usize, u64) {
    let before = kv.reads();
    let cache = Forest::new(false);
    let mut roots = QueryRoots::new();
    let mut targets = Vec::new();
    collect_path_targets(q, &mut targets);
    for (field, path) in targets {
        if let Some(uuid) = cache.resolve_path(kv, &field, &path).unwrap() {
            roots.path.insert((field, path), uuid);
        }
    }
    let src = kv.source().unwrap();
    let e = Eval { src: &src, strategy: PageStrategy::Auto };
    // The forest's own leaves (an order-sensitive `osm` path), rewritten as
    // the route rewrites them.
    let q = &forest_query::resolve_path_leaves(&cache, kv, Some(&e), q).unwrap();
    let keys = SortKeys::new(kv);
    roots.keys = Some(&keys);
    let sort: Vec<SortBy> =
        sort.iter().map(|(f, asc)| SortBy { field: f.to_string(), ascending: *asc }).collect();
    let found = if count {
        e.page_and_count(q, &sort, Some(50), None, &roots).unwrap().2 as usize
    } else {
        e.evaluate_page_with_roots(q, &sort, Some(50), None, &roots).unwrap().0.len()
    };
    assert!(src.take_error().is_none());
    assert!(keys.take_error().is_none());
    (found, kv.reads() - before)
}

/// Runs `q` on both sizes and asserts the larger reads no more than a
/// little over what the smaller reads.
fn bounded(what: &str, q: &Query, sort: &[(&str, bool)], count: bool) {
    bounded_on(what, q, sort, count, 100);
}

/// [`bounded`] on repositories of `per_folder` files per directory.
fn bounded_on(what: &str, q: &Query, sort: &[(&str, bool)], count: bool, per_folder: usize) {
    bounded_sizes(what, q, sort, count, per_folder, (2_000, 16_000));
}

/// [`bounded_on`] between two repository sizes.
fn bounded_sizes(
    what: &str,
    q: &Query,
    sort: &[(&str, bool)],
    count: bool,
    per_folder: usize,
    (small_n, large_n): (usize, usize),
) {
    let (small, _s) = repository_in(small_n, per_folder.min(small_n));
    let (large, _l) = repository_in(large_n, per_folder);
    let (found_small, cost_small) = reads(&small, q, sort, count);
    let (found_large, cost_large) = reads(&large, q, sort, count);
    assert_eq!(found_small, found_large, "{what}: the answer should not grow");
    assert!(
        cost_large <= cost_small + cost_small / 2 + 20,
        "{what}: {cost_small} keys on {small_n} records, {cost_large} on {large_n}"
    );
}

fn eq(field: &str, value: &str) -> Query {
    Query::Eq { field: field.into(), value: Value::String(value.into()), aspect: Aspect::Raw }
}

fn present(field: &str) -> Query {
    Query::IsPresent { field: field.into(), aspect: Aspect::Raw }
}

fn matches(field: &str, pattern: &str) -> Query {
    Query::Matches { field: field.into(), pattern: pattern.into(), aspect: Aspect::Raw }
}

#[test]
fn a_rare_value_reads_its_own_rows() {
    bounded("rare value", &eq("kind", "rare"), &[], false);
    bounded("rare value, counted", &eq("kind", "rare"), &[], true);
}

#[test]
fn a_page_sorted_on_a_value_reads_the_page() {
    bounded("first page by name", &present("name"), &[("name", true)], false);
    bounded("last names first", &present("name"), &[("name", false)], false);
}

/// `n` records each holding three tags: one every record holds, one of three
/// common ones, and one of ten — so every holder of the field holds several
/// values, each of them frequent enough for a posting on either size (the
/// postings of a field are listed by a walk, whatever the repository's size).
fn tagged(n: usize) -> (KvStore, TempDir) {
    shared(format!("tagged {n}"), || build_tagged(n))
}

fn build_tagged(n: usize) -> (KvStore, TempDir) {
    let dir = TempDir::new("kv-cost");
    let mut kv = KvStore::open_unsynced(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    for i in 0..n {
        let tag = |t: String| Field::new("tag", Value::String(t));
        w.create_metarecord_with_uuid(
            uuids.next(),
            vec![
                tag("every".into()),
                tag(["blue", "green", "red"][i % 3].into()),
                tag(format!("n{}", i % 10)),
            ],
        )
        .unwrap();
    }
    w.commit().unwrap();
    (kv, dir)
}

/// A walk of a field's values meets a record once per value it holds; which
/// of them is the one it sorts on is known from the cursor — the records
/// already given — and no longer by reading each record's values (doc
/// "Sorting and postings"). A page then costs the page, on a field where
/// every record holds several values too.
#[test]
fn a_page_sorted_on_a_field_of_several_values_reads_the_page() {
    let (small, _s) = tagged(2_000);
    let (large, _l) = tagged(16_000);
    for ascending in [true, false] {
        let sort = [("tag", ascending)];
        let (found_small, cost_small) = reads(&small, &present("tag"), &sort, false);
        let (found_large, cost_large) = reads(&large, &present("tag"), &sort, false);
        assert_eq!((found_small, found_large), (50, 50));
        assert!(
            cost_large <= cost_small + cost_small / 2 + 20,
            "ascending {ascending}: {cost_small} keys on 2 000 records, {cost_large} on 16 000"
        );
        assert!(cost_large < 1_000, "ascending {ascending}: {cost_large} keys for a page of 50");
    }
}

#[test]
fn a_text_search_reads_its_candidates_not_the_field() {
    // One name matches on either size.
    bounded("literal search", &matches("name", "file000123"), &[], false);
    bounded("literal search, counted", &matches("name", "file000123"), &[], true);
    let osm = Query::Osm {
        field: "name".into(),
        terms: vec!["000123".into(), "txt".into()],
        mode: OsmMode::Direct,
    };
    bounded("osm search, counted", &osm, &[], true);
}

#[test]
fn a_folder_page_sorted_by_path_reads_the_page() {
    // One folder holding every file: 2 000, then 16 000 entries.
    let folder = Query::Follows { field: "loc".into(), target: FollowTarget::Path("/d0".into()) };
    bounded_on("a folder by path", &folder, &[("loc", true)], false, 16_000);
    bounded_on("a folder by path, descending", &folder, &[("loc", false)], false, 16_000);
    let below = Query::FollowsTransitive {
        field: "loc".into(),
        target: FollowTarget::Path("/d0".into()),
        inclusive: false,
    };
    bounded_on("a subtree by path", &below, &[("loc", true)], false, 16_000);
}

fn and(operands: Vec<Query>) -> Query {
    Query::And { operands }
}

fn osm(field: &str, terms: &[&str], mode: OsmMode) -> Query {
    Query::Osm { field: field.into(), terms: terms.iter().map(|t| t.to_string()).collect(), mode }
}

fn value_matches(field: &str, pattern: &str) -> Query {
    Query::Matches { field: field.into(), pattern: pattern.into(), aspect: Aspect::Value }
}

fn int(op: fn(String, Value) -> Query, field: &str, n: i64) -> Query {
    op(field.into(), Value::Int(n))
}

fn gt(field: String, value: Value) -> Query {
    Query::Gt { field, value, aspect: Aspect::Raw }
}

/// The folder `/d100` and everything below it: a hundred files on either size.
fn subtree() -> Query {
    Query::FollowsTransitive {
        field: "loc".into(),
        target: FollowTarget::Path("/d100".into()),
        inclusive: true,
    }
}

// Combinations of operands of different types. What the bitmaps buy is that
// a query combining a wide operand with a narrow one costs about the narrow
// one: none of these answers grows with the repository, so neither may the
// keys read.

#[test]
fn the_finder_search_reads_its_candidates() {
    // The GUI's search box: the same terms against the path, and the text of
    // two fields.
    let terms = ["d100", "000123"];
    let finder = Query::Or {
        operands: vec![
            osm("loc", &terms, OsmMode::Path),
            osm("name", &terms, OsmMode::Direct),
            osm("kind", &terms, OsmMode::Direct),
        ],
    };
    bounded("finder search", &finder, &[], false);
    bounded("finder search, counted", &finder, &[], true);
}

#[test]
fn a_wide_operand_and_a_rare_one_cost_the_rare_one() {
    // A third of the repository, and a single name — in both orders.
    let wide = eq("kind", "note");
    let rare = eq("name", "file000123.txt");
    bounded("wide and rare", &and(vec![wide.clone(), rare.clone()]), &[], true);
    bounded("rare and wide", &and(vec![rare, wide]), &[], true);
    // A range over every record, and a rare value.
    let range = int(gt, "rating", 1);
    bounded("range and rare", &and(vec![range, eq("kind", "rare")]), &[], true);
}

#[test]
fn a_subtree_a_range_and_a_text_combine() {
    let q = and(vec![subtree(), int(gt, "rating", 4), matches("name", "file0001")]);
    bounded("subtree, range and text", &q, &[], true);
    let q = and(vec![subtree(), value_matches("loc", "file0001")]);
    bounded("subtree and name", &q, &[], true);
}

/// A page without its count, where the text leaf on a forest's names can wait
/// for the page walk: the walk's candidates are half the repository, but the
/// name keeps one in a hundred of them. Walking the uuid order for them reads
/// the repository; evaluating the leaf over the candidates reads its matches.
#[test]
fn a_page_with_a_wide_operand_and_a_rare_name_reads_the_name() {
    let q = and(vec![int(gt, "rating", 4), value_matches("loc", "file0001")]);
    bounded("wide range and a rare name, a page", &q, &[], false);
    let q = and(vec![int(gt, "rating", 4), osm("loc", &["file0001"], OsmMode::Direct)]);
    bounded("wide range and a rare osm name, a page", &q, &[], false);
}

/// A comparison on a field whose values are all distinct (a name, a size, a
/// date) has no posting to take whole: walking its range reads a key per
/// holder. Beside a narrow operand it checks the narrow operand's records
/// instead (doc "Query planner").
#[test]
fn a_range_on_distinct_values_costs_the_narrow_operand() {
    let name = |op: fn(String, Value) -> Query, s: &str| op("name".into(), Value::String(s.into()));
    let q = and(vec![name(gt, "file"), subtree()]);
    bounded("range on distinct values, in a subtree", &q, &[], true);
    let q = and(vec![subtree(), name(neq, "file000123.txt")]);
    bounded("not equal on distinct values, in a subtree", &q, &[], true);
    let q = and(vec![name(lt, "g"), eq("kind", "rare")]);
    bounded("range on distinct values, and a rare value", &q, &[], true);
}

fn neq(field: String, value: Value) -> Query {
    Query::Neq { field, value, aspect: Aspect::Raw }
}

fn lt(field: String, value: Value) -> Query {
    Query::Lt { field, value, aspect: Aspect::Raw }
}

#[test]
fn a_negation_combines_with_a_narrow_operand() {
    let q = and(vec![Query::Not { operand: Box::new(eq("kind", "note")) }, subtree()]);
    bounded("not wide, in a subtree", &q, &[], true);
    let q = and(vec![matches("name", "file00012"), Query::Not { operand: Box::new(subtree()) }]);
    bounded("text, not in a subtree", &q, &[], true);
}

#[test]
fn a_combined_page_sorted_on_a_value_reads_the_page() {
    // Most of the repository matches; one sorted page of it is asked for.
    let q = and(vec![
        present("name"),
        int(gt, "rating", 2),
        Query::Not { operand: Box::new(eq("kind", "photo")) },
    ]);
    bounded("combined page by name", &q, &[("name", true)], false);
    // Sorted on a value with ten distinct values: the page's rating is held
    // by a tenth of the repository, and ties go by uuid — the page costs
    // about the page over the density of its matches, whatever the size.
    // Past ~12 000 records the uuid order is the cheaper way through a run;
    // both sizes are.
    let sizes = (16_000, 64_000);
    bounded_sizes("combined page by rating", &q, &[("rating", false)], false, 100, sizes);
    bounded_sizes("combined page by rating, up", &q, &[("rating", true)], false, 100, sizes);
}

#[test]
fn a_multi_term_path_search_reads_its_candidates_not_the_forest() {
    // `d100` holds `file000123.txt` on either size; the other folders whose
    // name contains `d100` (`d1000`, `d10000`, …) hold no `000123`.
    let osm = Query::Osm {
        field: "loc".into(),
        terms: vec!["d100".into(), "000123".into()],
        mode: OsmMode::Path,
    };
    bounded("multi-term path search", &osm, &[], false);
    bounded("multi-term path search, counted", &osm, &[], true);
}

/// `n` nodes under `/top` in the forest `field`, ten per folder: a subtree
/// whose folders grow with the repository.
fn nested(field: &str, n: usize) -> (KvStore, TempDir) {
    let dir = TempDir::new("kv-cost-nested");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let tree = |parent: Option<Uuid>, name: &str| {
        Field::new(field, Value::TreeRef { parent, name: name.into() })
    };
    let root = w.create_metarecord_with_uuid(uuids.next(), vec![tree(None, "")]).unwrap().uuid;
    let top =
        w.create_metarecord_with_uuid(uuids.next(), vec![tree(Some(root), "top")]).unwrap().uuid;
    let mut folder = top;
    for i in 0..n {
        if i % 10 == 0 {
            folder = w
                .create_metarecord_with_uuid(uuids.next(), vec![tree(Some(top), &format!("f{i}"))])
                .unwrap()
                .uuid;
        }
        w.create_metarecord_with_uuid(uuids.next(), vec![tree(Some(folder), &format!("file{i}"))])
            .unwrap();
    }
    w.commit().unwrap();
    (kv, dir)
}

/// `folders` folders under `/top` in `field` (a `tree_ref`, or a
/// `hierarchy_ref` when `hierarchy`), `per_folder` files each, every file
/// `tagged` but those of the last folder: matches all at the end of the path
/// order — the files a user has not classified yet, when they classify in order.
fn tagged_in_path_order(
    field: &str,
    hierarchy: bool,
    folders: usize,
    per_folder: usize,
) -> (KvStore, TempDir) {
    let dir = TempDir::new("kv-cost-tagged");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let node = |parent: Option<Uuid>, name: &str| {
        let name = name.into();
        Field::new(
            field,
            if hierarchy {
                Value::HierarchyRef { parent, name }
            } else {
                Value::TreeRef { parent, name }
            },
        )
    };
    let root = w.create_metarecord_with_uuid(uuids.next(), vec![node(None, "")]).unwrap().uuid;
    let top =
        w.create_metarecord_with_uuid(uuids.next(), vec![node(Some(root), "top")]).unwrap().uuid;
    for f in 0..folders {
        let folder = w
            .create_metarecord_with_uuid(uuids.next(), vec![node(Some(top), &format!("d{f:03}"))])
            .unwrap()
            .uuid;
        for i in 0..per_folder {
            let mut fields = vec![
                node(Some(folder), &format!("file{i:05}")),
                Field::new("name", Value::String(format!("file{i:05}"))),
            ];
            if f + 1 < folders {
                fields.push(Field::new("tagged", Value::Bool(true)));
            }
            w.create_metarecord_with_uuid(uuids.next(), fields).unwrap();
        }
    }
    w.commit().unwrap();
    (kv, dir)
}

/// "The next files to classify", sorted by path: the walk skips every folder
/// whose descendants hold no match, so the files classified before the first
/// match cost nothing — eight times more of them read no more keys
/// (doc "Sorting and postings").
#[test]
fn a_path_page_skips_the_folders_holding_no_match() {
    for (field, hierarchy) in [("loc", false), ("path", true)] {
        let todo = and(vec![
            Query::FollowsTransitive {
                field: field.into(),
                target: FollowTarget::Path("/top".into()),
                inclusive: false,
            },
            present("name"),
            Query::Not { operand: Box::new(present("tagged")) },
        ]);
        // Folders large enough that both sizes walk rather than fetch.
        let (small, _s) = tagged_in_path_order(field, hierarchy, 10, 150);
        let (large, _l) = tagged_in_path_order(field, hierarchy, 10, 1_200);
        let (found_small, cost_small) = reads(&small, &todo, &[(field, true)], false);
        let (found_large, cost_large) = reads(&large, &todo, &[(field, true)], false);
        assert_eq!((found_small, found_large), (50, 50), "{field}: a page of the last folder");
        assert!(
            cost_large <= cost_small + cost_small / 2 + 20,
            "{field}: {cost_small} keys behind 1 350 classified files, {cost_large} behind 10 800"
        );
    }
}

/// A subtree is one descendant bitmap on every forest — the file tree's and
/// a tag tree's alike (`tag ->* (path =>* "music")` reads the second).
#[test]
fn a_subtree_count_reads_no_more_for_more_folders() {
    for field in ["mfr_path", "path"] {
        a_subtree_count_reads_no_more_for_more_folders_in(field);
    }
}

fn a_subtree_count_reads_no_more_for_more_folders_in(field: &str) {
    let below = Query::FollowsTransitive {
        field: field.into(),
        target: FollowTarget::Path("/top".into()),
        inclusive: false,
    };
    let (small, _s) = nested(field, 1_000);
    let (large, _l) = nested(field, 8_000);
    let (found_small, cost_small) = reads(&small, &below, &[], true);
    let (found_large, cost_large) = reads(&large, &below, &[], true);
    assert_eq!((found_small, found_large), (1_100, 8_800), "files and folders below /top");
    assert!(
        cost_large <= cost_small + cost_small / 2 + 20,
        "subtree count in {field}: {cost_small} keys for 100 folders, {cost_large} for 800"
    );
}

/// A candidate is checked on the field searched — its name, its positions —
/// not on every field its record holds: records carrying twenty more fields
/// cost the same keys.
#[test]
fn a_candidate_check_reads_the_searched_field_only() {
    let (lean, _l) = repository_with(2_000, 100, 0);
    let (wide, _w) = repository_with(2_000, 100, 20);
    let terms = ["d100", "0001"];
    for (what, q) in [
        ("text search", matches("name", "file0001")),
        ("osm path", osm("loc", &terms, OsmMode::Path)),
    ] {
        let (found_lean, cost_lean) = reads(&lean, &q, &[], true);
        let (found_wide, cost_wide) = reads(&wide, &q, &[], true);
        assert!(found_lean > 0, "{what}: something to check");
        assert_eq!(found_lean, found_wide, "{what}");
        assert!(
            cost_wide <= cost_lean + cost_lean / 10 + 5,
            "{what}: {cost_lean} keys with four fields a record, {cost_wide} with twenty-four"
        );
    }
}

/// A multi-term path search whose last term every file holds, and whose first
/// names one folder: its anchors are the whole repository, but only the ones
/// below that folder can match, and the rare term says which they are before
/// any anchor is read.
#[test]
fn a_path_search_with_a_rare_first_term_reads_below_it() {
    let osm = osm("loc", &["d1900", "file"], OsmMode::Path);
    bounded("rare folder, common name", &osm, &[], false);
    bounded("rare folder, common name, counted", &osm, &[], true);
}

/// An `osm` path reads each candidate anchor's record once, for its name and
/// its positions together: it costs about the name scan of its last term
/// (one key per candidate), plus the candidate's uuid and a descendant bitmap
/// per anchor for the subtrees — not that scan and then a second read of
/// every candidate.
#[test]
fn an_osm_path_reads_each_candidates_rows_once() {
    let (kv, _d) = repository_in(4_000, 100);
    let path = osm("loc", &["d", "001"], OsmMode::Path);
    let scan = value_matches("loc", "(?i)001");
    let (_, cost_path) = reads(&kv, &path, &[], true);
    let (candidates, cost_scan) = reads(&kv, &scan, &[], true);
    assert!(candidates > 100, "{candidates}: enough candidates to tell");
    // Every candidate is an anchor here (every path holds a `d`).
    let candidates = candidates as u64;
    assert!(
        cost_path < cost_scan + 2 * candidates + candidates / 4,
        "{cost_path} keys for the path, {cost_scan} for the name scan of {candidates} candidates"
    );
}

fn path_leaf(op: fn(String, Value) -> Query, value: &str) -> Query {
    op("loc".into(), Value::String(value.into()))
}

fn path_eq(field: String, value: Value) -> Query {
    Query::Eq { field, value, aspect: Aspect::Path }
}

fn path_neq(field: String, value: Value) -> Query {
    Query::Neq { field, value, aspect: Aspect::Path }
}

fn path_matches(pattern: &str) -> Query {
    Query::Matches { field: "loc".into(), pattern: pattern.into(), aspect: Aspect::Path }
}

/// A `:path` comparison seeks its path down the stored forest instead of
/// walking all of it (doc "The forest in the store"): an exact path
/// costs its depth, a difference the same plus the holders of the field.
#[test]
fn a_path_comparison_seeks_its_path_not_the_forest() {
    let exact = path_leaf(path_eq, "/d0/file000003.txt");
    bounded("exact path", &exact, &[], false);
    bounded("exact path, counted", &exact, &[], true);
    bounded("missing path", &path_leaf(path_eq, "/d0/nope"), &[], true);
    bounded("differing path", &path_leaf(path_neq, "/d0/file000003.txt"), &[], false);
}

/// A pattern anchored on a literal prefix walks the subtrees that prefix
/// reaches, not the forest: `d0` holds the same hundred files on either size.
#[test]
fn an_anchored_path_pattern_walks_its_prefix_only() {
    bounded("anchored folder", &path_matches("^/d0/"), &[], true);
    bounded("anchored name prefix", &path_matches("^/d0/file00000"), &[], true);
    bounded("anchored, then any", &path_matches("^/d0/file.*3\\.txt$"), &[], true);
}

/// A pattern anchored at the end only, on a literal: the path's last name
/// ends with that literal, so the names holding it are the candidates, each
/// verified on its assembled path (doc "The forest in the store").
#[test]
fn a_path_pattern_anchored_at_the_end_reads_its_candidates() {
    bounded("name suffix", &path_matches("000123\\.txt$"), &[], true);
    bounded("folder and name", &path_matches("d100/file000123\\.txt$"), &[], true);
    bounded("anything, then a name", &path_matches("^/d.*/file000123\\.txt$"), &[], true);
}

/// "Which records hold more than five tags, or fewer than two" is answered
/// from the count of values each record holds, kept as bitmaps (doc "Store
/// tables"): on a field where every record holds several values, no record's
/// rows are read — where each used to be, to be counted.
#[test]
fn the_count_questions_read_no_record_on_a_field_of_several_values() {
    let cost = |kv: &KvStore| {
        let before = kv.reads();
        assert!(kv.count_over("tag", 5, 21).unwrap().is_empty());
        assert!(kv.count_under("tag", 2, 21).unwrap().is_empty());
        assert_eq!(kv.count_over("tag", 2, 21).unwrap().len(), 21);
        assert_eq!(kv.count_under("tag", 4, 21).unwrap().len(), 21);
        kv.reads() - before
    };
    let (small, _s) = tagged(2_000);
    let (large, _l) = tagged(16_000);
    let (cost_small, cost_large) = (cost(&small), cost(&large));
    assert!(
        cost_large <= cost_small + cost_small / 2 + 20,
        "{cost_small} keys on 2 000 records, {cost_large} on 16 000"
    );
    assert!(cost_large < 300, "{cost_large} keys for four questions answered up to 21 records");
}

/// The keys the schema check's candidate questions read on a healthy
/// repository, where none of them has an answer worth reading past its limit
/// (doc "Schema"): files that all hold an `int` `rating`, ten of a rare `kind`.
fn schema_candidate_reads(kv: &KvStore) -> u64 {
    let before = kv.reads();
    assert!(kv.wrong_type("rating", "int", 21).unwrap().is_empty());
    assert!(kv.count_over("rating", 1, 21).unwrap().is_empty());
    assert!(kv.count_under("rating", 1, 21).unwrap().is_empty());
    assert!(kv.typed_missing(&["rare".into()], "rating", 21).unwrap().is_empty());
    // Answers that grow, read up to their limit: the folders lack a rating,
    // and a field the schema types `int` holds strings in every file.
    assert_eq!(kv.missing("rating", 21).unwrap().len(), 21);
    assert_eq!(kv.wrong_type("name", "int", 21).unwrap().len(), 21);
    kv.reads() - before
}

#[test]
fn the_schema_candidates_read_their_answers_not_the_fields() {
    // The once-per-open schema heads-up of the GUI: it took a minute on a
    // large repository while every constrained field was read whole.
    let (small, _a) = repository_in(2_000, 50);
    let (large, _b) = repository_in(16_000, 50);
    let (s, l) = (schema_candidate_reads(&small), schema_candidate_reads(&large));
    assert!(l <= s + s / 2 + 20, "8x the repository, {l} keys read instead of {s}");
}

/// The keys resolving one path reads, on a folder of `n` files.
fn resolve_reads(n: usize, case_insensitive: bool, path: &str) -> (Option<Uuid>, u64) {
    use metafolder_daemon::relpath::RelPath;
    let (kv, _dir) = repository_in(n, n);
    let before = kv.reads();
    let found =
        Forest::new(case_insensitive).resolve_rel(&kv, "loc", &RelPath::from(path)).unwrap();
    (found, kv.reads() - before)
}

#[test]
fn resolving_a_path_reads_its_components_not_their_siblings() {
    // Every reconcile resolves each file it finds on disk — four times over
    // with its optional passes. Comparing each component's text with all of
    // its siblings' made a reconcile with nothing to do read 1 200 keys a
    // file (doc "Case sensitivity": the exact bytes first).
    for nocase in [false, true] {
        let (small, s) = resolve_reads(200, nocase, "/d0/file000123.txt");
        let (large, l) = resolve_reads(1_600, nocase, "/d0/file000123.txt");
        assert!(small.is_some() && large.is_some());
        assert_eq!(s, l, "case-insensitive {nocase}: {s} keys on 200 siblings, {l} on 1 600");
    }
}

#[test]
fn a_case_insensitive_repository_still_resolves_another_case() {
    let (found, _) = resolve_reads(200, true, "/D0/FILE000123.TXT");
    assert!(found.is_some(), "the fallback compares the folded names");
    let (found, _) = resolve_reads(200, false, "/D0/FILE000123.TXT");
    assert!(found.is_none(), "a case-sensitive one does not");
}

/// `n` files of distinct sizes and names, `in_big` of them in the folder `/big` and the
/// rest in `/rest`, the sizes spread over both folders.
fn sized(n: usize, in_big: usize) -> (KvStore, TempDir) {
    let dir = TempDir::new("kv-cost-sized");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let tree = |parent: Option<Uuid>, name: &str| {
        Field::new("loc", Value::TreeRef { parent, name: name.into() })
    };
    let root = w.create_metarecord_with_uuid(uuids.next(), vec![tree(None, "")]).unwrap().uuid;
    let big =
        w.create_metarecord_with_uuid(uuids.next(), vec![tree(Some(root), "big")]).unwrap().uuid;
    let rest =
        w.create_metarecord_with_uuid(uuids.next(), vec![tree(Some(root), "rest")]).unwrap().uuid;
    for i in 0..n {
        let folder = if i < in_big { big } else { rest };
        let size = ((i * 7_919) % n) as i64 * 64;
        w.create_metarecord_with_uuid(
            uuids.next(),
            vec![
                tree(Some(folder), &format!("file{i:06}.txt")),
                Field::new("name", Value::String(format!("file{i:06}.txt"))),
                Field::new("size", Value::Int(size)),
            ],
        )
        .unwrap();
    }
    w.commit().unwrap();
    (kv, dir)
}

/// The cold measurement of November 2026 (doc "Query planner"): a range
/// holding 1 % of the repository, bounded by a folder holding a fifth of it.
/// Probing the folder's files reads a few scattered keys each; walking the
/// range reads its own rows. The `and` must cost no more than its operands
/// evaluated alone — the range walked, the folder listed.
#[test]
fn a_narrow_range_in_a_wide_folder_walks_the_range() {
    let n = 16_000;
    let (kv, _dir) = sized(n, 3_200);
    let folder = Query::FollowsTransitive {
        field: "loc".into(),
        target: FollowTarget::Path("/big".into()),
        inclusive: false,
    };
    let range = int(gt, "size", (n as i64 - n as i64 / 100) * 64);
    let (_, alone_range) = reads(&kv, &range, &[], true);
    let (_, alone_folder) = reads(&kv, &folder, &[], true);
    let (found, both) = reads(&kv, &and(vec![folder, range]), &[], true);
    assert!(found > 0);
    assert!(
        both <= alone_range + alone_folder + 50,
        "{both} keys, against {alone_range} for the range and {alone_folder} for the folder"
    );
}

/// Two scans, a name pattern every file holds and a range holding 1 % of
/// them (doc "Query planner", the order of an `and`): the range is the
/// narrower, by its histogram, so it is evaluated first and the pattern checks
/// its records only — in either order of the query.
#[test]
fn of_two_scans_the_narrower_goes_first() {
    let n = 16_000;
    let (kv, _dir) = sized(n, 0);
    let range = int(gt, "size", (n as i64 - n as i64 / 100) * 64);
    let text = matches("name", "file");
    let (in_range, alone_range) = reads(&kv, &range, &[], true);
    let (_, alone_text) = reads(&kv, &text, &[], true);
    let (found, text_first) = reads(&kv, &and(vec![text.clone(), range.clone()]), &[], true);
    let (_, range_first) = reads(&kv, &and(vec![range, text]), &[], true);
    assert_eq!(found, in_range);
    assert_eq!(text_first, range_first, "the order of the query does not matter");
    let probed = 4 * in_range as u64;
    assert!(
        text_first <= alone_range + probed + 50,
        "{text_first} keys, against {alone_range} for the range, {probed} to probe its \
         records, {alone_text} for the pattern alone"
    );
}

/// Within one write transaction nothing else writes: a record is decoded the
/// first time the transaction needs it, every operation works on that form,
/// and it is encoded once, at the commit (doc "Writes and atomicity"). Before
/// that, each `set_field` decoded the whole record three times and encoded it
/// twice, and a transaction of N writes to a record of K rows cost N × K.
#[test]
fn a_record_is_decoded_and_encoded_once_per_write_transaction() {
    let dir = TempDir::new("kv-cost");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let fields = (0..50).map(|j| Field::new(format!("f{j:02}"), Value::Int(j))).collect();
    let uuid = w.create_metarecord_with_uuid(uuids.next(), fields).unwrap().uuid;
    w.commit().unwrap();

    let (decoded, encoded) = kv.record_codings();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    for i in 0..100 {
        w.set_field(uuid, "count", Value::Int(i)).unwrap();
    }
    w.commit().unwrap();
    let (d, e) = kv.record_codings();
    assert_eq!((d - decoded, e - encoded), (1, 1), "decodes and encodes of the record");

    let record = kv.metarecord(uuid).unwrap().expect("the record");
    let count: Vec<_> = record.fields.iter().filter(|f| f.name == "count").collect();
    assert_eq!(count.len(), 1);
    assert_eq!(count[0].value, Value::Int(99));
}

/// A write to a field works on the transaction's decoded record in place, and
/// on that field alone: it copies the field's rows, not the record's (doc
/// "Writes and atomicity"). Before, each `set_field` copied the whole record
/// about ten times, and N writes to a record of K rows cost N × K in copies.
#[test]
fn a_write_to_a_field_copies_the_field_not_the_record() {
    let copies = |k: i64| {
        let dir = TempDir::new("kv-cost");
        let mut kv = KvStore::open(dir.path()).unwrap();
        let mut w = Writer::begin(&mut kv, None).unwrap();
        let mut uuids = Uuids::default();
        let fields = (0..k).map(|j| Field::new(format!("f{j:05}"), Value::Int(j))).collect();
        let uuid = w.create_metarecord_with_uuid(uuids.next(), fields).unwrap().uuid;
        w.commit().unwrap();
        let before = kv.rows_copied();
        let mut w = Writer::begin(&mut kv, None).unwrap();
        for i in 0..100 {
            w.set_field(uuid, "count", Value::Int(i)).unwrap();
        }
        w.commit().unwrap();
        let record = kv.metarecord(uuid).unwrap().expect("the record");
        assert_eq!(record.fields.len(), k as usize + 1);
        kv.rows_copied() - before
    };
    let (small, large) = (copies(50), copies(5000));
    assert_eq!(small, large, "rows copied by 100 set_field, for 50 and 5000 fields");
    assert!(small <= 100 * 10, "{small} rows copied by 100 set_field of one row");
}

/// Operations that differ only by their target extend the last entry of the
/// log (doc "Log storage"): within one write transaction its chunk is held
/// decoded, each operation pushes to it, and it is encoded once — at the
/// commit, or when the entry moves to its next chunk. Before, each operation
/// decoded and encoded the whole chunk, up to 4096 targets and their before.
#[test]
fn the_chunk_an_entry_is_extended_in_is_coded_once_per_write_transaction() {
    let dir = TempDir::new("kv-cost");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let n = 5000;
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let uuids: Vec<Uuid> = (0..n)
        .map(|i| {
            w.create_metarecord_with_uuid(uuids.next(), vec![Field::new("n", Value::Int(i))])
                .unwrap()
                .uuid
        })
        .collect();
    w.commit().unwrap();

    let (decoded, encoded) = kv.log_chunk_codings();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    for &u in &uuids {
        w.set_field(u, "tag", Value::Int(1)).unwrap();
    }
    w.commit().unwrap();
    let (d, e) = kv.log_chunk_codings();
    // One entry of two chunks, 4096 and 904 targets.
    assert_eq!((d - decoded, e - encoded), (0, 2), "log chunks decoded and encoded");

    // The log reads every operation back, and its before.
    let ops = Log::ops_back(&kv, i64::MAX, Some(n as usize)).unwrap();
    let targets: Vec<Uuid> = ops.iter().rev().map(|op| op.entity_uuid).collect();
    assert_eq!(targets, uuids);
    for op in [&ops[0], &ops[904], &ops[n as usize - 1]] {
        assert!(Log::before_rows(&kv, op.id).unwrap().is_empty(), "no tag before");
    }
}

/// While writes to many records are pending, a record is read with the
/// entries of its part applied (doc "Mass writes in the store"): the list of
/// the part is decoded once per write transaction, and the transaction's own
/// appends, folds and deletions change that form. Before, every read of a
/// record within it decoded the whole list — four times per `set_field` —,
/// and N writes behind a list of L entries cost N × L.
#[test]
fn a_part_list_is_decoded_once_per_write_transaction() {
    let dir = TempDir::new("kv-cost");
    let mut kv = KvStore::open(dir.path()).unwrap();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    let mut uuids = Uuids::default();
    let uuids: Vec<Uuid> = (0..200)
        .map(|i| {
            w.create_metarecord_with_uuid(uuids.next(), vec![Field::new("n", Value::Int(i))])
                .unwrap()
                .uuid
        })
        .collect();
    w.commit().unwrap();
    for i in 0..20 {
        let mut w = Writer::begin(&mut kv, None).unwrap();
        w.set_mass_threshold(0);
        w.mass_add("tag", Value::Int(i), &uuids).unwrap();
        w.commit().unwrap();
    }
    assert_eq!(kv.pending_writes().unwrap(), 20, "the writes are pending");

    let before = kv.part_lists_decoded();
    let mut w = Writer::begin(&mut kv, None).unwrap();
    for (i, &u) in uuids.iter().enumerate() {
        w.set_field(u, "x", Value::Int(i as i64)).unwrap();
        // Behind the list, a write to many records of the transaction's own.
        if i == 100 {
            w.set_mass_threshold(0);
            w.mass_add("tag", Value::Int(99), &uuids).unwrap();
        }
    }
    w.commit().unwrap();
    assert_eq!(kv.part_lists_decoded() - before, 1, "part lists decoded");

    // Each record reads with every entry applied, its own write kept.
    for (i, &u) in uuids.iter().enumerate() {
        let record = kv.metarecord(u).unwrap().expect("the record");
        let tags = record.fields.iter().filter(|f| f.name == "tag").count();
        assert_eq!(tags, 21, "tags of record {i}");
        let x: Vec<_> = record.fields.iter().filter(|f| f.name == "x").collect();
        assert_eq!(x.len(), 1);
        assert_eq!(x[0].value, Value::Int(i as i64));
    }
}

/// `n` files named as the bench names them, `file0.txt`, `file1.txt`…, a
/// hundred per folder: short names, whose trigrams the field keeps by value.
fn short_names(n: usize) -> (KvStore, TempDir) {
    shared(format!("short names {n}"), || {
        let dir = TempDir::new("kv-cost");
        let mut kv = KvStore::open(dir.path()).unwrap();
        let mut w = Writer::begin(&mut kv, None).unwrap();
        let mut uuids = Uuids::default();
        let tree = |parent: Option<Uuid>, name: &str| {
            Field::new("loc", Value::TreeRef { parent, name: name.into() })
        };
        let root = w.create_metarecord_with_uuid(uuids.next(), vec![tree(None, "")]).unwrap().uuid;
        let mut folder = root;
        for i in 0..n {
            if i % 100 == 0 {
                folder = w
                    .create_metarecord_with_uuid(
                        uuids.next(),
                        vec![tree(Some(root), &format!("d{i}"))],
                    )
                    .unwrap()
                    .uuid;
            }
            w.create_metarecord_with_uuid(
                uuids.next(),
                vec![
                    tree(Some(folder), &format!("file{i}.txt")),
                    Field::new("rating", Value::Int((i % 10) as i64)),
                ],
            )
            .unwrap();
        }
        w.commit().unwrap();
        kv.fold().unwrap();
        (kv, dir)
    })
}

/// A name pattern most names hold (`file1`: 1 111 of 2 000), on a field
/// keeping its trigrams by value. Joining the trigrams' texts reads a few
/// keys per text they share, more than scanning the field's names once: the
/// join gives up after a quarter of that scan, then the search scans, and a
/// page without its count leaves the check to its walk: it reads fewer keys
/// than there are names (it read 4 800 for 2 000 before).
#[test]
fn a_common_name_pattern_costs_no_more_than_a_scan_of_the_names() {
    let n = 2_000;
    let (kv, _root) = short_names(n);
    let q = value_matches("loc", "file1");
    let (found, counted) = reads(&kv, &q, &[], true);
    assert_eq!(found, 1_111);
    assert!(counted < 3 * n as u64 / 2, "counted: {counted} keys for {n} names");
    let (found, page) = reads(&kv, &q, &[], false);
    assert_eq!(found, 50);
    assert!(page < n as u64, "a page: {page} keys for {n} names");
    let q = and(vec![int(gt, "rating", 4), value_matches("loc", "file1")]);
    let (_, page) = reads(&kv, &q, &[], false);
    assert!(page < n as u64, "a page within a range: {page} keys for {n} names");
}

/// Names written one by one after the fold, as the watcher writes new files:
/// each is filed in the bitmaps of its trigrams at once, a key per trigram at
/// most, and a search after them checks none of them unless it matches
/// (with their ids pending, before November 2026, it checked them all until
/// the next fold).
#[test]
fn names_written_after_a_fold_cost_a_key_per_trigram_and_no_check() {
    let n = 2_000;
    let (mut kv, _root) = short_names(n);
    let q = value_matches("loc", "file1");
    let (found, before) = reads(&kv, &q, &[], true);
    assert_eq!(found, 1_111);
    let folder = Forest::new(false).resolve_path(&kv, "loc", "/d0").unwrap().expect("d0");
    // Another seed than the build's, whose uuids the store holds already.
    let mut uuids = Uuids(1 << 63);
    for i in n..n + 50 {
        let name = format!("file{i}.txt");
        let mut w = Writer::begin(&mut kv, None).unwrap();
        w.create_metarecord_with_uuid(
            uuids.next(),
            vec![Field::new(
                "loc",
                Value::TreeRef { parent: Some(folder), name: name.clone().into() },
            )],
        )
        .unwrap();
        w.commit().unwrap();
        let keys = kv.last_write_keys();
        let grams: u64 = ["index_trigram_texts", "index_trigram_holders", "index_trigram_state"]
            .iter()
            .map(|t| keys.get(*t).copied().unwrap_or(0))
            .sum();
        let distinct: std::collections::BTreeSet<_> =
            name.as_bytes().windows(3).map(<[u8]>::to_vec).collect();
        assert!(grams <= distinct.len() as u64, "{name}: {grams} trigram keys: {keys:?}");
    }
    let (found, after) = reads(&kv, &q, &[], true);
    assert_eq!(found, 1_111);
    assert!(after <= before + 5, "a search reads {after} keys after 50 names, {before} before");
}

/// The positions of one node after another, read off the store as the
/// resolution of an `osm` path reads its ancestors: two keys a node, its id
/// and its record. Whether it exists is read once for 65 536 ids, and not
/// again until a write — after which a node deleted has no position.
#[test]
fn the_positions_of_node_after_node_cost_two_keys_each() {
    let (mut kv, _root) = short_names(2_000);
    let forest = Forest::new(false);
    let folders: Vec<Uuid> = (0..20)
        .map(|i| {
            forest.resolve_path(&kv, "loc", &format!("/d{}", i * 100)).unwrap().expect("a folder")
        })
        .collect();
    let before = kv.reads();
    for &f in &folders {
        assert_eq!(kv.positions("loc", f).unwrap().len(), 1);
    }
    let read = kv.reads() - before;
    assert!(read <= 2 * 20 + 1, "{read} keys for the positions of 20 nodes");

    // A file, read once so that its chunk is known, then deleted.
    let file = forest.resolve_path(&kv, "loc", "/d300/file300.txt").unwrap().expect("a file");
    assert_eq!(kv.positions("loc", file).unwrap().len(), 1);
    let mut w = Writer::begin(&mut kv, None).unwrap();
    w.delete_metarecord(file).unwrap();
    w.commit().unwrap();
    assert!(kv.positions("loc", file).unwrap().is_empty(), "a deleted node has a position");
    assert_eq!(kv.positions("loc", folders[4]).unwrap().len(), 1);
}
