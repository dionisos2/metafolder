//! Moving metarecords, files included, from one repository to another loaded in
//! the same daemon (doc "Moving records to another repository") — the shared
//! orchestration of `mf move` and the GUI's `mf:move`.
//!
//! Two phases. The *check* reads both repositories and writes nothing but a
//! rolled-back dry run: collisions, inbound references, sync links, the
//! translation of every outbound reference, B's schema. Every refusal is
//! collected, so the user corrects them in one round. The *run* then goes item
//! by item — create in B, delete from A, move the bytes, refresh — and undoes an
//! item's metadata when its bytes cannot move, so that each record is wholly on
//! one side.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value as Json};
use uuid::Uuid;

use crate::daemon_client::{segment, DaemonClient, DaemonError};
use crate::metarecord::{TreeName, TreePath, Value};

/// What to move, from where to where.
#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub source: Uuid,
    pub target: Uuid,
    /// The query (IR) selecting what moves, in the source.
    pub query: Json,
    /// The directory of the target the matched items land in, in the
    /// `mfr_path` convention (`/inbox`); `None` keeps their relative paths.
    pub dest: Option<TreePath>,
    /// Move even when a record staying in the source references a moved one.
    pub force: bool,
    /// Delete the sync links of the moved records with a third repository.
    pub unlink: bool,
}

/// One reason the move was refused: the record it is about (its path, else its
/// uuid) and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub record: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub enum MoveError {
    /// The check refused the move: nothing was touched.
    Refused(Vec<Refusal>),
    /// A failure outside the check (the daemon, the disk).
    Op(String),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MoveError::Refused(list) => {
                writeln!(f, "the move is refused, nothing was touched:")?;
                for r in list {
                    writeln!(f, "  {}: {}", r.record, r.reason)?;
                }
                Ok(())
            }
            MoveError::Op(m) => f.write_str(m),
        }
    }
}

impl From<DaemonError> for MoveError {
    fn from(e: DaemonError) -> Self {
        MoveError::Op(e.message)
    }
}

/// What a run did.
#[derive(Debug, Clone, Default)]
pub struct MoveReport {
    /// Each item moved, as its path in the target (or its uuid).
    pub moved: Vec<String>,
    /// How many records moved, items' subtrees included.
    pub records: usize,
    /// The item the run stopped at, and why; `None` when everything moved.
    pub stopped: Option<(String, String)>,
    /// The items left in the source after a stop, the stopped one included.
    pub left: Vec<String>,
    /// What went wrong without stopping the run (a refresh refused).
    pub warnings: Vec<String>,
}

/// The fields that describe a record in its repository rather than itself:
/// left behind, the target writing its own (doc "Moving records to another
/// repository").
const LEFT_BEHIND: &[&str] = &[
    "mfr_inode",
    "mfr_mount",
    "mfr_links",
    "mfr_path_old",
    "mfr_watch_exceeded",
    "mfr_duplicate_group",
    "mfr_duplicate_count",
    "mfr_duplicate_reclaimable",
    "mfr_content_hash",
    "mfr_content_size",
];

/// The fields only a duplicate group carries: such a record is the daemon's.
pub(crate) const GROUP_FIELDS: &[&str] = &["mfr_duplicate_count", "mfr_content_hash"];

/// How many records one bulk create carries (the daemon caps it at 1000; fat
/// records also meet its 2 MiB body limit).
const BULK_CHUNK: usize = 250;

/// A record to move, with the fields it has in the source.
#[derive(Debug, Clone)]
struct Node {
    uuid: Uuid,
    fields: Vec<(String, Value)>,
}

/// What a run moves at once: a matched record, with its subtree when it is a
/// directory, and its bytes when it has a file.
#[derive(Debug, Clone)]
struct Item {
    /// Parent first.
    nodes: Vec<Node>,
    /// The file's path in the source and in the target; `None` for a record
    /// with no file.
    src: Option<TreePath>,
    dst: Option<TreePath>,
    label: String,
}

/// A record the target lacks and the move makes there: a tag, a directory.
#[derive(Debug, Clone)]
struct Planned {
    uuid: Uuid,
    field: String,
    value: Value,
    path: TreePath,
}

/// The move, checked: what the run writes.
struct Plan {
    items: Vec<Item>,
    /// The fields each moved record gets in the target.
    translated: HashMap<Uuid, Vec<(String, Value)>>,
    planned: Vec<Planned>,
    /// `(pair prefix, link uuid)` of each sync link `--unlink` deletes.
    unlinks: Vec<(String, String)>,
    root_a: PathBuf,
    root_b: PathBuf,
}

pub(crate) fn hex(u: Uuid) -> String {
    u.as_simple().to_string()
}

pub(crate) fn repo_base(repo: Uuid) -> String {
    format!("/repos/{}", hex(repo))
}

/// The directory `dest` (`/inbox`, `inbox/`, `/` …) joined with `name`, in the
/// `mfr_path` convention.
pub fn dest_path(dest: &TreePath, name: &TreeName) -> TreePath {
    let mut bytes: Vec<u8> = dest.as_bytes().to_vec();
    while bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    if bytes.first() != Some(&b'/') {
        bytes.insert(0, b'/');
    }
    if bytes.len() > 1 {
        bytes.push(b'/');
    }
    bytes.extend_from_slice(name.as_bytes());
    TreePath::from_bytes(bytes)
}

/// A daemon record's fields as `(name, value)`.
pub(crate) fn parse_fields(record: &Json) -> Vec<(String, Value)> {
    record["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let name = f["name"].as_str()?.to_string();
            let value: Value = serde_json::from_value(f["value"].clone()).ok()?;
            Some((name, value))
        })
        .collect()
}

fn mfr_path_of(fields: &[(String, Value)]) -> Option<(Option<Uuid>, TreeName)> {
    fields.iter().find_map(|(n, v)| match (n.as_str(), v) {
        ("mfr_path", Value::TreeRef { parent, name }) => Some((*parent, name.clone())),
        _ => None,
    })
}

fn record_uuid(record: &Json) -> Result<Uuid, MoveError> {
    record["uuid"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| MoveError::Op("the daemon answered a record with no uuid".into()))
}

/// The paths of `record` in `field`'s forest.
fn tree_paths(
    client: &dyn DaemonClient,
    repo: Uuid,
    record: Uuid,
    field: &str,
) -> Result<Vec<TreePath>, MoveError> {
    let resp = client.get(&format!(
        "{}/metarecords/{}/fields/{}/resolve-tree",
        repo_base(repo),
        hex(record),
        segment(field)
    ))?;
    Ok(crate::sync::lookup::paths_in(&resp["paths"]))
}

pub(crate) fn resolve(
    client: &dyn DaemonClient,
    repo: Uuid,
    field: &str,
    path: &TreePath,
) -> Result<Option<Uuid>, MoveError> {
    let resp = client.post(
        &format!("{}/tree/resolve-path", repo_base(repo)),
        &json!({"field": field, "path": path, "form": "verbatim"}),
    )?;
    Ok(resp["uuid"].as_str().and_then(|s| Uuid::parse_str(s).ok()))
}

/// Every record a query matches, whole.
fn query_all(client: &dyn DaemonClient, repo: Uuid, query: &Json) -> Result<Vec<Json>, MoveError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut body = json!({"query": query, "select": "*", "limit": 500});
        if let Some(c) = &cursor {
            body["cursor"] = json!(c);
        }
        let page = client.post(&format!("{}/query", repo_base(repo)), &body)?;
        out.extend(page["results"].as_array().into_iter().flatten().cloned());
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => return Ok(out),
        }
    }
}

pub(crate) fn repo_root(client: &dyn DaemonClient, repo: Uuid) -> Result<PathBuf, MoveError> {
    let info = client.get(&repo_base(repo))?;
    info["root"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| MoveError::Op(format!("repository {} has no root", hex(repo))))
}

/// Moves what `req` selects; see the module's documentation.
pub fn move_records(client: &dyn DaemonClient, req: &MoveRequest) -> Result<MoveReport, MoveError> {
    if req.source == req.target {
        return Err(MoveError::Op("the source and the target are the same repository".into()));
    }
    let plan = check(client, req)?;
    Ok(run(client, req, plan))
}

// ── The check ────────────────────────────────────────────────────────────────

struct Checker<'a> {
    client: &'a dyn DaemonClient,
    req: &'a MoveRequest,
    refusals: Vec<Refusal>,
    /// Every moved record.
    moved: HashSet<Uuid>,
    planned: Vec<Planned>,
    /// `(field, path)` → the target's record there, found or planned.
    found: HashMap<(String, TreePath), Uuid>,
    root_b_record: Option<Uuid>,
    labels: HashMap<Uuid, String>,
}

impl Checker<'_> {
    fn refuse(&mut self, record: impl Into<String>, reason: impl Into<String>) {
        self.refusals.push(Refusal { record: record.into(), reason: reason.into() });
    }

    /// A record of the source as the user knows it: its path, else its uuid.
    fn label(&mut self, record: Uuid) -> Result<String, MoveError> {
        if let Some(l) = self.labels.get(&record) {
            return Ok(l.clone());
        }
        let label = match tree_paths(self.client, self.req.source, record, "mfr_path") {
            Ok(paths) if !paths.is_empty() => format!("{} ({})", paths[0].display(), hex(record)),
            _ => hex(record),
        };
        self.labels.insert(record, label.clone());
        Ok(label)
    }

    fn root_b(&mut self) -> Result<Uuid, MoveError> {
        if let Some(u) = self.root_b_record {
            return Ok(u);
        }
        let u = crate::daemon_client::repo_root_metarecord(self.client, &hex(self.req.target))?;
        self.root_b_record = Some(u);
        Ok(u)
    }

    /// The target's record at `path` in `field`'s forest — planned, with the
    /// ancestors it lacks, when there is none.
    fn find_or_plan(
        &mut self,
        field: &str,
        path: &TreePath,
        hierarchy: bool,
    ) -> Result<Uuid, MoveError> {
        if field == "mfr_path" && (path.is_empty() || path == "/") {
            return self.root_b();
        }
        let key = (field.to_string(), path.clone());
        if let Some(u) = self.found.get(&key) {
            return Ok(*u);
        }
        let uuid = match resolve(self.client, self.req.target, field, path)? {
            Some(u) => u,
            None => {
                let Some((parent_path, name)) = path.split_last() else {
                    return Err(MoveError::Op(format!("no root of the {field} forest")));
                };
                let parent = match parent_path {
                    Some(p) => Some(self.find_or_plan(field, &p, hierarchy)?),
                    None => None,
                };
                let value = if hierarchy {
                    Value::HierarchyRef { parent, name }
                } else {
                    Value::TreeRef { parent, name }
                };
                let uuid = Uuid::new_v4();
                self.planned.push(Planned {
                    uuid,
                    field: field.to_string(),
                    value,
                    path: path.clone(),
                });
                uuid
            }
        };
        self.found.insert(key, uuid);
        Ok(uuid)
    }

    /// The target's counterpart of `target`, a record staying in the source
    /// that a moved `record` references by a `ref`; `None` (and a refusal) when
    /// it has none.
    fn translate_ref(&mut self, record: Uuid, target: Uuid) -> Result<Option<Uuid>, MoveError> {
        let fields = match self.client.get(&format!(
            "{}/metarecords/{}",
            repo_base(self.req.source),
            hex(target)
        )) {
            Ok(r) => parse_fields(&r),
            Err(e) if e.is_not_found() => {
                // A dangling reference stays dangling: nothing to translate.
                return Ok(Some(target));
            }
            Err(e) => return Err(e.into()),
        };
        let mut positions: Vec<(String, bool)> = Vec::new();
        for (name, value) in &fields {
            let hierarchy = matches!(value, Value::HierarchyRef { .. });
            if value.position().is_some() && !positions.iter().any(|(n, _)| n == name) {
                positions.push((name.clone(), hierarchy));
            }
        }
        for (field, hierarchy) in positions {
            let Some(path) =
                tree_paths(self.client, self.req.source, target, &field)?.into_iter().next()
            else {
                continue;
            };
            if field == "mfr_path" {
                // A file: making a record for it would make a record with no
                // file behind it.
                return match resolve(self.client, self.req.target, &field, &path)? {
                    Some(u) => Ok(Some(u)),
                    None => {
                        let label = self.label(record)?;
                        self.refuse(
                            label,
                            format!(
                                "references the file {} ({}), which the target does not have",
                                path.display(),
                                hex(target)
                            ),
                        );
                        Ok(None)
                    }
                };
            }
            return Ok(Some(self.find_or_plan(&field, &path, hierarchy)?));
        }
        let label = self.label(record)?;
        self.refuse(
            label,
            format!(
                "references {}, which has no position to find it by in the target",
                hex(target)
            ),
        );
        Ok(None)
    }

    /// The target's counterpart of `parent`, a node staying in the source that a
    /// moved `record` is placed under in `field`'s forest.
    fn translate_parent(
        &mut self,
        record: Uuid,
        field: &str,
        parent: Uuid,
        hierarchy: bool,
    ) -> Result<Option<Uuid>, MoveError> {
        match tree_paths(self.client, self.req.source, parent, field)?.into_iter().next() {
            Some(path) => Ok(Some(self.find_or_plan(field, &path, hierarchy)?)),
            None => {
                let label = self.label(record)?;
                self.refuse(label, format!("its parent in {field} has no path"));
                Ok(None)
            }
        }
    }

    /// `node`'s fields as the target gets them. `top` is its new `mfr_path`
    /// when it is the top of an item with a file.
    fn translate(
        &mut self,
        node: &Node,
        top: Option<Value>,
    ) -> Result<Vec<(String, Value)>, MoveError> {
        let mut out = Vec::new();
        for (name, value) in &node.fields {
            if LEFT_BEHIND.contains(&name.as_str()) {
                continue;
            }
            if name == "mfr_path" {
                if let Some(top) = &top {
                    out.push((name.clone(), top.clone()));
                    continue;
                }
            }
            let translated = match value {
                Value::Ref(u) if !self.moved.contains(u) => {
                    self.translate_ref(node.uuid, *u)?.map(Value::Ref)
                }
                Value::TreeRef { parent: Some(p), name: leaf } if !self.moved.contains(p) => self
                    .translate_parent(node.uuid, name, *p, false)?
                    .map(|q| Value::TreeRef { parent: Some(q), name: leaf.clone() }),
                Value::HierarchyRef { parent: Some(p), name: leaf } if !self.moved.contains(p) => {
                    self.translate_parent(node.uuid, name, *p, true)?
                        .map(|q| Value::HierarchyRef { parent: Some(q), name: leaf.clone() })
                }
                other => Some(other.clone()),
            };
            if let Some(v) = translated {
                out.push((name.clone(), v));
            }
        }
        Ok(out)
    }
}

/// The items `req.query` selects: each matched record, with its `mfr_path`
/// subtree; a record under another matched one is part of that one's item.
fn gather(c: &mut Checker) -> Result<Vec<Item>, MoveError> {
    let client = c.client;
    let source = c.req.source;
    let matched = query_all(client, source, &c.req.query)?;
    let mut items: Vec<Item> = Vec::new();
    for record in &matched {
        let uuid = record_uuid(record)?;
        let fields = parse_fields(record);
        if fields.iter().any(|(n, _)| GROUP_FIELDS.contains(&n.as_str())) {
            let label = c.label(uuid)?;
            c.refuse(label, "a duplicate group is the daemon's, it never moves");
            continue;
        }
        let Some((parent, name)) = mfr_path_of(&fields) else {
            items.push(Item {
                nodes: vec![Node { uuid, fields }],
                src: None,
                dst: None,
                label: hex(uuid),
            });
            continue;
        };
        if parent.is_none() {
            c.refuse(hex(uuid), "the repository root never moves");
            continue;
        }
        let Some(src) = tree_paths(client, source, uuid, "mfr_path")?.into_iter().next() else {
            let label = c.label(uuid)?;
            c.refuse(label, "its position has no path");
            continue;
        };
        let dst = match &c.req.dest {
            Some(dest) => dest_path(dest, &name),
            None => src.clone(),
        };
        let mut nodes = vec![Node { uuid, fields }];
        let captured = crate::trash::capture_nodes(client, &hex(source), record)?;
        for n in captured.into_iter().filter(|n| n.trashed && n.uuid != hex(uuid)) {
            let Ok(u) = Uuid::parse_str(&n.uuid) else { continue };
            let fields =
                n.fields.map(|f| parse_fields(&json!({ "fields": f }))).unwrap_or_default();
            nodes.push(Node { uuid: u, fields });
        }
        let ordered = order_parent_first(nodes);
        items.push(Item {
            nodes: ordered,
            label: dst.display().into_owned(),
            src: Some(src),
            dst: Some(dst),
        });
    }
    // An item inside another's subtree is that one's.
    let inner: HashSet<Uuid> =
        items.iter().flat_map(|i| i.nodes.iter().skip(1).map(|n| n.uuid)).collect();
    items.retain(|i| !inner.contains(&i.nodes[0].uuid));
    Ok(items)
}

/// `nodes` (the item's top first) with each record after its `mfr_path`
/// parent, as the target's forest needs them created.
fn order_parent_first(nodes: Vec<Node>) -> Vec<Node> {
    let as_trashed: Vec<crate::trash::TrashedNode> = nodes
        .iter()
        .map(|n| crate::trash::TrashedNode {
            uuid: hex(n.uuid),
            parent: mfr_path_of(&n.fields).and_then(|(p, _)| p).map(hex),
            name: mfr_path_of(&n.fields).map(|(_, n)| n).unwrap_or_else(|| "".into()),
            fields: None,
            trashed: true,
        })
        .collect();
    let mut by_uuid: HashMap<String, Node> = nodes.into_iter().map(|n| (hex(n.uuid), n)).collect();
    crate::trash::relink_order(&as_trashed)
        .into_iter()
        .filter_map(|t| by_uuid.remove(&t.uuid))
        .collect()
}

fn check(client: &dyn DaemonClient, req: &MoveRequest) -> Result<Plan, MoveError> {
    let root_a = repo_root(client, req.source)?;
    let root_b = repo_root(client, req.target)?;
    let mut c = Checker {
        client,
        req,
        refusals: Vec::new(),
        moved: HashSet::new(),
        planned: Vec::new(),
        found: HashMap::new(),
        root_b_record: None,
        labels: HashMap::new(),
    };
    let items = gather(&mut c)?;
    if items.is_empty() && c.refusals.is_empty() {
        return Err(MoveError::Op("the query matches nothing to move".into()));
    }
    c.moved = items.iter().flat_map(|i| i.nodes.iter().map(|n| n.uuid)).collect();
    let all: Vec<Uuid> = c.moved.iter().copied().collect();

    check_collisions(&mut c, &items, &root_a, &root_b)?;
    check_uuids_free(&mut c, &all)?;
    if !req.force {
        check_referrers(&mut c, &all)?;
    }
    let unlinks = check_sync_links(&mut c)?;

    // The translation, item by item.
    let mut translated: HashMap<Uuid, Vec<(String, Value)>> = HashMap::new();
    for item in &items {
        let top = match &item.dst {
            Some(dst) => {
                let Some((Some(parent_path), name)) = dst.split_last() else {
                    c.refuse(item.label.clone(), "lands on no directory of the target");
                    continue;
                };
                let parent = c.find_or_plan("mfr_path", &parent_path, false)?;
                Some(Value::TreeRef { parent: Some(parent), name })
            }
            None => None,
        };
        for (i, node) in item.nodes.iter().enumerate() {
            let fields = c.translate(node, if i == 0 { top.clone() } else { None })?;
            translated.insert(node.uuid, fields);
        }
    }

    if c.refusals.is_empty() {
        check_schema(&mut c, &items, &translated)?;
    }
    if !c.refusals.is_empty() {
        return Err(MoveError::Refused(c.refusals));
    }
    Ok(Plan { items, translated, planned: c.planned, unlinks, root_a, root_b })
}

fn check_collisions(
    c: &mut Checker,
    items: &[Item],
    root_a: &Path,
    root_b: &Path,
) -> Result<(), MoveError> {
    let mut seen: HashSet<TreePath> = HashSet::new();
    for item in items {
        let (Some(src), Some(dst)) = (&item.src, &item.dst) else { continue };
        let on_disk = |root: &Path, rel: &TreePath| {
            crate::fsentry::join_tree(root, rel).map_err(MoveError::Op)
        };
        if std::fs::symlink_metadata(on_disk(root_a, src)?).is_err() {
            c.refuse(item.label.clone(), format!("{} is not on disk in the source", src.display()));
        }
        let taken_on_disk = std::fs::symlink_metadata(on_disk(root_b, dst)?).is_ok();
        let taken_in_store = resolve(c.client, c.req.target, "mfr_path", dst)?.is_some();
        if taken_on_disk || taken_in_store {
            c.refuse(item.label.clone(), format!("{} already exists in the target", dst.display()));
        }
        if !seen.insert(dst.clone()) {
            c.refuse(item.label.clone(), format!("two items would land at {}", dst.display()));
        }
    }
    Ok(())
}

/// A moved record keeps its uuid: the target must not hold it already.
fn check_uuids_free(c: &mut Checker, all: &[Uuid]) -> Result<(), MoveError> {
    for chunk in all.chunks(500) {
        let uuids: Vec<String> = chunk.iter().map(|u| hex(*u)).collect();
        let query = json!({"type": "uuid_in", "uuids": uuids});
        for record in query_all(c.client, c.req.target, &query)? {
            let uuid = record_uuid(&record)?;
            let label = c.label(uuid)?;
            c.refuse(label, "the target already holds a record with this uuid");
        }
    }
    Ok(())
}

fn check_referrers(c: &mut Checker, all: &[Uuid]) -> Result<(), MoveError> {
    let uuids: Vec<String> = all.iter().map(|u| hex(*u)).collect();
    let resp = c.client.post(
        &format!("{}/metarecords/move-out", repo_base(c.req.source)),
        &json!({"uuids": uuids, "check": true}),
    )?;
    for r in resp["referrers"].as_array().into_iter().flatten() {
        let Some(u) = r.as_str().and_then(|s| Uuid::parse_str(s).ok()) else { continue };
        let label = c.label(u)?;
        c.refuse(label, "references a moved record and stays (--force leaves it dangling)");
    }
    Ok(())
}

/// The sync links of the moved records with every other loaded repository:
/// refusals, or with `--unlink` the links to delete.
fn check_sync_links(c: &mut Checker) -> Result<Vec<(String, String)>, MoveError> {
    let mut unlinks = Vec::new();
    let repos = c.client.get("/repos")?;
    for repo in repos.as_array().into_iter().flatten() {
        let Some(other) = repo["repo_uuid"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
            continue;
        };
        if other == c.req.source {
            continue;
        }
        let name = repo["name"].as_str().unwrap_or("?").to_string();
        let (lo, hi) = crate::sync::canonical_pair(c.req.source, other);
        let prefix = crate::sync::pair_prefix(lo, hi);
        let links = match c.client.get(&format!("{prefix}/links")) {
            Ok(l) => l,
            // A repository the daemon cannot serve now — out of service, its
            // root gone — counts as not loaded: no sync runs with it either.
            Err(e) if e.status.is_some() => continue,
            Err(e) => return Err(e.into()),
        };
        let mine = if lo == c.req.source { "record_a" } else { "record_b" };
        for link in links["links"].as_array().into_iter().flatten() {
            let Some(record) = link[mine].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                continue;
            };
            if !c.moved.contains(&record) {
                continue;
            }
            let label = c.label(record)?;
            if other == c.req.target {
                c.refuse(label, "is linked by sync to a record of the target itself");
            } else if !c.req.unlink {
                c.refuse(
                    label,
                    format!(
                        "is linked by sync to a record of {name}, whose next sync would delete \
                         it (--unlink deletes the link)"
                    ),
                );
            } else if let Some(l) = link["uuid"].as_str() {
                unlinks.push((prefix.clone(), l.to_string()));
            }
        }
    }
    Ok(unlinks)
}

fn fields_json(fields: &[(String, Value)]) -> Json {
    Json::Array(fields.iter().map(|(n, v)| json!({"name": n, "value": v})).collect())
}

fn planned_json(p: &Planned) -> Json {
    json!({"uuid": hex(p.uuid), "fields": [{"name": p.field, "value": p.value}]})
}

/// Validates every record as the target would write it, by dry runs that
/// answer every schema violation (doc "Metarecord endpoints").
fn check_schema(
    c: &mut Checker,
    items: &[Item],
    translated: &HashMap<Uuid, Vec<(String, Value)>>,
) -> Result<(), MoveError> {
    let mut records: Vec<Json> = c.planned.iter().map(planned_json).collect();
    for item in items {
        for node in &item.nodes {
            records.push(
                json!({"uuid": hex(node.uuid), "fields": fields_json(&translated[&node.uuid])}),
            );
        }
    }
    let uri = format!("{}/metarecords/bulk", repo_base(c.req.target));
    for chunk in records.chunks(BULK_CHUNK) {
        let body = json!({"metarecords": chunk, "force": true, "dry_run": true});
        let resp = match c.client.post(&uri, &body) {
            Ok(resp) => resp,
            // Any refusal but the schema's is the batch's, naming no record.
            Err(e) if e.status == Some(400) || e.status == Some(409) => {
                c.refuse("the target", format!("refuses the move: {}", e.message));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        for v in resp["violations"].as_array().into_iter().flatten() {
            let record = v["metarecord_uuid"].as_str().and_then(|s| Uuid::parse_str(s).ok());
            let label = match record {
                Some(u) => c.label(u)?,
                None => "the target".to_string(),
            };
            let field = v["field"].as_str().unwrap_or("?");
            let message = v["message"].as_str().unwrap_or("");
            c.refuse(label, format!("the target's schema refuses {field}: {message}"));
        }
    }
    Ok(())
}

// ── The run ──────────────────────────────────────────────────────────────────

/// Creates `records` in chunks; on a refusal, how many were created before it
/// (a chunk is all or nothing).
fn bulk_create(
    client: &dyn DaemonClient,
    repo: Uuid,
    records: &[Json],
) -> Result<(), (DaemonError, usize)> {
    let mut created = 0;
    for chunk in records.chunks(BULK_CHUNK) {
        client
            .post(
                &format!("{}/metarecords/bulk", repo_base(repo)),
                &json!({"metarecords": chunk, "force": true}),
            )
            .map_err(|e| (e, created))?;
        created += chunk.len();
    }
    Ok(())
}

fn move_out(
    client: &dyn DaemonClient,
    repo: Uuid,
    uuids: &[Uuid],
    force: bool,
) -> Result<(), DaemonError> {
    let uuids: Vec<String> = uuids.iter().map(|u| hex(*u)).collect();
    client.post(
        &format!("{}/metarecords/move-out", repo_base(repo)),
        &json!({"uuids": uuids, "force": force}),
    )?;
    Ok(())
}

/// Takes back what was created in the target: those records only, whatever
/// references them there.
fn take_back_target(
    client: &dyn DaemonClient,
    req: &MoveRequest,
    uuids: &[Uuid],
) -> Option<String> {
    move_out(client, req.target, uuids, true).err().map(|e| e.message)
}

/// The items that must move together: those tied by a position — a record of
/// one placed under a record of another, in any forest. The target wants the
/// parent first, the source must not lose it before the child: only one write
/// on each side does both.
fn groups(items: &[Item]) -> Vec<Vec<usize>> {
    let owner: HashMap<Uuid, usize> = items
        .iter()
        .enumerate()
        .flat_map(|(i, item)| item.nodes.iter().map(move |n| (n.uuid, i)))
        .collect();
    let mut root: Vec<usize> = (0..items.len()).collect();
    fn find(root: &mut [usize], i: usize) -> usize {
        let mut i = i;
        while root[i] != i {
            root[i] = root[root[i]];
            i = root[i];
        }
        i
    }
    for (i, item) in items.iter().enumerate() {
        for node in &item.nodes {
            for (_, value) in &node.fields {
                let Some((Some(parent), _)) = value.position() else { continue };
                if let Some(&j) = owner.get(&parent) {
                    let (ri, rj) = (find(&mut root, i), find(&mut root, j));
                    root[ri] = rj;
                }
            }
        }
    }
    let mut by_root: Vec<(usize, Vec<usize>)> = Vec::new();
    for i in 0..items.len() {
        let r = find(&mut root, i);
        match by_root.iter_mut().find(|(k, _)| *k == r) {
            Some((_, members)) => members.push(i),
            None => by_root.push((r, vec![i])),
        }
    }
    by_root.into_iter().map(|(_, members)| members).collect()
}

/// `nodes` with each after its parents in every forest, among themselves, as
/// the target creates them; a cycle (none should be) keeps the given order.
fn topological(nodes: Vec<&Node>) -> Vec<&Node> {
    let present: HashSet<Uuid> = nodes.iter().map(|n| n.uuid).collect();
    let mut placed: HashSet<Uuid> = HashSet::new();
    let mut out = Vec::with_capacity(nodes.len());
    let mut remaining = nodes;
    while !remaining.is_empty() {
        let before = remaining.len();
        let mut next = Vec::new();
        for node in remaining {
            let ready = node.fields.iter().all(|(_, v)| match v.position() {
                Some((Some(p), _)) => {
                    p == node.uuid || !present.contains(&p) || placed.contains(&p)
                }
                _ => true,
            });
            if ready {
                placed.insert(node.uuid);
                out.push(node);
            } else {
                next.push(node);
            }
        }
        if next.len() == before {
            out.extend(next);
            break;
        }
        remaining = next;
    }
    out
}

fn run(client: &dyn DaemonClient, req: &MoveRequest, plan: Plan) -> MoveReport {
    let mut report = MoveReport::default();
    let groups = groups(&plan.items);
    let stop = |report: &mut MoveReport, g: usize, why: String| {
        let left: Vec<String> =
            groups[g..].iter().flatten().map(|&i| plan.items[i].label.clone()).collect();
        report.stopped = Some((left[0].clone(), why));
        report.left = left;
    };

    // What the target lacks: tags, and the directories the items land in.
    if !plan.planned.is_empty() {
        let records: Vec<Json> = plan.planned.iter().map(planned_json).collect();
        if let Err((e, _)) = bulk_create(client, req.target, &records) {
            stop(&mut report, 0, format!("making what the target lacks: {}", e.message));
            return report;
        }
        for p in plan.planned.iter().filter(|p| p.field == "mfr_path") {
            match crate::fsentry::join_tree(&plan.root_b, &p.path) {
                Ok(dir) => {
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        report.warnings.push(format!("{}: {e}", dir.display()));
                    }
                }
                Err(e) => report.warnings.push(e),
            }
            refresh(client, req.target, p.uuid, &mut report);
        }
    }
    for (prefix, link) in &plan.unlinks {
        if let Err(e) = client.request("DELETE", &format!("{prefix}/links/{link}"), None) {
            stop(&mut report, 0, format!("deleting a sync link: {}", e.message));
            return report;
        }
    }

    for (g, members) in groups.iter().enumerate() {
        let items: Vec<&Item> = members.iter().map(|&i| &plan.items[i]).collect();
        let nodes = topological(items.iter().flat_map(|it| it.nodes.iter()).collect());
        let uuids: Vec<Uuid> = nodes.iter().map(|n| n.uuid).collect();
        let records: Vec<Json> = nodes
            .iter()
            .map(|n| json!({"uuid": hex(n.uuid), "fields": fields_json(&plan.translated[&n.uuid])}))
            .collect();
        // 1. The records, in the target.
        if let Err((e, created)) = bulk_create(client, req.target, &records) {
            let mut why = format!("creating its records in the target: {}", e.message);
            if created > 0 {
                if let Some(more) = take_back_target(client, req, &uuids[..created]) {
                    why.push_str(&format!("; taking them back failed too: {more}"));
                }
            }
            stop(&mut report, g, why);
            return report;
        }
        // 2. Out of the source, forced: the check found nothing outside the
        // move referencing it, and what the rest of the move still holds
        // there goes next.
        if let Err(e) = move_out(client, req.source, &uuids, true) {
            let mut why = format!("deleting its records from the source: {}", e.message);
            if let Some(more) = take_back_target(client, req, &uuids) {
                why.push_str(&format!("; taking them back from the target failed too: {more}"));
            }
            stop(&mut report, g, why);
            return report;
        }
        // 3. The bytes; on a failure, those already moved go back.
        let mut done: Vec<&Item> = Vec::new();
        for item in &items {
            let (Some(src), Some(dst)) = (&item.src, &item.dst) else { continue };
            if let Err(why) = move_bytes(&plan.root_a, src, &plan.root_b, dst) {
                let mut why = format!("moving {}: {why}", item.label);
                for back in done.iter().rev() {
                    let (Some(src), Some(dst)) = (&back.src, &back.dst) else { continue };
                    if let Err(e) = move_bytes(&plan.root_b, dst, &plan.root_a, src) {
                        why.push_str(&format!("; moving {} back failed: {e}", back.label));
                    }
                }
                if let Some(more) = put_back(client, req, &nodes, &uuids) {
                    why.push_str(&format!("; putting the records back failed: {more}"));
                }
                stop(&mut report, g, why);
                return report;
            }
            done.push(item);
        }
        // 4. The target describes the files as they now are.
        for item in &done {
            for node in &item.nodes {
                if mfr_path_of(&node.fields).is_some() {
                    refresh(client, req.target, node.uuid, &mut report);
                }
            }
        }
        report.records += uuids.len();
        report.moved.extend(items.iter().map(|it| it.label.clone()));
    }
    report
}

/// Moves the entry at `src` under `root_from` to `dst` under `root_to`. When it
/// fails with the source still there, a partial copy is removed: nothing was at
/// `dst` before (the check saw to it).
fn move_bytes(
    root_from: &Path,
    src: &TreePath,
    root_to: &Path,
    dst: &TreePath,
) -> Result<(), String> {
    let from = crate::fsentry::join_tree(root_from, src)?;
    let to = crate::fsentry::join_tree(root_to, dst)?;
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    match crate::trash::move_path(&from, &to) {
        Ok(()) => Ok(()),
        Err(e) => {
            if std::fs::symlink_metadata(&from).is_ok() && std::fs::symlink_metadata(&to).is_ok() {
                if crate::fsentry::is_real_dir(&to) {
                    let _ = std::fs::remove_dir_all(&to);
                } else {
                    let _ = std::fs::remove_file(&to);
                }
            }
            Err(format!("{} → {}: {e}", from.display(), to.display()))
        }
    }
}

/// A group whose bytes could not all move: its records leave the target and
/// come back to the source, at their uuids, with the fields they had.
fn put_back(
    client: &dyn DaemonClient,
    req: &MoveRequest,
    nodes: &[&Node],
    uuids: &[Uuid],
) -> Option<String> {
    let mut errors = Vec::new();
    if let Some(e) = take_back_target(client, req, uuids) {
        errors.push(e);
    }
    let records: Vec<Json> = nodes
        .iter()
        .map(|n| json!({"uuid": hex(n.uuid), "fields": fields_json(&n.fields)}))
        .collect();
    if let Err((e, _)) = bulk_create(client, req.source, &records) {
        errors.push(e.message);
    }
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}

fn refresh(client: &dyn DaemonClient, repo: Uuid, uuid: Uuid, report: &mut MoveReport) {
    let uri = format!("{}/metarecords/{}/refresh", repo_base(repo), hex(uuid));
    if let Err(e) = client.post(&uri, &json!({})) {
        report.warnings.push(format!("refreshing {}: {}", hex(uuid), e.message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_is_joined_in_the_mfr_path_convention() {
        let name = TreeName::from("a.jpg");
        assert_eq!(dest_path(&TreePath::from("inbox/new/"), &name), "/inbox/new/a.jpg");
        assert_eq!(dest_path(&TreePath::from("/inbox"), &name), "/inbox/a.jpg");
        assert_eq!(dest_path(&TreePath::from("/"), &name), "/a.jpg");
        assert_eq!(dest_path(&TreePath::from(""), &name), "/a.jpg");
    }
}
