//! The repository trash-bin (doc "Trash"): the layer the CLI and the GUI share.
//!
//! A single per-repository trash, shared by every metafolder file operation
//! that would overwrite or delete a file (a manual trashing, a revert's
//! overwrite, sync). It guarantees no byte is ever lost: the displaced content
//! is set aside under `internal/trash/` and the user decides later whether to
//! restore or discard it. A trashing takes the metarecords with the bytes
//! (doc "Why the trash owns the metarecord").
//!
//! The bytes are the clients' business — the daemon never touches a file; it
//! reports the repo's `internal_dir` (in `GET /repos/:repo`) so a client can
//! locate the trash, and deletes the metarecords through its one trash endpoint
//! (doc "POST /repos/:repo/metarecords/trash"). This module holds both halves
//! of the client side: the filesystem layer (locating, moving, listing,
//! restoring and pruning the blobs, over a small LMDB index) and the daemon
//! glue (capturing the metarecords, deleting them, recreating and re-linking
//! them on a restore) over [`DaemonClient`].

use crate::date;
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, EnvOpenOptions, WithoutTls};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::daemon_client::{DaemonClient, DaemonError};
use crate::metarecord::{TreeName, TreePath};
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// A trash operation that failed. A thin string wrapper so clients can map it
/// onto their own error types (the CLI's `CliError::Op`, a GUI command's
/// `String`) while the messages stay identical.
#[derive(Debug, Clone)]
pub struct TrashError(pub String);

impl std::fmt::Display for TrashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrashError {}

/// Why a file was trashed — provenance recorded in the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// A file a revert's move would have overwritten. Entries written before
    /// the log stopped being a tree say `rollback` (doc "The operation log").
    #[serde(alias = "rollback")]
    Revert,
    Sync,
    Manual,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Revert => "revert",
            Reason::Sync => "sync",
            Reason::Manual => "manual",
        }
    }
}

/// One trashed path (file, symlink, or directory): the index record of its
/// `<id>` blob (doc "Trash on-disk layout").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashEntry {
    /// The blob file name (a fresh 32-char lowercase hex UUID).
    pub id: String,
    /// Absolute path the file was at when trashed — the default restore
    /// target — as its exact bytes (doc "Tree names"). An entry written while
    /// it was text reads as that text.
    pub original_path: TreePath,
    /// Basename of `original_path`, as shown (an undecodable byte as `%XX`):
    /// for display only.
    pub original_name: String,
    /// When it was trashed (unix-ms) — drives `prune -d` and list ordering.
    pub trashed_at: i64,
    /// Size in bytes — drives `prune -s`. For a directory, the recursive total.
    pub size: u64,
    /// Whether the blob is a directory (the whole subtree was trashed).
    #[serde(default)]
    pub is_dir: bool,
    /// The operation that displaced it.
    pub reason: Reason,
    /// Op id that trashed it (revert), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    /// UUID of the metarecord it belonged to, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metarecord: Option<String>,
    /// The metarecord's `version` when it was trashed. Provenance, and what
    /// matches an entry written before the metarecords were captured — whose
    /// deletion the log recorded as the watcher's `file_deleted` — to the exact
    /// revert that undoes it (its `entity_version_before_log_context`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// The metarecords this trashing displaced, each with its original
    /// `mfr_path` TreeRef, so a restore re-links the whole subtree (the trashed
    /// directory and everything under it), not only the top metarecord. Empty
    /// for entries written before this field existed, or for an untracked blob
    /// (a revert/sync overwrite): the restore then falls back to the single
    /// `metarecord`. Populated by the clients via [`TrashDir::attach_subtree`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtree: Vec<TrashedNode>,
}

/// One metarecord captured by a trashing, with its original `mfr_path` TreeRef
/// and its content, so a restore can put the *whole* tree back exactly where it
/// was (doc "What restoring does").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrashedNode {
    /// Metarecord uuid (32-char lowercase hex).
    pub uuid: String,
    /// Parent metarecord uuid in the `mfr_path` forest; None for a forest root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The TreeRef name (the path component), as its exact bytes.
    pub name: TreeName,
    /// The metarecord's fields, as the daemon renders them and as they will be
    /// sent back to `POST …/metarecords/bulk`. `None` on an entry captured
    /// before the capture existed: nothing can be recreated from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Json>,
    /// Whether this node is the trashing's own — the target or one of its
    /// descendants — as opposed to an *ancestor* recorded for context. The
    /// capture reaches past the trashed subtree so a restore can rebuild the
    /// chain; those ancestors are not being trashed, and deleting or recreating
    /// them would take out the parent directories (doc "Trash on-disk layout").
    pub trashed: bool,
}

/// Orders a trashed subtree parent-before-child, so re-linking each node finds
/// its parent already back in the forest. The daemon's forest validation
/// rejects a TreeRef whose parent is not a live node, so a child written before
/// its parent (the parent still orphaned) would be refused and left orphaned —
/// which is exactly what happens when the capture query returns descendants in
/// an arbitrary order. Nodes whose parent lies outside the subtree (the top of
/// the trashed tree) come first. A node whose parent cannot be reached (a
/// corrupt manifest, or a cycle) is appended last rather than dropped.
pub fn relink_order(subtree: &[TrashedNode]) -> Vec<TrashedNode> {
    use std::collections::HashSet;
    let in_subtree: HashSet<&str> = subtree.iter().map(|n| n.uuid.as_str()).collect();
    let mut placed: HashSet<&str> = HashSet::new();
    let mut ordered: Vec<TrashedNode> = Vec::with_capacity(subtree.len());
    let mut remaining: Vec<&TrashedNode> = subtree.iter().collect();
    while !remaining.is_empty() {
        let before = remaining.len();
        let mut next: Vec<&TrashedNode> = Vec::new();
        for node in remaining {
            let parent_ready = match &node.parent {
                None => true,
                Some(p) => !in_subtree.contains(p.as_str()) || placed.contains(p.as_str()),
            };
            if parent_ready {
                placed.insert(node.uuid.as_str());
                ordered.push(node.clone());
            } else {
                next.push(node);
            }
        }
        if next.len() == before {
            // No progress (a missing parent or a cycle): emit the rest as-is.
            ordered.extend(next.into_iter().cloned());
            break;
        }
        remaining = next;
    }
    ordered
}

/// How `prune` selects entries to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneMode {
    /// Delete every entry.
    All,
    /// Delete entries with `trashed_at` strictly before this cutoff (unix-ms).
    OlderThan(i64),
    /// Delete oldest-first until the total size is at or under this budget.
    MaxSize(u64),
}

/// The trash index, a key-value store (LMDB) beside the blobs under the trash
/// dir. `index.sqlite`, the SQLite index it replaces, is not read: any file
/// or directory there but the index is swept by `prune --all`.
const INDEX_DIR: &str = "index";

/// The room the index reserves: address space, not disk.
const INDEX_MAP: usize = 1 << 30;

/// The trash index: `entries` holds each entry (its subtree included) as
/// JSON under its id; `by_time` orders them, `trashed_at · id`.
#[derive(Clone)]
struct Index {
    env: Env<WithoutTls>,
    entries: Database<'static, Bytes, Bytes>,
    by_time: Database<'static, Bytes, Bytes>,
}

/// The indexes this process has open, by path: LMDB allows one opening of a
/// store per process, and a GUI runs several trash commands at once.
static OPEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Index>>> =
    std::sync::LazyLock::new(Default::default);

fn index_err(action: &str, e: impl std::fmt::Display) -> TrashError {
    TrashError(format!("cannot {action}: {e}"))
}

/// The key ordering an entry by time: `trashed_at` (non-negative Unix ms)
/// big-endian, then its id.
fn time_key(e: &TrashEntry) -> Vec<u8> {
    let mut k = (e.trashed_at.max(0) as u64).to_be_bytes().to_vec();
    k.extend_from_slice(e.id.as_bytes());
    k
}

impl Index {
    fn get(
        &self,
        r: &heed::RoTxn<'_, WithoutTls>,
        id: &str,
    ) -> Result<Option<TrashEntry>, TrashError> {
        match self.entries.get(r, id.as_bytes()).map_err(|e| index_err("read the trash", e))? {
            None => Ok(None),
            Some(b) => {
                serde_json::from_slice(b).map(Some).map_err(|e| index_err("read the trash", e))
            }
        }
    }

    fn put(&self, w: &mut heed::RwTxn<'_>, e: &TrashEntry) -> Result<(), TrashError> {
        let json = serde_json::to_vec(e).map_err(|e| index_err("record the trash entry", e))?;
        self.entries
            .put(w, e.id.as_bytes(), &json)
            .map_err(|e| index_err("record the trash entry", e))?;
        self.by_time.put(w, &time_key(e), &[]).map_err(|e| index_err("record the trash entry", e))
    }

    /// Removes entry `id`; `false` when there was none.
    fn delete(&self, id: &str) -> Result<bool, TrashError> {
        let mut w = self.env.write_txn().map_err(|e| index_err("write the trash", e))?;
        let Some(entry) = self.get(&w, id)? else { return Ok(false) };
        self.entries
            .delete(&mut w, id.as_bytes())
            .map_err(|e| index_err("remove the trash entry", e))?;
        self.by_time
            .delete(&mut w, &time_key(&entry))
            .map_err(|e| index_err("remove the trash entry", e))?;
        w.commit().map_err(|e| index_err("remove the trash entry", e))?;
        Ok(true)
    }

    /// The entries in time order, while `keep` says so (it sees each one as
    /// it comes and stops the walk with `false`).
    fn walk(
        &self,
        keep: &mut dyn FnMut(&TrashEntry) -> bool,
    ) -> Result<Vec<TrashEntry>, TrashError> {
        let r = self.env.read_txn().map_err(|e| index_err("read the trash", e))?;
        let mut out = Vec::new();
        for k in self.by_time.iter(&r).map_err(|e| index_err("read the trash", e))? {
            let (k, _) = k.map_err(|e| index_err("read the trash", e))?;
            let id = String::from_utf8_lossy(&k[8..]).into_owned();
            let Some(e) = self.get(&r, &id)? else { continue };
            if !keep(&e) {
                break;
            }
            out.push(e);
        }
        Ok(out)
    }
}

/// Handle on a repository's `internal/trash/` directory: a small dedicated
/// index (`index/`, LMDB) recording the entries, with each trashed file's
/// bytes kept beside it as an on-disk blob `<id>`.
pub struct TrashDir {
    root: PathBuf,
}

impl TrashDir {
    /// `root` is the `internal/trash/` directory itself (created on demand).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn blob_path(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn index_path(&self) -> PathBuf {
        self.root.join(INDEX_DIR)
    }

    /// Opens the trash index, creating the directory and the index on demand.
    /// Used by every write.
    fn open(&self) -> Result<Index, TrashError> {
        let path = self.index_path();
        std::fs::create_dir_all(&path)
            .map_err(|e| TrashError(format!("cannot create the trash: {e}")))?;
        let key =
            crate::fsentry::canonical(&path).map_err(|e| index_err("open the trash index", e))?;
        let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(index) = open.get(&key) {
            return Ok(index.clone());
        }
        // SAFETY: the registry above makes this the store's one opening in the
        // process; the map is read-only (no WRITEMAP).
        #[allow(unsafe_code)]
        let env = unsafe {
            let mut options = EnvOpenOptions::new().read_txn_without_tls();
            options.map_size(INDEX_MAP).max_dbs(4);
            options.open(&key)
        }
        .map_err(|e| index_err("open the trash index", e))?;
        let w = env.write_txn().map_err(|e| index_err("open the trash index", e))?;
        let created = env.create_databases_and_commit(w, |dbo, w| -> heed::Result<_> {
            let entries = dbo.create_database::<Bytes, Bytes>(w, Some("entries"))?;
            let by_time = dbo.create_database::<Bytes, Bytes>(w, Some("by_time"))?;
            Ok(CommitOrAbort::<_, ()>::Commit((entries, by_time)))
        });
        let (entries, by_time) = created
            .map_err(|e| index_err("open the trash index", e))?
            .commit()
            .expect("the databases are committed");
        let index = Index { env, entries, by_time };
        open.insert(key, index.clone());
        Ok(index)
    }

    /// Opens the index only if it already exists, so reads on a never-created
    /// trash return empty/absent without materialising a stray index.
    fn open_existing(&self) -> Result<Option<Index>, TrashError> {
        // The trash's own index, created by this module in a directory it
        // owns: never a tracked path, never a symlink.
        // nosemgrep: mf-path-exists-follows-symlinks
        if !self.index_path().exists() {
            return Ok(None);
        }
        self.open().map(Some)
    }

    /// The entry `id` (with its subtree); used by callers that re-link the
    /// metarecords after a restore.
    pub fn entry(&self, id: &str) -> Result<TrashEntry, TrashError> {
        let missing = || TrashError(format!("no trash entry '{id}'"));
        let index = self.open_existing()?.ok_or_else(missing)?;
        let r = index.env.read_txn().map_err(|e| index_err("read the trash", e))?;
        index.get(&r, id)?.ok_or_else(missing)
    }

    /// Moves `path` (a file, symlink, or whole directory) into the trash and
    /// records it. The blob is moved before the row is written, so a row always
    /// implies its blob; a later index failure only ever leaks an (unindexed)
    /// blob, swept by `prune --all`.
    pub fn trash_path(
        &self,
        path: &Path,
        reason: Reason,
        revision: Option<i64>,
        metarecord: Option<String>,
        version: Option<u64>,
    ) -> Result<TrashEntry, TrashError> {
        // `symlink_metadata` does not follow symlinks — a symlink is trashed as
        // the link itself (rename moves the link, not its target), and its size
        // reflects the link. A directory is trashed whole (the blob is itself a
        // directory), its size the recursive total.
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| TrashError(format!("cannot stat {}: {e}", path.display())))?;
        let is_dir = meta.file_type().is_dir();
        let size = if is_dir {
            dir_size(path)
                .map_err(|e| TrashError(format!("cannot size {}: {e}", path.display())))?
        } else {
            meta.len()
        };
        let index = self.open()?; // creates the trash dir + index

        let id = uuid::Uuid::new_v4().as_simple().to_string();
        move_path(path, &self.blob_path(&id)).map_err(|e| {
            TrashError(format!("cannot move {} into the trash: {e}", path.display()))
        })?;

        let entry = TrashEntry {
            id: id.clone(),
            original_path: TreePath::from_path(path),
            original_name: path
                .file_name()
                .map(|n| TreePath::from_path(Path::new(n)).display().into_owned())
                .unwrap_or_default(),
            trashed_at: date::now_ms(),
            size,
            is_dir,
            reason,
            revision,
            metarecord,
            version,
            subtree: Vec::new(),
        };
        let mut w = index.env.write_txn().map_err(|e| index_err("write the trash", e))?;
        index.put(&mut w, &entry)?;
        w.commit().map_err(|e| index_err("record the trash entry", e))?;
        Ok(entry)
    }

    /// Records the trashed subtree (its metarecords and their original
    /// `mfr_path` TreeRefs) on an existing entry, so a restore can re-link the
    /// whole tree. Called by the clients right after [`Self::trash_path`]. An
    /// empty subtree is a no-op (the entry keeps its single `metarecord`).
    pub fn attach_subtree(&self, id: &str, subtree: Vec<TrashedNode>) -> Result<(), TrashError> {
        if subtree.is_empty() {
            return Ok(());
        }
        let index = self.open()?;
        let mut w = index.env.write_txn().map_err(|e| index_err("write the trash", e))?;
        let Some(mut entry) = index.get(&w, id)? else {
            return Err(TrashError(format!("no trash entry '{id}'")));
        };
        entry.subtree = subtree;
        index.put(&mut w, &entry)?;
        w.commit().map_err(|e| index_err("record the subtree", e))
    }

    /// All entries, oldest first.
    pub fn entries(&self) -> Result<Vec<TrashEntry>, TrashError> {
        let Some(index) = self.open_existing()? else {
            return Ok(Vec::new());
        };
        index.walk(&mut |_| true)
    }

    /// Moves the entry's blob back to its `original_path` and removes the entry.
    /// A free target is filled directly. An occupied target is refused —
    /// **except** a directory blob onto an existing directory, which is *merged*
    /// (the directory is a container, not data): entries the target lacks are
    /// moved in and shared subdirectories are merged recursively, but no
    /// existing leaf is ever overwritten (a collision refuses the whole restore
    /// before moving anything). Returns the restored path.
    pub fn restore(&self, id: &str) -> Result<PathBuf, TrashError> {
        let entry = self.entry(id)?;
        let target = entry.original_path.to_path_buf();
        let blob = self.blob_path(id);

        match plan_restore(&blob, &target)? {
            RestoreAction::Fresh => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        TrashError(format!("cannot create {}: {e}", parent.display()))
                    })?;
                }
                move_path(&blob, &target).map_err(|e| {
                    TrashError(format!("cannot restore to {}: {e}", target.display()))
                })?;
            }
            RestoreAction::Merge => {
                merge_move(&blob, &target).map_err(|e| {
                    TrashError(format!("cannot merge into {}: {e}", target.display()))
                })?;
                let _ = std::fs::remove_dir(&blob); // emptied by the merge
            }
        }
        // The blob is gone; drop the entry.
        self.open()?.delete(id)?;
        Ok(target)
    }

    /// Whether [`Self::restore`] can proceed to the entry's original path: `Ok`
    /// for a free target or a mergeable directory, `Err` for an occupied target
    /// that would be overwritten. Lets a client validate (and re-link the
    /// metarecords) before calling `restore`, without moving bytes.
    pub fn preflight_restore(&self, id: &str) -> Result<(), TrashError> {
        let entry = self.entry(id)?;
        let target = entry.original_path.to_path_buf();
        plan_restore(&self.blob_path(id), &target).map(|_| ())
    }

    /// Permanently deletes a single entry (its blob and index row). A missing
    /// blob is tolerated (already gone); a bad id is reported.
    pub fn remove(&self, id: &str) -> Result<(), TrashError> {
        let index =
            self.open_existing()?.ok_or_else(|| TrashError(format!("no trash entry '{id}'")))?;
        if !index.delete(id)? {
            return Err(TrashError(format!("no trash entry '{id}'")));
        }
        remove_path(&self.blob_path(id));
        Ok(())
    }

    /// Deletes the entries selected by `mode` (oldest-first for `MaxSize`).
    /// With `dry_run`, nothing is deleted; the selection is still returned (with
    /// the entries as recorded). The index is walked in time order: `prune -d`
    /// stops at the first entry young enough; `prune -s` sums the sizes first.
    pub fn prune(&self, mode: PruneMode, dry_run: bool) -> Result<Vec<TrashEntry>, TrashError> {
        let Some(index) = self.open_existing()? else {
            // No index yet: nothing to prune, but `--all` still sweeps blobs.
            if !dry_run && mode == PruneMode::All {
                self.sweep_orphan_blobs();
            }
            return Ok(Vec::new());
        };
        let selected: Vec<TrashEntry> = match mode {
            PruneMode::All => index.walk(&mut |_| true)?,
            PruneMode::OlderThan(cutoff) => index.walk(&mut |e| e.trashed_at < cutoff)?,
            PruneMode::MaxSize(budget) => {
                let mut total: u64 = index.walk(&mut |_| true)?.iter().map(|e| e.size).sum();
                index.walk(&mut |e| {
                    if total <= budget {
                        return false;
                    }
                    total = total.saturating_sub(e.size);
                    true
                })?
            }
        };
        if !dry_run {
            for e in &selected {
                // Best-effort on the blob (a missing one is already "removed");
                // it may be a file or a whole directory.
                remove_path(&self.blob_path(&e.id));
                index.delete(&e.id)?;
            }
            // `--all` also sweeps orphan blobs — indexless files/dirs a failed
            // record (or a half-removed entry) would leave, which `entries`
            // never lists.
            if mode == PruneMode::All {
                self.sweep_orphan_blobs();
            }
        }
        Ok(selected)
    }

    /// Removes everything under the trash dir except the index: with every
    /// entry gone, the rest are orphan blobs (and a leftover `index.sqlite`).
    fn sweep_orphan_blobs(&self) {
        if let Ok(dir) = std::fs::read_dir(&self.root) {
            for entry in dir.flatten() {
                if entry.file_name() == INDEX_DIR {
                    continue;
                }
                remove_path(&entry.path());
            }
        }
    }
}

/// How [`TrashDir::restore`] should place a blob at its target.
enum RestoreAction {
    /// The target is free: move the blob straight in.
    Fresh,
    /// A directory blob onto an existing directory: merge the contents.
    Merge,
}

/// Decides whether restoring `blob` to `target` is a fresh move, a directory
/// merge, or refused. `symlink_metadata` (not `exists`) so a directory or a
/// broken symlink at the target counts as an occupant. A merge is allowed only
/// when both sides are directories and no leaf would be overwritten (checked
/// up-front, so a conflict refuses before a single byte moves).
fn plan_restore(blob: &Path, target: &Path) -> Result<RestoreAction, TrashError> {
    let Ok(target_meta) = std::fs::symlink_metadata(target) else {
        return Ok(RestoreAction::Fresh); // free target
    };
    let blob_is_dir = std::fs::symlink_metadata(blob).map(|m| m.is_dir()).unwrap_or(false);
    if blob_is_dir && target_meta.is_dir() {
        detect_merge_conflict(blob, target)?;
        return Ok(RestoreAction::Merge);
    }
    Err(TrashError(format!(
        "{} already exists; restore is refused (move it aside first)",
        target.display()
    )))
}

/// Errors if merging directory `src` into directory `dst` would overwrite any
/// existing entry: a leaf (file, symlink, …) on either side that collides with
/// an existing entry is a conflict; two directories at the same path are not —
/// they merge, so the check recurses into them.
fn detect_merge_conflict(src: &Path, dst: &Path) -> Result<(), TrashError> {
    let entries = std::fs::read_dir(src)
        .map_err(|e| TrashError(format!("cannot read {}: {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| TrashError(format!("cannot read {}: {e}", src.display())))?;
        let child = dst.join(entry.file_name());
        let Ok(dst_meta) = std::fs::symlink_metadata(&child) else {
            continue; // dst lacks it — the merge just moves it in
        };
        let src_is_dir = entry
            .file_type()
            .map_err(|e| TrashError(format!("cannot stat {}: {e}", entry.path().display())))?
            .is_dir();
        if src_is_dir && dst_meta.is_dir() {
            detect_merge_conflict(&entry.path(), &child)?;
        } else {
            return Err(TrashError(format!(
                "{} already exists; restore is refused (would overwrite)",
                child.display()
            )));
        }
    }
    Ok(())
}

/// Moves each entry of `src` into `dst`, filling the gaps and merging shared
/// subdirectories recursively. Assumes [`detect_merge_conflict`] already
/// cleared it, so no existing leaf is overwritten. Emptied subdirectories of
/// `src` are removed as it goes.
fn merge_move(src: &Path, dst: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() && std::fs::symlink_metadata(&to).is_ok() {
            // Shared subdirectory (both exist, verified dirs): merge into it.
            merge_move(&from, &to)?;
            let _ = std::fs::remove_dir(&from); // now emptied
        } else {
            // dst lacks it: move the whole file/symlink/subtree over.
            move_path(&from, &to)?;
        }
    }
    Ok(())
}

/// Moves `from` (a file, symlink, or directory) to `to`, falling back to
/// copy-then-delete across filesystems (an external `.metafolder` may sit on a
/// different mount than the file). Also the file-manager panel's move/rename
/// primitive (doc "file-manager panel").
pub fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        // EXDEV (18 on Linux): source and destination are on different mounts,
        // so rename cannot work — copy the bytes over and delete the source.
        Err(e) if e.raw_os_error() == Some(18) => copy_across(from, to),
        Err(e) => Err(e),
    }
}

/// Copies `from` (a file, a symlink, or a whole directory tree) to `to`, leaving
/// the source in place — the file-manager panel's copy primitive
/// (doc "file-manager panel"). Modification times are carried over
/// best-effort, like the trash's cross-device fallback. `to` must not already
/// exist (the caller de-duplicates the destination name).
pub fn copy_path(from: &Path, to: &Path) -> io::Result<()> {
    copy_entry(from, to)
}

/// Copies one entry by what it *is* rather than by what it resolves to: a
/// directory recursively, a symlink as a symlink, anything else as bytes.
///
/// Dispatching on `symlink_metadata` is the whole point. Following the link
/// instead turned a copied link into a full duplicate of its target, and a link
/// *to a directory* failed outright — it is not a directory, so the file branch
/// took it and `fs::copy` refused the directory it landed on.
fn copy_entry(from: &Path, to: &Path) -> io::Result<()> {
    let ft = std::fs::symlink_metadata(from)?.file_type();
    if ft.is_dir() {
        copy_tree(from, to)
    } else if ft.is_symlink() {
        copy_symlink(from, to)
    } else {
        copy_file(from, to)
    }
}

/// Recreates `from` at `to` as a link to the same target (unix). Elsewhere there
/// is no portable link to recreate, so the bytes are copied.
fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(from, to).map(|_| ())
    }
}

/// Copies a regular file, carrying its modification time over best-effort.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    let mtime = std::fs::symlink_metadata(from).and_then(|m| m.modified());
    std::fs::copy(from, to)?;
    if let Ok(t) = mtime {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(to) {
            let _ = f.set_modified(t);
        }
    }
    Ok(())
}

/// Recursively copies the directory `from` to `to` (the cross-device fallback
/// for a directory blob). Each entry goes through [`copy_entry`], so a link
/// inside the tree is recreated as a link and a regular file keeps its
/// modification time.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        copy_entry(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Recursive byte size of a directory tree (regular files only; symlinks and
/// special files count as zero). Best-effort: unreadable entries are skipped.
fn dir_size(path: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            total += dir_size(&entry.path()).unwrap_or(0);
        } else if ft.is_file() {
            total += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok(total)
}

/// Best-effort removal of a blob that may be a file or a whole directory.
fn remove_path(path: &Path) {
    if std::fs::symlink_metadata(path).map(|m| m.file_type().is_dir()).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// Copy-then-delete, the cross-device fallback for [`move_path`]: it moves what
/// the rename would have, so each entry goes through [`copy_entry`] — a
/// directory whole, a symlink as the link (a link to a directory, or a broken
/// one, used to fail here, `fs::copy` following it), and a regular file with its
/// modification time, which `fs::copy` alone would re-stamp.
fn copy_across(from: &Path, to: &Path) -> io::Result<()> {
    copy_entry(from, to)?;
    if crate::fsentry::is_real_dir(from) {
        std::fs::remove_dir_all(from)
    } else {
        std::fs::remove_file(from)
    }
}

// ── Daemon-side re-link orchestration ────────────────────────────────────────
//
// The filesystem layer above is pure, but trashing/restoring a *tracked* path
// also talks to the daemon: capture the metarecords to re-link at trash time,
// then re-link them at restore time. That client glue used to be duplicated in
// the CLI and the GUI; it lives here instead — one implementation, one place for
// its edge cases — driving the daemon over `core::daemon_client`, like
// `core::sync` and `core::ignore` do.

/// Reads a metarecord JSON (`{uuid, fields}`) into a [`TrashedNode`] — its uuid
/// plus its first `mfr_path` TreeRef — or None when it has no present tree_ref.
fn subtree_node(record: &Json, trashed: bool) -> Option<TrashedNode> {
    let uuid = record["uuid"].as_str()?;
    let mfr = record["fields"].as_array()?.iter().find(|f| f["name"] == "mfr_path")?;
    let value = &mfr["value"];
    if value["type"].as_str()? != "tree_ref" {
        return None;
    }
    Some(TrashedNode {
        uuid: uuid.to_string(),
        parent: value["value"]["parent"].as_str().map(str::to_owned),
        name: serde_json::from_value(value["value"]["name"].clone()).ok()?,
        fields: Some(record["fields"].clone()),
        trashed,
    })
}

/// Whether a metarecord body carries a present `mfr_path` (a tree_ref, not
/// `Nothing` and not absent).
fn has_present_mfr_path(record: &Json) -> bool {
    record["fields"].as_array().is_some_and(|fields| {
        fields
            .iter()
            .any(|f| f["name"] == "mfr_path" && f["value"]["type"].as_str() != Some("nothing"))
    })
}

/// Walks the `mfr_path` parent chain from `parent` upward, capturing each
/// ancestor directory metarecord's TreeRef; stops at (and excludes) the forest
/// root (the node whose parent is `None`). Bounded by the forest depth limit.
fn capture_ancestors(
    client: &dyn DaemonClient,
    repo: &str,
    mut parent: Option<String>,
) -> Result<Vec<TrashedNode>, DaemonError> {
    let mut nodes = Vec::new();
    for _ in 0..1000 {
        let Some(uuid) = parent else { break };
        let rec = client.get(&format!("/repos/{repo}/metarecords/{uuid}"))?;
        // An ancestor is captured for context, never trashed: the parent
        // directories stay where they are.
        let Some(node) = subtree_node(&rec, false) else { break };
        if node.parent.is_none() {
            break; // the forest root is always live
        }
        parent = node.parent.clone();
        nodes.push(node);
    }
    Ok(nodes)
}

/// Captures the metarecords a trash entry has to remember: the target `top` (a
/// metarecord JSON `{uuid, fields}`) and its
/// descendants — which the trashing deletes and a restore recreates — plus its
/// ancestor directories, which it does *not*. Empty when `top` carries no
/// present `mfr_path`.
///
/// The ancestors are recorded so a restore can rebuild the chain if they were
/// orphaned in the meantime; they are marked `trashed = false` so that nothing
/// downstream deletes or recreates the parent directories
/// (doc "Trash on-disk layout").
pub fn capture_nodes(
    client: &dyn DaemonClient,
    repo: &str,
    top: &Json,
) -> Result<Vec<TrashedNode>, DaemonError> {
    let mut nodes = Vec::new();
    let Some(top_node) = subtree_node(top, true) else { return Ok(nodes) };
    nodes.push(top_node.clone());
    // Ancestors, so restoring this item re-links its parent directories if they
    // were trashed too; live ancestors are skipped at re-link time.
    nodes.extend(capture_ancestors(client, repo, top_node.parent.clone())?);
    // Descendants: a transitive follow of the target itself, by uuid — the
    // text of its path would also reach a sibling shown the same (doc "Tree
    // names").
    let target = json!({"type": "uuid_in", "uuids": [top_node.uuid]});
    let query = json!({"type": "follows_transitive", "field": "mfr_path", "target": target});
    let mut cursor: Option<String> = None;
    loop {
        // `"*"`: the whole metarecord, because the capture has to carry back
        // everything a restore will recreate, not just the tree position.
        let mut body = json!({"query": query, "select": "*", "limit": 500});
        if let Some(c) = &cursor {
            body["cursor"] = json!(c);
        }
        let page = client.post(&format!("/repos/{repo}/query"), &body)?;
        for obj in page["results"].as_array().into_iter().flatten() {
            if let Some(node) = subtree_node(obj, true) {
                nodes.push(node);
            }
        }
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    Ok(nodes)
}

/// The uuid of the metarecord whose `mfr_path` sits at `rel` — a repository
/// path in the `mfr_path` convention (`/a/b`) — at exactly its bytes, never a
/// reading of its text (doc "Tree names"). `None` when nothing is there, and
/// for the root (`""`), which no path names.
pub fn metarecord_at_path(
    client: &dyn DaemonClient,
    repo: &str,
    rel: &TreePath,
) -> Result<Option<String>, DaemonError> {
    if rel.is_empty() {
        return Ok(None);
    }
    let body = json!({"field": "mfr_path", "path": rel, "form": "verbatim"});
    let resp = client.post(&format!("/repos/{repo}/tree/resolve-path"), &body)?;
    Ok(resp["uuid"].as_str().map(str::to_owned))
}

/// Whether a re-link error is a benign "this link cannot be made right now" case
/// to skip (leaving the node orphaned for the watcher to re-track). During a
/// faithful re-link (writing back a previously-valid TreeRef with `force`) the
/// only 400 the daemon returns is a forest rejection — the position is already
/// held by another metarecord, or the recorded parent is no longer a live node.
/// So classify by status: a 400 is benign, anything else (5xx, transport) is a
/// genuine failure to surface — no coupling to the daemon's error wording.
fn is_benign_relink_error(err: &DaemonError) -> bool {
    err.status == Some(400)
}

/// The JSON `mfr_path` field value for a TreeRef `{parent, name}`.
fn tree_ref_value(parent: Option<Uuid>, name: &TreeName) -> Json {
    serde_json::to_value(crate::metarecord::Value::TreeRef { parent, name: name.clone() })
        .expect("tree_ref serialization")
}

/// Re-links every metarecord of a trashed subtree to its recorded TreeRef,
/// parent-before-child ([`relink_order`]). Skips a node that is gone, still
/// linked, or whose link can't be made (a benign forest rejection); surfaces
/// anything else.
fn relink_subtree(
    client: &dyn DaemonClient,
    repo: &str,
    subtree: &[TrashedNode],
) -> Result<(), DaemonError> {
    for node in relink_order(subtree) {
        let base = format!("/repos/{repo}/metarecords/{}", node.uuid);
        // A gone metarecord (deleted while trashed) is skipped — the watcher
        // makes a fresh one. Re-link only an orphaned metarecord.
        let Ok(rec) = client.get(&base) else { continue };
        if has_present_mfr_path(&rec) {
            continue;
        }
        let parent = match &node.parent {
            Some(p) => Some(
                Uuid::parse_str(p)
                    .map_err(|_| DaemonError::local("invalid subtree parent uuid"))?,
            ),
            None => None,
        };
        let body = json!({"value": tree_ref_value(parent, &node.name), "force": true});
        if let Err(e) = client.put(&format!("{base}/fields/mfr_path"), &body) {
            if !is_benign_relink_error(&e) {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Fallback re-link for a pre-subtree entry: re-link the single `metarecord`
/// (if still orphaned) to the restored repository path `rel` (`/a/b`), resolving its
/// parent like reconcile does. A benign forest rejection is skipped.
fn relink_after_restore(
    client: &dyn DaemonClient,
    repo: &str,
    metarecord: &str,
    rel: &TreePath,
) -> Result<(), DaemonError> {
    let Ok(rec) = client.get(&format!("/repos/{repo}/metarecords/{metarecord}")) else {
        return Ok(()); // gone: the watcher re-tracks
    };
    if has_present_mfr_path(&rec) {
        return Ok(());
    }
    let Some((Some(parent_path), name)) = rel.split_last() else { return Ok(()) };
    let parent = if parent_path.is_empty() {
        // A top-level restore re-links under the filesystem root, not under
        // the root sentinel.
        Some(crate::daemon_client::repo_root_metarecord(client, repo)?)
    } else {
        match metarecord_at_path(client, repo, &parent_path)? {
            Some(hex) => Some(
                Uuid::parse_str(&hex)
                    .map_err(|_| DaemonError::local("daemon returned an invalid parent uuid"))?,
            ),
            None => return Ok(()), // parent untracked — leave it unlinked
        }
    };
    let body = json!({"value": tree_ref_value(parent, &name), "force": true});
    match client.put(&format!("/repos/{repo}/metarecords/{metarecord}/fields/mfr_path"), &body) {
        Ok(_) => Ok(()),
        Err(e) if is_benign_relink_error(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Deletes the metarecords a trashing takes with it, in one write the daemon
/// stamps `origin = 'trash'` (doc "POST /repos/:repo/metarecords/trash").
///
/// Only the nodes marked `trashed` — never the captured ancestors, which are the
/// parent directories and stay. `force` trashes anyway when something outside
/// the set still references one of them; without it the daemon refuses and names
/// the referrers.
///
/// Called *before* the bytes are moved: when the file then disappears the
/// watcher looks its path up in the forest, finds nothing, and has nothing to
/// orphan (doc "What trashing does").
pub fn delete_trashed(
    client: &dyn DaemonClient,
    repo: &str,
    subtree: &[TrashedNode],
    force: bool,
) -> Result<usize, DaemonError> {
    let uuids: Vec<&str> = subtree.iter().filter(|n| n.trashed).map(|n| n.uuid.as_str()).collect();
    if uuids.is_empty() {
        return Ok(0);
    }
    let body = json!({"uuids": uuids, "force": force});
    let resp = client.post(&format!("/repos/{repo}/metarecords/trash"), &body)?;
    Ok(resp["deleted"].as_u64().unwrap_or(0) as usize)
}

/// How many metarecords one bulk create may carry (the daemon's own cap).
const BULK_CREATE_CHUNK: usize = 1000;

/// Recreates every captured metarecord the repository no longer holds, at its
/// original UUID and with its captured fields (doc "What restoring does").
///
/// *Every* captured node, ancestors included — `trashed` governs what a trashing
/// deletes, not what a restore puts back. An ancestor is normally still there
/// and `skip_existing` passes over it; but when the parent directory was trashed
/// in its own right afterwards, recreating it is exactly what lets this restore
/// rebuild the chain its file hangs from.
///
/// Parent before child, since the forest refuses a `TreeRef` whose parent has no
/// row yet — `relink_order` already computes that order. `skip_existing` because
/// a node may have come back on its own (a redo, a partial restore retried);
/// `force` because `mfr_path` is reserved.
///
/// Recreating carries no version: a version is a hash of the metarecord's
/// content, so a metarecord recreated at its UUID with its fields *is* at the
/// version it had (doc "Metarecord version").
///
/// An entry captured before the fields were recorded has nothing to recreate and
/// sends nothing; the restore falls back to re-linking alone.
pub fn recreate_subtree(
    client: &dyn DaemonClient,
    repo: &str,
    subtree: &[TrashedNode],
) -> Result<usize, DaemonError> {
    let records: Vec<Json> = relink_order(subtree)
        .iter()
        .filter_map(|n| n.fields.as_ref().map(|f| json!({"uuid": n.uuid, "fields": f})))
        .collect();
    let bulk = |records: &[Json]| {
        let body = json!({"metarecords": records, "force": true, "skip_existing": true});
        client
            .post(&format!("/repos/{repo}/metarecords/bulk"), &body)
            .map(|resp| resp["created"].as_u64().unwrap_or(0) as usize)
    };
    let mut created = 0usize;
    for chunk in records.chunks(BULK_CREATE_CHUNK) {
        match bulk(chunk) {
            Ok(n) => created += n,
            // A forest rejection: the recorded parent is no longer a live node
            // (its directory's metarecord was deleted meanwhile), or the
            // position is taken. The same classification the re-link pass uses
            // — and the same conclusion: the bytes come back regardless, and a
            // restore is never blocked by metadata it could not put back.
            //
            // But the daemon refuses the *batch* for one node (a bulk create is
            // all-or-nothing), so the chunk is sent again one node at a time and
            // only the refused ones are skipped. Parent first still holds: a
            // child whose parent was refused is refused in turn, and skipped.
            // The rare path, so its one write per node is acceptable.
            Err(e) if is_benign_relink_error(&e) => {
                for record in chunk {
                    match bulk(std::slice::from_ref(record)) {
                        Ok(n) => created += n,
                        Err(e) if is_benign_relink_error(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(created)
}

/// Puts a restored entry's metarecords back: recreates the captured subtree and
/// re-links what survived when it was captured, else the single-`metarecord`
/// fallback resolved from the restored repository path `rel` (`/a/b`). Called *before*
/// the blob is moved into place, so the metarecords already claim their paths
/// and the watcher sees a plain refresh (doc "What restoring does").
pub fn restore_relink(
    client: &dyn DaemonClient,
    repo: &str,
    entry: &TrashEntry,
    rel: &TreePath,
) -> Result<(), DaemonError> {
    if !entry.subtree.is_empty() {
        // Metadata first, bytes second: recreate what the trashing deleted, then
        // re-link whatever survived it (an ancestor, or a node the user put
        // back). A recreated node already carries its `mfr_path`, so the re-link
        // pass sees it as linked and leaves it alone.
        recreate_subtree(client, repo, &entry.subtree)?;
        relink_subtree(client, repo, &entry.subtree)
    } else if let Some(metarecord) = &entry.metarecord {
        relink_after_restore(client, repo, metarecord, rel)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metarecord::{TreeName, TreePath};
    use std::fs;

    /// An entry written while the log was a tree says why with `rollback`:
    /// it reads back as the revert that replaced it (doc "The operation log").
    #[test]
    fn an_entry_trashed_by_a_rollback_reads_back_as_a_revert() {
        let reason: Reason = serde_json::from_str("\"rollback\"").unwrap();
        assert_eq!(reason, Reason::Revert);
        assert_eq!(serde_json::to_string(&Reason::Revert).unwrap(), "\"revert\"");
    }

    /// A `DaemonClient` returning canned responses by the first matching
    /// `"METHOD /path"` substring rule.
    struct Mock {
        rules: Vec<(&'static str, Result<Json, DaemonError>)>,
    }
    impl DaemonClient for Mock {
        fn request(
            &self,
            method: &str,
            path: &str,
            _body: Option<&Json>,
        ) -> Result<Json, DaemonError> {
            let key = format!("{method} {path}");
            for (m, r) in &self.rules {
                if key.contains(m) {
                    return r.clone();
                }
            }
            Ok(json!({"results": [], "fields": []}))
        }
    }

    fn entry_with_subtree(subtree: Vec<TrashedNode>) -> TrashEntry {
        TrashEntry {
            id: "1".into(),
            original_path: "/x".into(),
            original_name: "x".into(),
            trashed_at: 0,
            size: 0,
            is_dir: false,
            reason: Reason::Manual,
            revision: None,
            metarecord: None,
            version: None,
            subtree,
        }
    }

    #[test]
    fn restore_relink_skips_benign_forest_rejections_but_surfaces_others() {
        let node = TrashedNode {
            uuid: "0a".into(),
            parent: None,
            name: "f".into(),
            fields: None,
            trashed: true,
        };
        let entry = entry_with_subtree(vec![node]);
        let orphan = json!({"uuid": "0a", "fields": []}); // no present mfr_path
        let put = |msg: &'static str, status| Mock {
            rules: vec![
                ("GET ", Ok(orphan.clone())),
                ("PUT ", Err(DaemonError { status: Some(status), message: msg.into() })),
            ],
        };
        // Both benign forest rejections are skipped (Ok).
        assert!(restore_relink(
            &put("tree position already occupied for field 'mfr_path'", 400),
            "r",
            &entry,
            &TreePath::from("/f")
        )
        .is_ok());
        assert!(restore_relink(
            &put("invalid TreeRef parent x: no such metarecord", 400),
            "r",
            &entry,
            &TreePath::from("/f")
        )
        .is_ok());
        // A genuine error is surfaced.
        assert!(restore_relink(
            &put("database is locked", 500),
            "r",
            &entry,
            &TreePath::from("/f")
        )
        .is_err());
    }

    #[test]
    fn capture_nodes_gathers_the_target_and_its_descendants() {
        let top = json!({"uuid": "top", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": null, "name": "A"}}}]});
        let child = json!({"uuid": "c", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": "top", "name": "b"}}}]});
        let mock = Mock {
            rules: vec![(
                "POST /repos/r/query",
                Ok(json!({"results": [child], "next_cursor": null})),
            )],
        };
        let uuids: Vec<String> =
            capture_nodes(&mock, "r", &top).unwrap().into_iter().map(|n| n.uuid).collect();
        assert!(uuids.contains(&"top".to_string()) && uuids.contains(&"c".to_string()));
    }

    /// A `DaemonClient` that records every request it is given, so a test can
    /// assert what was actually sent.
    struct Recorder {
        seen: std::cell::RefCell<Vec<(String, String, Option<Json>)>>,
    }
    impl DaemonClient for Recorder {
        fn request(
            &self,
            method: &str,
            path: &str,
            body: Option<&Json>,
        ) -> Result<Json, DaemonError> {
            self.seen.borrow_mut().push((method.to_string(), path.to_string(), body.cloned()));
            Ok(json!({"created": 0, "skipped": 0, "uuids": []}))
        }
    }

    fn node_with(
        uuid: &str,
        parent: Option<&str>,
        trashed: bool,
        fields: Option<Json>,
    ) -> TrashedNode {
        TrashedNode {
            uuid: uuid.into(),
            parent: parent.map(str::to_owned),
            name: uuid.into(),
            fields,
            trashed,
        }
    }

    /// A name no text can represent is captured like any other, with its
    /// exact bytes — it used to be dropped, so the trashing left its
    /// metarecord behind for the watcher to orphan.
    #[test]
    fn a_node_whose_name_is_not_text_is_captured_with_its_bytes() {
        let top = json!({"uuid": "top", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": null,
                "name": {"text": "caf%E9", "bytes": "636166e9"}}}}]});
        let mock = Mock { rules: vec![] };
        let nodes = capture_nodes(&mock, "r", &top).unwrap();
        let node = nodes.iter().find(|n| n.uuid == "top").expect("captured");
        assert_eq!(node.name.as_bytes(), b"caf\xe9");
    }

    /// The descendants are found by the target's uuid: a query on the text of
    /// its path would also take those of a sibling really named `caf%E9`.
    #[test]
    fn descendants_are_captured_by_the_target_uuid_not_its_path_text() {
        let top = json!({"uuid": "0a", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": null, "name": "A"}}}]});
        let recorder = Recorder { seen: Default::default() };
        capture_nodes(&recorder, "r", &top).unwrap();
        let seen = recorder.seen.borrow();
        let (_, _, body) = seen.iter().find(|(_, p, _)| p == "/repos/r/query").expect("a query");
        assert_eq!(
            body.as_ref().unwrap()["query"]["target"],
            json!({"type": "uuid_in", "uuids": ["0a"]})
        );
    }

    /// The metarecord at a path is looked up at exactly its bytes.
    #[test]
    fn the_metarecord_at_a_path_is_resolved_by_its_exact_bytes() {
        let recorder = Recorder { seen: Default::default() };
        let path = TreePath::from_bytes(b"/d/caf\xe9.txt".to_vec());
        metarecord_at_path(&recorder, "r", &path).unwrap();
        let seen = recorder.seen.borrow();
        let (method, route, body) = &seen[0];
        assert_eq!((method.as_str(), route.as_str()), ("POST", "/repos/r/tree/resolve-path"));
        let body = body.as_ref().unwrap();
        assert_eq!(body["path"], serde_json::to_value(&path).unwrap());
        assert_eq!(body["form"], "verbatim");
    }

    /// The repository root has no metarecord at a path: none is asked for.
    #[test]
    fn the_root_has_no_metarecord_at_a_path() {
        let recorder = Recorder { seen: Default::default() };
        assert_eq!(metarecord_at_path(&recorder, "r", &TreePath::from("")).unwrap(), None);
        assert!(recorder.seen.borrow().is_empty());
    }

    /// An entry written while paths and names were text still reads, as the
    /// same text.
    #[test]
    fn an_entry_recorded_with_text_paths_still_reads() {
        let old = r#"{"id":"1","original_path":"/r/a.txt","original_name":"a.txt",
            "trashed_at":0,"size":0,"reason":"manual",
            "subtree":[{"uuid":"0a","name":"a.txt","trashed":true}]}"#;
        let entry: TrashEntry = serde_json::from_str(old).unwrap();
        assert_eq!(entry.original_path, "/r/a.txt");
        assert_eq!(entry.subtree[0].name, TreeName::from("a.txt"));
    }

    /// A file whose name is not text is trashed and restored at its exact
    /// bytes, leaving a file really named like its escape alone.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_name_is_not_text_is_restored_at_its_exact_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let raw = base.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
        let literal = base.join("caf%E9.txt");
        fs::write(&raw, b"raw").unwrap();

        let entry = trash.trash_path(&raw, Reason::Manual, None, None, None).unwrap();
        assert_eq!(entry.original_name, "caf%E9.txt", "the name is shown escaped");
        let loaded = trash.entry(&entry.id).unwrap();
        assert_eq!(loaded.original_path.to_path_buf(), raw);

        fs::write(&literal, b"literal").unwrap();
        assert_eq!(trash.restore(&entry.id).unwrap(), raw);
        assert_eq!(fs::read(&raw).unwrap(), b"raw");
        assert_eq!(fs::read(&literal).unwrap(), b"literal");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn capture_nodes_records_the_fields_and_marks_only_what_is_trashed() {
        // The capture reaches past the trashed subtree: it walks *up* to record
        // the ancestors so a restore can rebuild the chain. Those are not being
        // trashed — deleting them would take out the parent directories.
        let top = json!({"uuid": "top", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": "anc", "name": "A"}}},
            {"name": "tag", "value": {"type": "string", "value": "jazz"}}]});
        let child = json!({"uuid": "c", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": "top", "name": "b"}}}]});
        // Not the forest root — that one is always live and deliberately never
        // captured; the walk stops at it.
        let ancestor = json!({"uuid": "anc", "fields": [
            {"name": "mfr_path", "value": {"type": "tree_ref", "value": {"parent": "root", "name": "dir"}}}]});
        let mock = Mock {
            rules: vec![
                ("GET /repos/r/metarecords/anc", Ok(ancestor)),
                ("POST /repos/r/query", Ok(json!({"results": [child], "next_cursor": null}))),
            ],
        };
        let nodes = capture_nodes(&mock, "r", &top).unwrap();
        let by = |u: &str| nodes.iter().find(|n| n.uuid == u).expect("captured").clone();

        assert!(by("top").trashed, "the target goes");
        assert!(by("c").trashed, "and so does its descendant");
        assert!(!by("anc").trashed, "but the ancestor stays");

        assert!(by("top").fields.is_some(), "the target's fields are captured");
        let fields = by("top").fields.unwrap();
        assert!(
            fields.as_array().unwrap().iter().any(|f| f["name"] == "tag"),
            "every field, not just mfr_path: {fields}"
        );
    }

    /// A daemon whose bulk create is all-or-nothing, like the real one: a batch
    /// holding `taken` (a position someone else holds now) is refused whole.
    struct AllOrNothing {
        calls: std::cell::RefCell<Vec<Vec<String>>>,
    }
    impl DaemonClient for AllOrNothing {
        fn request(
            &self,
            _method: &str,
            _path: &str,
            body: Option<&Json>,
        ) -> Result<Json, DaemonError> {
            let uuids: Vec<String> = body.unwrap()["metarecords"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["uuid"].as_str().unwrap().to_string())
                .collect();
            self.calls.borrow_mut().push(uuids.clone());
            if uuids.iter().any(|u| u == "taken") {
                return Err(DaemonError {
                    status: Some(400),
                    message: "tree position already occupied".into(),
                });
            }
            Ok(json!({"created": uuids.len()}))
        }
    }

    #[test]
    fn recreate_subtree_skips_only_the_node_the_forest_refuses() {
        // The daemon refuses the whole batch for one node; the restore must not
        // lose the metadata of every other node with it (doc "What restoring does":
        // a refused recreation is skipped, not fatal — that one, not its batch).
        let fields = Some(json!([]));
        let subtree = vec![
            node_with("a", None, true, fields.clone()),
            node_with("taken", None, true, fields.clone()),
            node_with("b", None, true, fields.clone()),
        ];
        let daemon = AllOrNothing { calls: Default::default() };
        let created = recreate_subtree(&daemon, "r", &subtree).unwrap();
        assert_eq!(created, 2, "a and b come back, only `taken` is skipped");
        let calls = daemon.calls.borrow();
        assert_eq!(calls[0].len(), 3, "one batch first");
        assert!(calls.len() > 1, "then the refused batch again, node by node");
    }

    #[test]
    fn recreate_subtree_sends_every_captured_node_parent_first() {
        // Ancestors included: `trashed` says what a trashing *deletes*, not what
        // a restore puts back. An ancestor is usually still there and
        // `skip_existing` passes over it — but if its own directory was trashed
        // since, recreating it is what rebuilds the chain.
        let subtree = vec![
            node_with("child", Some("top"), true, Some(json!([{"name": "tag"}]))),
            node_with("top", Some("anc"), true, Some(json!([{"name": "tag"}]))),
            node_with("anc", None, false, Some(json!([]))),
        ];
        let rec = Recorder { seen: std::cell::RefCell::new(Vec::new()) };
        recreate_subtree(&rec, "r", &subtree).unwrap();

        let seen = rec.seen.borrow();
        assert_eq!(seen.len(), 1, "one bulk call");
        let (method, path, body) = &seen[0];
        assert_eq!(method, "POST");
        assert_eq!(path, "/repos/r/metarecords/bulk");
        let body = body.as_ref().unwrap();
        assert_eq!(body["force"], json!(true), "mfr_path is reserved");
        assert_eq!(body["skip_existing"], json!(true), "a node may have come back already");
        let sent: Vec<&str> = body["metarecords"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["uuid"].as_str().unwrap())
            .collect();
        assert_eq!(sent, ["anc", "top", "child"], "every node, each after its parent");
    }

    #[test]
    fn recreate_subtree_sends_nothing_for_an_entry_captured_before_fields_existed() {
        // An old entry has no captured fields: there is nothing to recreate, and
        // it must fall back to re-linking alone rather than send empty records.
        let subtree = vec![node_with("top", None, true, None)];
        let rec = Recorder { seen: std::cell::RefCell::new(Vec::new()) };
        recreate_subtree(&rec, "r", &subtree).unwrap();
        assert!(rec.seen.borrow().is_empty(), "no call at all");
    }

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-trash-test-{}", uuid::Uuid::new_v4().as_simple()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Rewrites an entry's `trashed_at` in place (test control over age).
    fn set_age(dir: &TrashDir, id: &str, at: i64) {
        let index = dir.open().unwrap();
        let mut entry = dir.entry(id).unwrap();
        index.delete(id).unwrap();
        entry.trashed_at = at;
        let mut w = index.env.write_txn().unwrap();
        index.put(&mut w, &entry).unwrap();
        w.commit().unwrap();
    }

    #[test]
    fn copy_across_preserves_mtime() {
        let dir = tmp();
        let from = dir.join("a");
        let to = dir.join("b");
        fs::write(&from, b"x").unwrap();
        // A whole-second mtime round-trips on any filesystem.
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::OpenOptions::new().write(true).open(&from).unwrap().set_modified(t).unwrap();
        copy_across(&from, &to).unwrap();
        assert_eq!(fs::metadata(&to).unwrap().modified().unwrap(), t);
        fs::remove_dir_all(&dir).ok();
    }

    /// A symlink is copied as a symlink, not as the bytes it points at — the
    /// same rule `copy_tree` already applies to a link *inside* a copied
    /// directory. Dereferencing here made the file-manager's copy silently turn
    /// a link into a full duplicate of its target.
    #[cfg(unix)]
    #[test]
    fn copy_path_keeps_a_symlink_to_a_file_a_symlink() {
        let dir = tmp();
        let target = dir.join("target.txt");
        fs::write(&target, b"payload").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        copy_path(&link, &dir.join("copy")).unwrap();

        let meta = fs::symlink_metadata(dir.join("copy")).unwrap();
        assert!(meta.file_type().is_symlink(), "the copy is a symlink, not a regular file");
        assert_eq!(fs::read_link(dir.join("copy")).unwrap(), target);
        fs::remove_dir_all(&dir).ok();
    }

    /// A symlink *to a directory* is the case that did not merely diverge but
    /// failed outright: `symlink_metadata` says "not a directory", so the copy
    /// took the file branch and `fs::copy` refused the directory it resolved to.
    #[cfg(unix)]
    #[test]
    fn copy_path_keeps_a_symlink_to_a_directory_a_symlink() {
        let dir = tmp();
        let target = dir.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("inside.txt"), b"x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        copy_path(&link, &dir.join("copy")).unwrap();

        let meta = fs::symlink_metadata(dir.join("copy")).unwrap();
        assert!(meta.file_type().is_symlink(), "the copy is a symlink, not a directory");
        assert_eq!(fs::read_link(dir.join("copy")).unwrap(), target);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_merges_a_directory_into_an_existing_one() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let dir = base.join("A");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("c.txt"), b"c").unwrap();
        fs::write(dir.join("sub/d.txt"), b"d").unwrap();
        let entry = trash.trash_path(&dir, Reason::Manual, None, None, None).unwrap();
        assert!(!dir.exists());

        // The directory is recreated meanwhile with a different file (as a
        // partial restore of its contents would leave it).
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("b.txt"), b"b").unwrap();

        // Restore merges the blob's contents into the existing directory.
        let restored = trash.restore(&entry.id).unwrap();
        assert_eq!(restored, dir);
        assert_eq!(fs::read(dir.join("b.txt")).unwrap(), b"b"); // pre-existing kept
        assert_eq!(fs::read(dir.join("c.txt")).unwrap(), b"c"); // restored
        assert_eq!(fs::read(dir.join("sub/d.txt")).unwrap(), b"d"); // merged subdir
        assert!(trash.entry(&entry.id).is_err(), "the entry is consumed");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_refuses_a_directory_merge_that_would_overwrite_a_file() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let dir = base.join("A");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("c.txt"), b"original").unwrap();
        let entry = trash.trash_path(&dir, Reason::Manual, None, None, None).unwrap();

        // Recreate with a colliding file at the same path.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("c.txt"), b"different").unwrap();

        let err = trash.restore(&entry.id).unwrap_err();
        assert!(err.0.contains("already exists"), "got: {}", err.0);
        // Nothing was overwritten and the entry survives for another try.
        assert_eq!(fs::read(dir.join("c.txt")).unwrap(), b"different");
        assert!(trash.entry(&entry.id).is_ok(), "the entry survives a refused restore");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_still_refuses_a_file_onto_an_occupied_target() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let f = base.join("f.txt");
        fs::write(&f, b"trashed").unwrap();
        let entry = trash.trash_path(&f, Reason::Manual, None, None, None).unwrap();
        fs::write(&f, b"occupant").unwrap();
        let err = trash.restore(&entry.id).unwrap_err();
        assert!(err.0.contains("already exists"), "got: {}", err.0);
        assert_eq!(fs::read(&f).unwrap(), b"occupant", "not overwritten");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn relink_order_places_parents_before_children() {
        let node = |u: &str, p: Option<&str>| TrashedNode {
            uuid: u.into(),
            parent: p.map(str::to_owned),
            name: u.into(),
            fields: None,
            trashed: true,
        };
        // Given in child-first order; the top's parent (`root`) is outside the set.
        let subtree =
            vec![node("b", Some("nested")), node("nested", Some("dir")), node("dir", Some("root"))];
        let ordered: Vec<String> = relink_order(&subtree).into_iter().map(|n| n.uuid).collect();
        // Every node appears after its parent.
        assert_eq!(ordered, vec!["dir", "nested", "b"]);
    }

    #[test]
    fn relink_order_keeps_every_node_even_with_a_missing_parent() {
        let node = |u: &str, p: Option<&str>| TrashedNode {
            uuid: u.into(),
            parent: p.map(str::to_owned),
            name: u.into(),
            fields: None,
            trashed: true,
        };
        // "orphan"'s parent is neither outside the set nor present in it.
        let subtree = vec![node("orphan", Some("gone")), node("top", None)];
        let ordered: Vec<String> = relink_order(&subtree).into_iter().map(|n| n.uuid).collect();
        assert_eq!(ordered.len(), 2, "no node is dropped");
        assert!(ordered.contains(&"top".to_string()) && ordered.contains(&"orphan".to_string()));
    }

    #[test]
    fn attach_subtree_records_nodes_and_survives_reload() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let f = base.join("f.txt");
        fs::write(&f, b"x").unwrap();
        let entry = trash.trash_path(&f, Reason::Manual, None, Some("top".into()), None).unwrap();
        assert!(entry.subtree.is_empty(), "fresh entry has no subtree yet");

        let nodes = vec![
            TrashedNode {
                uuid: "top".into(),
                parent: Some("root".into()),
                name: "dir".into(),
                fields: None,
                trashed: true,
            },
            TrashedNode {
                uuid: "child".into(),
                parent: Some("top".into()),
                name: "a.txt".into(),
                fields: None,
                trashed: true,
            },
        ];
        trash.attach_subtree(&entry.id, nodes.clone()).unwrap();

        // Reloaded from disk: the subtree round-trips.
        let reloaded = trash.entry(&entry.id).unwrap();
        assert_eq!(reloaded.subtree, nodes);

        // An empty subtree is a no-op (keeps the recorded one).
        trash.attach_subtree(&entry.id, vec![]).unwrap();
        assert_eq!(trash.entry(&entry.id).unwrap().subtree, nodes);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn trash_path_moves_a_whole_directory() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let d = base.join("sub");
        fs::create_dir_all(d.join("nested")).unwrap();
        fs::write(d.join("a.txt"), vec![b'a'; 100]).unwrap();
        fs::write(d.join("nested/b.txt"), vec![b'b'; 50]).unwrap();

        let entry = trash.trash_path(&d, Reason::Manual, None, None, None).unwrap();
        assert!(!d.exists(), "the directory was moved into the trash");
        assert!(entry.is_dir, "the entry is flagged as a directory");
        assert_eq!(entry.size, 150, "size is the recursive total");
        // The blob is the directory, with its subtree intact.
        assert!(trash.blob_path(&entry.id).is_dir());
        assert_eq!(fs::read(trash.blob_path(&entry.id).join("a.txt")).unwrap().len(), 100);
        assert_eq!(fs::read(trash.blob_path(&entry.id).join("nested/b.txt")).unwrap().len(), 50);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_brings_back_a_directory() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let d = base.join("sub");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.txt"), b"payload").unwrap();
        let entry = trash.trash_path(&d, Reason::Manual, None, None, None).unwrap();
        assert!(!d.exists());

        trash.restore(&entry.id).unwrap();
        assert!(d.is_dir(), "the directory is back");
        assert_eq!(fs::read(d.join("a.txt")).unwrap(), b"payload");
        assert!(trash.entries().unwrap().is_empty());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_removes_a_directory_entry() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let d = base.join("sub");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.txt"), b"x").unwrap();
        let entry = trash.trash_path(&d, Reason::Manual, None, None, None).unwrap();
        assert!(trash.blob_path(&entry.id).is_dir());

        trash.prune(PruneMode::All, false).unwrap();
        assert!(!trash.blob_path(&entry.id).exists(), "the directory blob is gone");
        assert!(trash.entries().unwrap().is_empty());
        fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn trash_file_moves_a_symlink_not_its_target() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let target = base.join("target.txt");
        fs::write(&target, b"important").unwrap();
        let link = base.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let entry = trash.trash_path(&link, Reason::Manual, None, None, None).unwrap();
        assert!(fs::symlink_metadata(&link).is_err(), "the symlink was moved out");
        assert_eq!(fs::read(&target).unwrap(), b"important", "the target is untouched");
        assert!(
            fs::symlink_metadata(trash.blob_path(&entry.id)).unwrap().is_symlink(),
            "the blob is the symlink itself, not a copy of the target"
        );
        fs::remove_dir_all(&base).ok();
    }

    /// The cross-device fallback moves a symlink as the link, like the rename
    /// it stands in for: a link to a directory, or a broken one, used to fail
    /// (`fs::copy` follows the link), and a link to a file came back as a copy
    /// of its target.
    #[cfg(unix)]
    #[test]
    fn copy_across_moves_a_symlink_as_the_link() {
        let dir = tmp();
        fs::create_dir(dir.join("target_dir")).unwrap();
        fs::write(dir.join("target_file"), b"bytes").unwrap();
        for (link, target) in
            [("to_dir", "target_dir"), ("to_file", "target_file"), ("broken", "missing")]
        {
            let from = dir.join(link);
            let to = dir.join(format!("{link}.moved"));
            std::os::unix::fs::symlink(target, &from).unwrap();
            copy_across(&from, &to).unwrap();
            assert!(fs::symlink_metadata(&from).is_err(), "{link}: the source is gone");
            assert!(fs::symlink_metadata(&to).unwrap().file_type().is_symlink(), "{link}");
            assert_eq!(fs::read_link(&to).unwrap(), Path::new(target), "{link}");
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A directory crosses whole, the source removed.
    #[test]
    fn copy_across_moves_a_directory() {
        let dir = tmp();
        let from = dir.join("d");
        fs::create_dir_all(from.join("sub")).unwrap();
        fs::write(from.join("sub/f"), b"x").unwrap();
        let to = dir.join("d.moved");
        copy_across(&from, &to).unwrap();
        assert!(fs::symlink_metadata(&from).is_err());
        assert_eq!(fs::read(to.join("sub/f")).unwrap(), b"x");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_across_moves_content() {
        let dir = tmp();
        let from = dir.join("a");
        let to = dir.join("b");
        fs::write(&from, b"hello").unwrap();
        copy_across(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"hello");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn trash_file_moves_bytes_and_writes_manifest() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let file = base.join("doc.txt");
        fs::write(&file, b"content").unwrap();

        let entry = trash
            .trash_path(&file, Reason::Revert, Some(101), Some("abc".into()), Some(7))
            .unwrap();

        assert!(!file.exists(), "the original file should be gone");
        assert_eq!(fs::read(trash.blob_path(&entry.id)).unwrap(), b"content");
        assert_eq!(entry.original_path.to_path_buf(), file);
        assert_eq!(entry.original_name, "doc.txt");
        assert_eq!(entry.size, 7);
        assert_eq!(entry.reason, Reason::Revert);
        assert_eq!(entry.revision, Some(101));
        // The entry round-trips through the index.
        let loaded = trash.entry(&entry.id).unwrap();
        assert_eq!(loaded.id, entry.id);
        assert_eq!(loaded.metarecord.as_deref(), Some("abc"));
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn entries_lists_all() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        for name in ["a.txt", "b.txt"] {
            let f = base.join(name);
            fs::write(&f, b"x").unwrap();
            trash.trash_path(&f, Reason::Manual, None, None, None).unwrap();
        }
        assert_eq!(trash.entries().unwrap().len(), 2);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_returns_file_to_original() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let file = base.join("doc.txt");
        fs::write(&file, b"payload").unwrap();
        let entry = trash.trash_path(&file, Reason::Manual, None, None, None).unwrap();
        assert!(!file.exists());

        let restored = trash.restore(&entry.id).unwrap();
        assert_eq!(restored, file);
        assert_eq!(fs::read(&file).unwrap(), b"payload");
        assert!(trash.entries().unwrap().is_empty(), "the entry should be gone");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_refuses_an_occupied_target() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let file = base.join("doc.txt");
        fs::write(&file, b"old").unwrap();
        let entry = trash.trash_path(&file, Reason::Manual, None, None, None).unwrap();
        // A different file now occupies the original path.
        fs::write(&file, b"new").unwrap();

        // Restore never overwrites: an occupied target is a hard error, and the
        // occupant is left untouched (no --force escape hatch).
        assert!(trash.restore(&entry.id).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"new", "the occupant is untouched");
        assert_eq!(trash.entries().unwrap().len(), 1, "the entry is still in the trash");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn remove_deletes_a_single_entry() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let mut ids = vec![];
        for name in ["a.txt", "b.txt"] {
            let f = base.join(name);
            fs::write(&f, b"x").unwrap();
            ids.push(trash.trash_path(&f, Reason::Manual, None, None, None).unwrap().id);
        }
        trash.remove(&ids[0]).unwrap();
        assert!(!trash.blob_path(&ids[0]).exists(), "the blob is gone");
        let left: Vec<_> = trash.entries().unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(left, vec![ids[1].clone()], "only the other entry remains");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn remove_of_a_directory_entry() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let d = base.join("sub");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.txt"), b"x").unwrap();
        let entry = trash.trash_path(&d, Reason::Manual, None, None, None).unwrap();
        assert!(trash.blob_path(&entry.id).is_dir());

        trash.remove(&entry.id).unwrap();
        assert!(!trash.blob_path(&entry.id).exists(), "the directory blob is gone");
        assert!(trash.entries().unwrap().is_empty());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn remove_of_an_unknown_id_errors() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        assert!(trash.remove("deadbeef").is_err(), "a bad id is reported");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_all_empties_the_trash() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        for name in ["a.txt", "b.txt"] {
            let f = base.join(name);
            fs::write(&f, b"x").unwrap();
            trash.trash_path(&f, Reason::Manual, None, None, None).unwrap();
        }
        let removed = trash.prune(PruneMode::All, false).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(trash.entries().unwrap().is_empty());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_all_sweeps_orphan_blobs() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let f = base.join("a.txt");
        fs::write(&f, b"x").unwrap();
        trash.trash_path(&f, Reason::Manual, None, None, None).unwrap();
        // An orphan blob: a manifest-less file (as a failed manifest write, or a
        // half-removed entry, would leave). `entries` never sees it.
        fs::write(trash.root.join("deadbeef"), b"leaked").unwrap();
        assert_eq!(trash.entries().unwrap().len(), 1, "the orphan is not an entry");

        trash.prune(PruneMode::All, false).unwrap();
        assert!(trash.entries().unwrap().is_empty());
        assert!(!trash.root.join("deadbeef").exists(), "prune --all sweeps orphan blobs");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_dry_run_keeps_everything() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let f = base.join("a.txt");
        fs::write(&f, b"x").unwrap();
        trash.trash_path(&f, Reason::Manual, None, None, None).unwrap();
        let removed = trash.prune(PruneMode::All, true).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(trash.entries().unwrap().len(), 1, "dry-run deletes nothing");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_older_than_removes_only_the_old() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let mut ids = vec![];
        for name in ["old.txt", "new.txt"] {
            let f = base.join(name);
            fs::write(&f, b"x").unwrap();
            ids.push(trash.trash_path(&f, Reason::Manual, None, None, None).unwrap().id);
        }
        set_age(&trash, &ids[0], 1_000);
        set_age(&trash, &ids[1], 5_000);

        let removed = trash.prune(PruneMode::OlderThan(2_000), false).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].original_name, "old.txt");
        let left = trash.entries().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].original_name, "new.txt");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn prune_max_size_drops_oldest_first() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let mut ids = vec![];
        for (i, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
            let f = base.join(name);
            fs::write(&f, vec![b'x'; 100]).unwrap();
            let id = trash.trash_path(&f, Reason::Manual, None, None, None).unwrap().id;
            set_age(&trash, &id, 1_000 * (i as i64 + 1));
            ids.push(id);
        }
        // Total 300 bytes, budget 250 → drop the single oldest (a.txt).
        let removed = trash.prune(PruneMode::MaxSize(250), false).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].original_name, "a.txt");
        let left: Vec<_> = trash.entries().unwrap().into_iter().map(|e| e.original_name).collect();
        assert_eq!(left, vec!["b.txt".to_string(), "c.txt".to_string()]);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn entries_are_ordered_oldest_first() {
        let base = tmp();
        let trash = TrashDir::new(base.join("trash"));
        let mut ids = vec![];
        for name in ["a.txt", "b.txt"] {
            let f = base.join(name);
            fs::write(&f, b"x").unwrap();
            ids.push(trash.trash_path(&f, Reason::Manual, None, None, None).unwrap().id);
        }
        set_age(&trash, &ids[0], 9_000);
        set_age(&trash, &ids[1], 1_000);
        let names: Vec<_> = trash.entries().unwrap().into_iter().map(|e| e.original_name).collect();
        assert_eq!(names, vec!["b.txt".to_string(), "a.txt".to_string()]);
        fs::remove_dir_all(&base).ok();
    }
}
