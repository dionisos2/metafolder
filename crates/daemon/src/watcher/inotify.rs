//! The inotify watch source — the *budget* regime of doc "Watch sources and regimes": one
//! *non-recursive* watch per eligible directory,
//! placed and maintained by hand, out of a per-user kernel budget shared with
//! every other program on the machine that watches files. The `notify` crate's
//! recursive mode does exactly this internally (a walk plus one watch per
//! directory), so the placement is done here explicitly, where its cost, its
//! budget and its failures are visible (doc "The watch budget").
//!
//! Watches are placed **only on eligible directories** (the opt-in
//! `mf_watch`/`mf_ignore` scope, doc "Watch and ignore fields"). This
//! matches the semantics of the reconcile walk ([`crate::reconcile`]):
//! symlinked directories are never followed (so the watch cannot escape the
//! repository root) and an unreadable directory is skipped rather than aborting
//! the whole watch. A fresh repository (`mf_watch = false`) is therefore watched
//! nowhere at all. The set is recomputed by the [`crate::watcher::WatcherHandle`]
//! refresh whenever a manual write changes eligibility, and maintained
//! incrementally as directories appear/disappear.
//!
//! **The notify event callback must never block.** notify's inotify backend
//! serves `watch()`/`unwatch()` requests from the same thread that delivers
//! events, so a callback that waits on a lock also stops every watch placement —
//! and any thread that asks for one while holding that lock deadlocks with it
//! (the repository connection is held across `refresh` at every route commit
//! site). The callback therefore only translates the event and hands it to the
//! ingest thread ([`crate::watcher::start`]), which does the database and watch
//! work.
//!
//! Off Linux this source is not used — the tree source ([`super::tree`]) is —
//! but for what the two share: [`notify_watcher`] and the backend's name.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use notify::Watcher as _;

use metafolder_core::metarecord::TreeName;
use metafolder_core::sync::MutexExt;
use uuid::Uuid;

use crate::eligibility::{self, WatchRules};
use crate::executor::FsEvent;
use crate::forest::Forest;
use crate::relpath::RelPath;
use crate::state::RepoState;
use crate::watcher::{Placement, Regime};

/// The name of the notify backend this source runs on — what `GET /watch`
/// reports as `backend` (doc "Watch sources and regimes").
pub const fn platform_backend_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "inotify"
    } else if cfg!(target_os = "macos") {
        "fsevents"
    } else if cfg!(target_os = "windows") {
        "readdirectorychangesw"
    } else {
        "notify"
    }
}

/// The inotify source's shared state. Behind mutexes so both the refresh path
/// (manual writes changing eligibility) and the event callback (directories
/// created/removed at runtime) can adjust the live watch set. `watcher` is
/// `Option` only during construction: it is set once, right after the notify
/// watcher is created.
pub(crate) struct Source {
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// Absolute paths of the directories currently watched.
    watched: Mutex<HashSet<PathBuf>>,
    /// Where watches may go: everywhere (`None`, the budget regime), or only
    /// inside these mount points — the ones the fanotify broker cannot cover,
    /// for the fanotify source this one serves (doc "Uncovered mounts").
    within: Mutex<Option<Vec<PathBuf>>>,
    /// The repository these watches belong to. Carried so a warning about one
    /// repository is recorded against it, and not shown to every other one.
    repo: Uuid,
}

impl Source {
    /// Adds a non-recursive watch on `dir` (idempotent). Returns whether the
    /// directory is now watched. Failures are swallowed: one unreadable/racing
    /// directory must never abort watching the rest (doc "Watcher").
    ///
    /// `quiet` suppresses the per-directory warning, for the bulk placement
    /// that reports its failures as one summary instead.
    fn watch_dir_reporting(&self, dir: &Path, quiet: bool) -> Result<(), notify::Error> {
        let mut watched = self.watched.lock_recover();
        if !watched.insert(dir.to_path_buf()) {
            return Ok(()); // Already watched.
        }
        if let Some(w) = self.watcher.lock_recover().as_mut() {
            if let Err(err) = w.watch(dir, notify::RecursiveMode::NonRecursive) {
                if !quiet {
                    crate::diagnostics::warn_for(
                        "watcher",
                        format!("failed to watch {dir:?}: {err}"),
                        self.repo,
                    );
                }
                watched.remove(dir);
                return Err(err);
            }
        }
        Ok(())
    }

    fn watch_dir(&self, dir: &Path) {
        let _ = self.watch_dir_reporting(dir, false);
    }

    /// Drops the watch on `dir` (its subtree left the eligible scope).
    fn unwatch_dir(&self, dir: &Path) {
        if self.watched.lock_recover().remove(dir) {
            if let Some(w) = self.watcher.lock_recover().as_mut() {
                let _ = w.unwatch(dir); // WatchNotFound is fine (already gone).
            }
        }
    }

    /// Forgets `dir` and every descendant from the watched set *without*
    /// calling unwatch — the watches are already gone by the time a departure
    /// is seen. For a deletion the kernel drops them itself; for a move it does
    /// **not** (an inotify watch follows the inode, not the path), but notify
    /// removes the whole subtree's watches when it translates the `MOVED_FROM`.
    /// Either way what remains here is bookkeeping. Guarded by
    /// `tests/watch_leak.rs`, which counts the process's inotify watches: a
    /// notify that stopped doing this would leak one per departed directory.
    fn forget_subtree(&self, dir: &Path) {
        self.watched.lock_recover().retain(|p| !p.starts_with(dir));
    }

    /// Reconciles the live watches to `target`: unwatch what is no longer
    /// wanted, watch what is newly wanted.
    /// Brings the watch set to `target`, returning how many directories could
    /// *not* be watched because the kernel's per-user budget is exhausted.
    ///
    /// Those failures are counted rather than each warned about: exhausting the
    /// budget fails for every remaining directory, and the diagnostics ring
    /// holds 500 entries — the message that matters would be evicted by its own
    /// repetitions. The caller reports the total once (`budget_report`).
    fn apply(&self, target: &HashSet<PathBuf>) -> usize {
        let current: Vec<PathBuf> = self.watched.lock_recover().iter().cloned().collect();
        for dir in &current {
            if !target.contains(dir) {
                self.unwatch_dir(dir);
            }
        }
        let mut exhausted = 0;
        for dir in target {
            if let Err(err) = self.watch_dir_reporting(dir, true) {
                if is_watch_budget_exhausted(&err) {
                    exhausted += 1;
                } else {
                    crate::diagnostics::warn_for(
                        "watcher",
                        format!("failed to watch {dir:?}: {err}"),
                        self.repo,
                    );
                }
            }
        }
        exhausted
    }

    /// How many directories this watcher currently holds a watch on.
    fn watched_count(&self) -> usize {
        self.watched.lock_recover().len()
    }
}

/// The kernel's per-user watch limit (`fs.inotify.max_user_watches`), or `None`
/// where it cannot be read — every backend that is not inotify, and a Linux
/// without `/proc`. Read once per placement; it does not change under us in any
/// way worth polling for.
pub fn kernel_watch_limit() -> Option<usize> {
    std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").ok()?.trim().parse().ok()
}

/// How many watches this daemon will spend: `share` percent of the kernel's
/// limit (doc "The watch budget").
///
/// A ceiling it imposes on itself, not a reservation: the kernel exposes the
/// limit, never what is still available, and nothing can be reserved. The floor
/// of one keeps a `share` of zero from producing a repository that watches
/// literally nothing, which reads as a broken daemon rather than as a setting.
fn budget_cap(limit: Option<usize>, share: u8) -> Option<usize> {
    limit.map(|limit| (limit.saturating_mul(share as usize) / 100).max(1))
}

/// The cap for a given share, read from the kernel now.
pub fn budget_cap_for(share: u8) -> Option<usize> {
    budget_cap(kernel_watch_limit(), share)
}

/// Whether a watch failure is the kernel's per-user watch budget being
/// exhausted (`ENOSPC` from `inotify_add_watch`).
///
/// inotify holds one watch per *directory* — there is no recursive watch, so
/// this is the model and not a choice: a tree of N directories costs N watches,
/// and the budget (`fs.inotify.max_user_watches`) is shared with every other
/// program on the machine that watches files.
fn is_watch_budget_exhausted(err: &notify::Error) -> bool {
    const ENOSPC: i32 = 28;
    match &err.kind {
        notify::ErrorKind::Io(io) => io.raw_os_error() == Some(ENOSPC),
        _ => false,
    }
}

/// The single line reporting an exhausted watch budget, or `None` when every
/// directory was watched. Names the limit, so the reader has the remedy and not
/// just the symptom.
fn budget_report(unwatched: usize, watched: usize) -> Option<String> {
    (unwatched > 0).then(|| {
        format!(
            "out of inotify watches: {unwatched} directory(ies) are NOT being watched \
             ({watched} are). Changes under them go unnoticed until a reconcile. \
             Raise fs.inotify.max_user_watches (it is a per-user budget, shared with \
             every other program watching files)"
        )
    })
}

/// What a placement decided: the directories to watch, and the subtree roots the
/// budget could not afford (doc "The watch budget").
pub struct WatchPlan {
    pub dirs: HashSet<PathBuf>,
    /// Repo-root-relative paths to record as `mfr_watch_exceeded`. Only the
    /// *frontier* — the subtrees the walk did not enter — never every directory
    /// beneath: a repository too large to watch is also too large to annotate
    /// one metarecord at a time.
    pub frontier: Vec<RelPath>,
    pub total: std::time::Duration,
    pub eligibility: std::time::Duration,
}

/// The set of directories that should be watched: every eligible directory,
/// reached by descending only through eligible directories (matching
/// [`crate::reconcile`]'s walk). Symlinked directories are not followed
/// (`file_type().is_dir()` is false for a symlink), unreadable directories are
/// skipped, and `.metafolder/internal/` is always excluded. Read-only.
///
/// Also returns the wall time spent in eligibility checks (the rule index)
/// alongside the total, so the filesystem-walk part (`total − eligibility`)
/// can be told apart — a persistent diagnostic (see
/// [`WatcherHandle::refresh`]).
pub fn compute_watched_dirs_timed(
    conn: &dyn crate::store::Store,
    cache: &Forest,
    root: &Path,
    internal_dir: &crate::untracked::Untracked,
    cap: Option<usize>,
) -> WatchPlan {
    let start = std::time::Instant::now();
    let mut elig = std::time::Duration::ZERO;
    let mut out = HashSet::new();
    let mut frontier = Vec::new();
    // Paths that override an inherited exclusion back to `false`. Few by
    // construction — each is a deliberate user choice — and knowing them lets
    // an excluded subtree be pruned instead of walked in search of an override
    // that is not there.
    let overrides = watch_exceeded_overrides(conn, cache);
    // The root directory is watched iff the root metarecord is eligible
    // (`mf_watch = true` set directly on it — the opt-in default is false).
    let t = std::time::Instant::now();
    // Read once for the whole placement: every directory's eligibility is then
    // a lookup (doc "The watch rule index").
    let rules = match WatchRules::load(conn, cache.is_case_insensitive()) {
        Ok(rules) => rules,
        Err(err) => {
            crate::diagnostics::warn("watcher", format!("reading the watch rules failed: {err:#}"));
            return WatchPlan { dirs: out, frontier, total: start.elapsed(), eligibility: elig };
        }
    };
    let root_eligible = rules.is_eligible(&RelPath::root());
    elig += t.elapsed();
    macro_rules! done {
        () => {
            return WatchPlan { dirs: out, frontier, total: start.elapsed(), eligibility: elig }
        };
    }
    match root_eligible {
        Ok(true) => {
            out.insert(root.to_path_buf());
        }
        // An ineligible root does not end the walk: a directory carrying
        // `mf_watch = true` directly is tracked unconditionally
        // (doc "Eligibility"), so the walk judges the
        // root's entries one by one exactly as reconcile's does — only a
        // repository with `mf_watch = false` *everywhere* is watched nowhere.
        // The descent is still bounded: an ineligible entry is pruned, never
        // entered in search of a scope below it.
        Ok(false) => {}
        Err(err) => {
            crate::diagnostics::warn("watcher", format!("root eligibility check failed: {err:#}"));
            done!()
        }
    }
    // Declared mount points with nothing mounted: no watch on them, none below
    // (doc "Offline subtrees"). Recomputed on every refresh, so
    // a remounted volume is watched again without restarting the daemon.
    let offline = crate::mount::offline(conn, cache, root).unwrap_or_default();
    let mut walk = Walk {
        internal_dir,
        offline: &offline,
        overrides: &overrides,
        stop_at: &HashSet::new(),
        cap,
        out: &mut out,
        frontier: &mut frontier,
        elig: &mut elig,
    };
    collect_eligible_dirs(root, &RelPath::root(), &rules, &mut walk);
    done!()
}

/// [`compute_watched_dirs_timed`] inside the mount points `within` only — the
/// ones the fanotify broker cannot cover (doc "Uncovered mounts"). Each is
/// walked from where it is, as the whole walk would reach it: through eligible,
/// online directories, an excluded one entered only for an override. A mount
/// beneath one that the broker does cover is not entered — its events come
/// from the broker, and would be recorded twice.
pub fn compute_watched_dirs_within(
    conn: &dyn crate::store::Store,
    cache: &Forest,
    root: &Path,
    internal_dir: &crate::untracked::Untracked,
    cap: Option<usize>,
    within: &[PathBuf],
) -> WatchPlan {
    let start = std::time::Instant::now();
    let mut out = HashSet::new();
    let mut frontier = Vec::new();
    let mut elig = std::time::Duration::ZERO;
    let rules = match WatchRules::load(conn, cache.is_case_insensitive()) {
        Ok(rules) => rules,
        Err(err) => {
            crate::diagnostics::warn("watcher", format!("reading the watch rules failed: {err:#}"));
            return WatchPlan { dirs: out, frontier, total: start.elapsed(), eligibility: elig };
        }
    };
    let overrides = watch_exceeded_overrides(conn, cache);
    let offline = crate::mount::offline(conn, cache, root).unwrap_or_default();
    let stop_at = covered_beneath(within);
    let mut walk = Walk {
        internal_dir,
        offline: &offline,
        overrides: &overrides,
        stop_at: &stop_at,
        cap,
        out: &mut out,
        frontier: &mut frontier,
        elig: &mut elig,
    };
    for mount in within {
        let Some(rel) = rel_of(root, mount) else { continue };
        enter(root, &rel, &rules, &mut walk);
    }
    WatchPlan { dirs: out, frontier, total: start.elapsed(), eligibility: elig }
}

/// Those of `within` still mounted. The broker's word on a mount that just
/// went comes a moment after the mount table's: until then, its directory is
/// the broker's already, and a watch there would record each change twice.
fn mounted(within: &[PathBuf]) -> Vec<PathBuf> {
    within.iter().filter(|m| crate::mount::is_mount_point(m)).cloned().collect()
}

/// The mount points beneath those in `within` that are not in it: covered by
/// the broker, never by a watch here.
fn covered_beneath(within: &[PathBuf]) -> HashSet<PathBuf> {
    let table = crate::mount::table::current();
    within
        .iter()
        .flat_map(|mount| table.points_under(mount))
        .map(|(point, _)| point)
        .filter(|point| !within.contains(point))
        .collect()
}

/// `abs` as a repo-root-relative path, `None` outside the root or at it.
fn rel_of(root: &Path, abs: &Path) -> Option<RelPath> {
    let rest = abs.strip_prefix(root).ok()?;
    let mut rel = RelPath::root();
    for name in rest.iter() {
        rel = rel.child(TreeName::from_bytes(crate::relpath::file_name_bytes(name)));
    }
    (!rel.is_root()).then_some(rel)
}

/// Starts the placement walk at the directory `rel` rather than at the root:
/// watched, and descended, iff the whole walk would have reached it so — every
/// directory from the root's entries down to it eligible and online, and none
/// excluded unless an override lies inside it.
fn enter(root: &Path, rel: &RelPath, rules: &WatchRules, walk: &mut Walk) {
    let mut at = RelPath::root();
    let mut excluded = false;
    for name in rel.components() {
        at = at.child(name.clone());
        let display = at.display();
        if !matches!(rules.is_eligible(&at), Ok(true)) || walk.offline.contains(&display) {
            return; // The walk prunes it, and what is below with it.
        }
        excluded = rules.exceeded_own(&at).unwrap_or(excluded);
        if excluded && !walk.holds_override(&display) {
            return;
        }
    }
    if excluded {
        collect_from(root, at, true, rules, walk);
    } else if walk.has_room() {
        walk.out.insert(at.to_abs(root));
        collect_from(root, at, false, rules, walk);
    } else {
        walk.frontier.push(at.clone());
    }
}

/// The paths carrying `mfr_watch_exceeded = false` — the deliberate overrides
/// inside an excluded subtree.
fn watch_exceeded_overrides(conn: &dyn crate::store::Store, cache: &Forest) -> HashSet<String> {
    let mut out = HashSet::new();
    let uuids = match crate::lookup::holding(
        conn,
        eligibility::WATCH_EXCEEDED,
        &metafolder_core::metarecord::Value::Bool(false),
    ) {
        Ok(uuids) => uuids,
        Err(err) => {
            crate::diagnostics::warn("watcher", format!("reading watch overrides failed: {err:#}"));
            return out;
        }
    };
    for uuid in uuids {
        if let Ok(Some(path)) = cache.path_of(conn, "mfr_path", uuid) {
            out.insert(path);
        }
    }
    out
}

/// The mutable state of one placement walk, kept together so the descent takes
/// an argument list a person can read.
struct Walk<'a> {
    internal_dir: &'a crate::untracked::Untracked,
    offline: &'a crate::mount::OfflineMounts,
    overrides: &'a HashSet<String>,
    /// Directories never entered: the mount points beneath an uncovered one
    /// that the broker covers itself (empty outside [`Source::within`]).
    stop_at: &'a HashSet<PathBuf>,
    cap: Option<usize>,
    out: &'a mut HashSet<PathBuf>,
    frontier: &'a mut Vec<RelPath>,
    elig: &'a mut std::time::Duration,
}

impl Walk<'_> {
    /// Whether the budget still allows another watch.
    fn has_room(&self) -> bool {
        self.cap.is_none_or(|cap| self.out.len() < cap)
    }

    /// Whether an override lies inside `dir`, so an excluded subtree has to be
    /// descended after all.
    fn holds_override(&self, dir: &str) -> bool {
        self.overrides.iter().any(|p| p == dir || p.starts_with(&format!("{dir}/")))
    }
}

/// Depth-first descent from the eligible directory `base` (repo-root-relative,
/// `""` for the root), inserting the absolute path of every eligible descendant
/// directory into `out`.
#[allow(clippy::too_many_arguments)]
fn collect_eligible_dirs(root: &Path, base: &RelPath, rules: &WatchRules, walk: &mut Walk) {
    collect_from(root, base.clone(), false, rules, walk)
}

/// [`collect_eligible_dirs`] from `base`, whose own exclusion is `excluded`.
fn collect_from(root: &Path, base: RelPath, excluded: bool, rules: &WatchRules, walk: &mut Walk) {
    // Each entry carries the exclusion inherited from its ancestors, so the
    // nearest-ancestor rule costs one field read per directory and not one
    // ancestor chain (doc "The watch budget").
    let mut stack = vec![(base, excluded)];
    while let Some((dir, inherited_excluded)) = stack.pop() {
        let abs = dir.to_abs(root);
        let entries = match std::fs::read_dir(&abs) {
            Ok(entries) => entries,
            Err(_) => continue, // Not a directory, or unreadable (EACCES): skip.
        };
        for entry in crate::reconcile::readable_entries(&abs, entries, "watcher") {
            let path = entry.path();
            if walk.internal_dir.is(&path) || walk.stop_at.contains(&path) {
                continue;
            }
            // `file_type` comes from the dir entry (no stat, no symlink follow):
            // a symlinked directory reports `is_symlink()`/`!is_dir()`, so it is
            // never descended into or watched — the watch cannot escape the root.
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let rel = dir
                .child(TreeName::from_bytes(crate::relpath::file_name_bytes(&entry.file_name())));
            // Ignore patterns are regexes over text, so they see the displayed
            // path — the same one the user wrote them against.
            let display = rel.display();
            let t = std::time::Instant::now();
            let eligible = rules.is_eligible(&rel);
            *walk.elig += t.elapsed();
            match eligible {
                Ok(true) if walk.offline.contains(&display) => {} // Unplugged volume: frozen.
                Ok(true) => {
                    let excluded = rules.exceeded_own(&rel).unwrap_or(inherited_excluded);
                    if excluded {
                        // Not watched. Descended only when a deliberate override
                        // is known to be inside, so giving up a subtree does not
                        // cost a walk of it at every load.
                        if walk.holds_override(&display) {
                            stack.push((rel, true));
                        }
                    } else if walk.has_room() {
                        walk.out.insert(path);
                        stack.push((rel, false));
                    } else {
                        // The budget is spent: this subtree is the frontier —
                        // recorded, and not entered.
                        walk.frontier.push(rel.clone());
                    }
                }
                Ok(false) => {} // Ineligible directory: pruned (cascading skip).
                Err(err) => crate::diagnostics::warn(
                    "watcher",
                    format!("eligibility check for {rel:?} failed: {err:#}"),
                ),
            }
        }
    }
}

/// Adds/removes watches for directory arrivals/departures in `events`. An
/// arrival that is an eligible directory gets a watch on its whole (eligible)
/// subtree; a departure has its subtree forgotten (the kernel already dropped
/// those watches when the directory was removed or moved away).
fn maintain_watches(
    repo: &RepoState,
    root: &Path,
    internal_dir: &crate::untracked::Untracked,
    source: &Source,
    events: &[(FsEvent, Option<i64>)],
) {
    let mut arrivals: Vec<&RelPath> = Vec::new();
    let mut departures: Vec<&RelPath> = Vec::new();
    for (ev, _) in events {
        match ev {
            FsEvent::Create(p) | FsEvent::RenameTo(p) => arrivals.push(p),
            FsEvent::Remove(p) | FsEvent::RenameFrom(p) | FsEvent::CreatedThenRemoved(p) => {
                departures.push(p)
            }
            FsEvent::Rename(from, to) | FsEvent::CreatedThenRenamed(from, to) => {
                departures.push(from);
                arrivals.push(to);
            }
            FsEvent::ModifyData(_) | FsEvent::ModifyMeta(_) => {}
        }
    }
    if arrivals.is_empty() && departures.is_empty() {
        return;
    }
    for rel in departures {
        source.forget_subtree(&rel.to_abs(root));
    }
    if arrivals.is_empty() {
        return;
    }
    // Arrivals need eligibility checks (conn + cache). Collect the whole set
    // first and release both locks before placing any watch: `watch()` waits for
    // notify's event loop, which must never be made to wait for the connection
    // (see the module documentation).
    let mut subtree = HashSet::new();
    let mut frontier: Vec<RelPath> = Vec::new();
    let cap = budget_cap_for(repo.watch_budget_share());
    // Serving the fanotify source, only what arrives inside an uncovered mount
    // is watched here (doc "Uncovered mounts").
    let within = source.within.lock_recover().as_deref().map(mounted);
    let stop_at = within.as_deref().map(covered_beneath).unwrap_or_default();
    let in_scope = |abs: &Path| match &within {
        None => true,
        Some(mounts) => {
            mounts.iter().any(|m| abs.starts_with(m)) && !stop_at.iter().any(|s| abs.starts_with(s))
        }
    };
    {
        let conn = repo.conn.lock_recover();
        let cache = repo.tree();
        let rules = match repo.watch_rules(&conn) {
            Ok(rules) => rules,
            Err(err) => {
                crate::diagnostics::warn_for(
                    "watcher",
                    format!("reading the watch rules failed: {err:#}"),
                    repo.uuid(),
                );
                return;
            }
        };
        let offline = crate::mount::offline(&conn, &cache, root).unwrap_or_default();
        let overrides = watch_exceeded_overrides(&conn, &cache);
        for rel in arrivals {
            let abs = rel.to_abs(root);
            if !in_scope(&abs) {
                continue;
            }
            // Only a real directory (not a symlink) that is eligible is watched.
            match std::fs::symlink_metadata(&abs) {
                Ok(md) if md.file_type().is_dir() => {}
                _ => continue,
            }
            let display = rel.display();
            match rules.is_eligible(rel) {
                Ok(true) if !offline.contains(&display) => {}
                _ => continue,
            }
            subtree.insert(abs);
            let mut elig = std::time::Duration::ZERO;
            let mut walk = Walk {
                internal_dir,
                offline: &offline,
                overrides: &overrides,
                stop_at: &stop_at,
                // The ceiling counts the *whole* repository, not this subtree,
                // so what is already watched is charged against it.
                cap: cap.map(|cap| cap.saturating_sub(source.watched_count())),
                out: &mut subtree,
                frontier: &mut frontier,
                elig: &mut elig,
            };
            collect_eligible_dirs(root, rel, &rules, &mut walk);
        }
    }
    for dir in &subtree {
        source.watch_dir(dir);
    }
    // A directory that arrived into a full budget is recorded like any other
    // frontier, so the choice survives the session (doc "The watch budget").
    if !frontier.is_empty() {
        repo.record_watch_frontier(&frontier);
    }
}

impl Source {
    /// Creates the notify watcher and hands its translated events to `tx` —
    /// the shared ingest thread ([`crate::watcher::start`]). The initial
    /// placement is *not* done here: it is the last step of the load
    /// (`RepoState::activate` → `refresh_watches`), once the replay is applied.
    pub(crate) fn start(
        repo: &Arc<RepoState>,
        tx: std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
    ) -> Result<Arc<Self>> {
        Self::start_scoped(repo, tx, None)
    }

    /// [`start`](Self::start) for the fanotify source: watching nothing until
    /// it is told the mounts the broker cannot cover ([`set_within`](Self::set_within)).
    #[cfg(target_os = "linux")]
    pub(crate) fn start_within(
        repo: &Arc<RepoState>,
        tx: std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
    ) -> Result<Arc<Self>> {
        Self::start_scoped(repo, tx, Some(Vec::new()))
    }

    /// Where watches may go from now on: inside `mounts` only. Whether that
    /// changed — the caller then places them again.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_within(&self, mut mounts: Vec<PathBuf>) -> bool {
        mounts.sort();
        let mut within = self.within.lock_recover();
        if within.as_ref() == Some(&mounts) {
            return false;
        }
        *within = Some(mounts);
        true
    }

    fn start_scoped(
        repo: &Arc<RepoState>,
        tx: std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
        within: Option<Vec<PathBuf>>,
    ) -> Result<Arc<Self>> {
        let inner = Arc::new(Source {
            watcher: Mutex::new(None),
            watched: Mutex::new(HashSet::new()),
            within: Mutex::new(within),
            repo: repo.uuid(),
        });

        *inner.watcher.lock_recover() = Some(notify_watcher(repo, tx)?);
        Ok(inner)
    }
}

/// A notify watcher handing `repo`'s translated events to `tx`, watching
/// nothing yet. Shared by this source and the tree source.
pub(crate) fn notify_watcher(
    repo: &Arc<RepoState>,
    tx: std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
) -> Result<notify::RecommendedWatcher> {
    let cb_root = repo.config.root.clone();
    let cb_internal = repo.untracked();
    let cb_repo = repo.uuid();
    let mut renames = crate::watcher::UntrackedRenames::default();
    notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        deliver(res, &cb_root, &cb_internal, cb_repo, &mut renames, &tx);
    })
    .context("Failed to create the filesystem watcher")
}

/// Handles what notify delivers. Runs on notify's event-loop thread:
/// translate and hand off, never block (see the module documentation).
fn deliver(
    res: notify::Result<notify::Event>,
    root: &Path,
    internal: &crate::untracked::Untracked,
    repo: uuid::Uuid,
    renames: &mut crate::watcher::UntrackedRenames,
    tx: &std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
) {
    match res {
        // Events were lost — inotify's queue overflowed, or
        // `ReadDirectoryChangesW`'s buffer — and the flag names no path. As
        // the broker's overflow: announced, and closed by hand (doc "Watch
        // sources and regimes").
        Ok(event) if event.need_rescan() => crate::diagnostics::error_for(
            "watcher",
            format!(
                "changes were lost ({} could not keep up): {}",
                platform_backend_name(),
                crate::watcher::CLOSE_THE_GAP
            ),
            repo,
        ),
        Ok(event) => {
            let event = renames.tag(event);
            let events = crate::watcher::translate(root, internal, event);
            if !events.is_empty() {
                let _ = tx.send(events); // The ingest thread is gone: unloaded.
            }
        }
        Err(err) => crate::diagnostics::error_for("watcher", format!("backend error: {err}"), repo),
    }
}

impl crate::watcher::Source for Source {
    fn name(&self) -> &'static str {
        platform_backend_name()
    }

    fn regime(&self) -> Regime {
        Regime::Budget
    }

    fn refresh(
        &self,
        conn: &dyn crate::store::Store,
        cache: &Forest,
        root: &Path,
        internal_dir: &crate::untracked::Untracked,
        cap: Option<usize>,
    ) -> Placement {
        let within = self.within.lock_recover().clone();
        let plan = match within {
            None => compute_watched_dirs_timed(conn, cache, root, internal_dir, cap),
            Some(mounts) => {
                let mounts = mounted(&mounts);
                compute_watched_dirs_within(conn, cache, root, internal_dir, cap, &mounts)
            }
        };
        // A persistent diagnostic for the initial (load-time) walk and any large
        // watch reconfiguration: the filesystem read_dir cost vs the per-directory
        // eligibility cost (a lookup in the rule index).
        if plan.total.as_millis() >= 100 {
            eprintln!(
                "[watcher] walk: {} dirs in {:?} (fs {:?} + eligibility {:?})",
                plan.dirs.len(),
                plan.total,
                plan.total.saturating_sub(plan.eligibility),
                plan.eligibility,
            );
        }
        let starved = self.apply(&plan.dirs);
        let watched = self.watched_count();
        // Refused by the kernel while under our own ceiling: another program is
        // holding the budget. Transient and external — reported, never recorded
        // (doc "The watch budget").
        if let Some(report) = budget_report(starved, watched) {
            crate::diagnostics::error_for("watcher", report, self.repo);
        }
        Placement { watched, starved, frontier: plan.frontier }
    }

    fn watched(&self) -> usize {
        self.watched_count()
    }

    fn watched_set(&self) -> HashSet<PathBuf> {
        self.watched.lock_recover().clone()
    }

    /// A watch is on an inode: the one at a mount point's path, and every one
    /// beneath, is not what that path names now. They go; the placement that
    /// follows watches what is there.
    fn remounted(&self, points: &[PathBuf]) {
        let stale: Vec<PathBuf> = self
            .watched
            .lock_recover()
            .iter()
            .filter(|dir| points.iter().any(|m| dir.starts_with(m)))
            .cloned()
            .collect();
        for dir in stale {
            self.unwatch_dir(&dir);
        }
    }

    fn maintain(
        &self,
        repo: &RepoState,
        root: &Path,
        internal_dir: &crate::untracked::Untracked,
        events: &[(FsEvent, Option<i64>)],
    ) {
        maintain_watches(repo, root, internal_dir, self, events);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        budget_cap, budget_report, compute_watched_dirs_timed, compute_watched_dirs_within,
        deliver, is_watch_budget_exhausted,
    };
    use crate::forest::Forest;
    use crate::log::Writer;
    use metafolder_core::metarecord::{Field, Value};
    use std::collections::HashSet;
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;

    /// A repository whose root metarecord carries `mf_watch = watch` (and no
    /// `mf_ignore`), backed by a real temporary directory on disk. Child paths
    /// need no metarecords: eligibility is inherited from the root, exactly as
    /// during a first reconcile.
    struct Fixture {
        conn: crate::kvstore::KvStore,
        _store_dir: crate::kvstore::TestDir,
        cache: Forest,
        root: PathBuf,
    }

    impl Fixture {
        fn new(watch: bool) -> Self {
            let root = std::env::temp_dir()
                .join("metafolder-tests")
                .join(format!("metafolder_watch_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let (mut conn, store_dir) = crate::kvstore::test_store();
            let mut w = Writer::begin(&mut conn, None).unwrap();
            w.create_metarecord(vec![
                Field::new("mfr_path", Value::TreeRef { parent: None, name: "".into() }),
                Field::new("mf_watch", Value::Bool(watch)),
            ])
            .unwrap();
            w.commit().unwrap();
            Self { conn, _store_dir: store_dir, cache: Forest::new(false), root }
        }

        fn internal_dir(&self) -> PathBuf {
            self.root.join(".metafolder").join("internal")
        }

        fn watched(&mut self) -> HashSet<PathBuf> {
            self.plan(None).dirs
        }

        /// The watches inside `mounts` only (repo-root-relative, no leading
        /// `/`), as the fanotify source places them (doc "Uncovered mounts").
        fn watched_within(&self, mounts: &[&str]) -> HashSet<PathBuf> {
            let within: Vec<PathBuf> = mounts.iter().map(|m| self.root.join(m)).collect();
            let internal = self.internal_dir();
            compute_watched_dirs_within(
                &self.conn,
                &self.cache,
                &self.root,
                &internal.clone().into(),
                None,
                &within,
            )
            .dirs
        }

        fn plan(&mut self, cap: Option<usize>) -> super::WatchPlan {
            let internal = self.internal_dir();
            let root = self.root.clone();
            compute_watched_dirs_timed(
                &self.conn,
                &self.cache,
                &root,
                &internal.clone().into(),
                cap,
            )
        }

        /// Gives `rel` (repo-root-relative, leading `/`) a metarecord carrying
        /// `mfr_watch_exceeded = value`, as the daemon or the user would.
        fn mark_exceeded(&mut self, rel: &str, value: bool) {
            let parent_rel = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let parent = self
                .cache
                .resolve_path(&self.conn, "mfr_path", parent_rel)
                .unwrap()
                .expect("parent tracked");
            let name = rel.rsplit('/').next().unwrap().to_string();
            let mut w = Writer::begin(&mut self.conn, None).unwrap();
            let created = w
                .create_metarecord(vec![
                    Field::new(
                        "mfr_path",
                        Value::TreeRef { parent: Some(parent), name: name.as_str().into() },
                    ),
                    Field::new("mfr_type", Value::String("dir".into())),
                ])
                .unwrap();
            w.set_field(created.uuid, super::eligibility::WATCH_EXCEEDED, Value::Bool(value))
                .unwrap();
            w.commit().unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Restore perms so an unreadable test dir can be removed.
            #[cfg(unix)]
            for entry in walk_all(&self.root) {
                if let Ok(md) = std::fs::symlink_metadata(&entry) {
                    if md.is_dir() {
                        use std::os::unix::fs::PermissionsExt;
                        let mut p = md.permissions();
                        p.set_mode(0o755);
                        let _ = std::fs::set_permissions(&entry, p);
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    fn walk_all(root: &Path) -> Vec<PathBuf> {
        let mut out = vec![root.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(root) {
            for e in entries.flatten() {
                let p = e.path();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    out.extend(walk_all(&p));
                }
            }
        }
        out
    }

    #[test]
    fn test_nothing_watched_when_root_mf_watch_false() {
        let mut fx = Fixture::new(false);
        std::fs::create_dir_all(fx.root.join("a/b")).unwrap();
        assert!(fx.watched().is_empty(), "a fresh repo (mf_watch=false) watches nothing");
    }

    #[test]
    fn test_watches_only_eligible_directories() {
        let mut fx = Fixture::new(true);
        std::fs::create_dir_all(fx.root.join("a/b")).unwrap();
        std::fs::create_dir_all(fx.root.join("c")).unwrap();
        std::fs::write(fx.root.join("f.txt"), b"x").unwrap();

        let watched = fx.watched();
        let expect: HashSet<PathBuf> = ["", "a", "a/b", "c"]
            .iter()
            .map(|p| if p.is_empty() { fx.root.clone() } else { fx.root.join(p) })
            .collect();
        assert_eq!(watched, expect, "watch every directory (root incl.), no files");
    }

    #[test]
    #[cfg(unix)]
    fn test_symlinked_directory_is_not_followed() {
        let mut fx = Fixture::new(true);
        std::fs::create_dir_all(fx.root.join("real")).unwrap();
        // A symlink pointing at an unreadable directory outside the repo — the
        // Wine `z: -> /` case. It must be neither watched nor followed, and must
        // not raise an error.
        let outside = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("metafolder_out_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fx.root.join("link")).unwrap();

        let watched = fx.watched();
        assert!(watched.contains(&fx.root.join("real")), "the real directory is watched");
        assert!(
            !watched.contains(&fx.root.join("link")),
            "the symlink is not watched (not followed)"
        );
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    #[cfg(unix)]
    fn test_unreadable_directory_does_not_abort_the_walk() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new(true);
        std::fs::create_dir_all(fx.root.join("ok")).unwrap();
        let locked = fx.root.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        let mut perm = std::fs::metadata(&locked).unwrap().permissions();
        perm.set_mode(0o000);
        std::fs::set_permissions(&locked, perm).unwrap();

        // Must not panic; the readable sibling is still returned even though the
        // locked directory cannot be descended into.
        let watched = fx.watched();
        assert!(watched.contains(&fx.root.join("ok")), "the readable sibling is watched");
        assert!(
            !watched.contains(&locked.join("inner")),
            "the unreadable directory's contents are not reached"
        );
    }

    #[test]
    fn test_internal_dir_is_never_watched() {
        let mut fx = Fixture::new(true);
        std::fs::create_dir_all(fx.internal_dir().join("sub")).unwrap();
        std::fs::create_dir_all(fx.root.join("data")).unwrap();

        let watched = fx.watched();
        assert!(watched.contains(&fx.root.join("data")));
        assert!(
            !watched.contains(&fx.internal_dir()),
            ".metafolder/internal/ is always excluded from watching"
        );
    }

    // ── The kernel's watch budget ─────────────────────────────────────────────

    fn enospc() -> notify::Error {
        notify::Error::io(std::io::Error::from_raw_os_error(28))
    }

    #[test]
    fn test_running_out_of_watches_is_recognised_for_what_it_is() {
        // inotify holds one watch per *directory* and the budget is per user,
        // shared with every other program that watches files. Exhausting it is
        // not "a directory could not be watched": it is the whole rest of the
        // tree going unwatched, and it has a name and a remedy.
        assert!(is_watch_budget_exhausted(&enospc()));
        assert!(!is_watch_budget_exhausted(&notify::Error::io(
            std::io::Error::from_raw_os_error(13) // EACCES: one unreadable directory
        )));
    }

    #[test]
    fn test_the_budget_report_names_the_limit_and_what_it_cost() {
        // One line, not one per directory: a placement that fails at scale
        // fails thousands of times, and the diagnostics ring holds 500 entries
        // — the message that matters would be evicted by its own repetitions.
        let report = budget_report(18_000, 6_000).expect("exhaustion must be reported");
        assert!(report.contains("18000"), "how many directories went unwatched: {report}");
        assert!(report.contains("6000"), "how many are watched: {report}");
        assert!(
            report.contains("fs.inotify.max_user_watches"),
            "the remedy must be named: {report}"
        );
    }

    #[test]
    fn test_no_report_when_every_directory_was_watched() {
        assert_eq!(budget_report(0, 6_000), None);
    }

    #[test]
    fn test_the_share_is_a_percentage_of_the_kernel_limit() {
        // The daemon spends a share of `fs.inotify.max_user_watches` and leaves
        // the rest to other programs — a ceiling it imposes on itself, since
        // there is no way to reserve anything.
        assert_eq!(budget_cap(Some(524_288), 50), Some(262_144));
        assert_eq!(budget_cap(Some(8_192), 50), Some(4_096));
        assert_eq!(budget_cap(Some(1_000), 100), Some(1_000));
    }

    #[test]
    fn test_a_share_of_zero_still_leaves_room_to_watch_the_root() {
        // 0% is the reading of "spend nothing", but a repository that watches
        // literally nothing is indistinguishable from a broken one. One watch
        // is the floor.
        assert_eq!(budget_cap(Some(524_288), 0), Some(1));
    }

    #[test]
    fn test_no_limit_means_no_cap() {
        // Where the limit cannot be read — every backend that is not inotify,
        // and a Linux without /proc — nothing is capped.
        assert_eq!(budget_cap(None, 50), None);
    }

    // ── The watch budget ──────────────────────────────────────────────────────

    /// Creates `count` directories directly under the root, named so the walk
    /// order is stable enough to reason about.
    fn dirs(f: &Fixture, count: usize) {
        for i in 0..count {
            std::fs::create_dir_all(f.root.join(format!("d{i:03}"))).unwrap();
        }
    }

    #[test]
    fn test_the_cap_bounds_the_watches_and_names_what_it_dropped() {
        // One inotify watch per directory, and the daemon spends only its share
        // of the kernel's budget. What it cannot afford is not silently missing:
        // it comes back as a frontier to record, so the choice survives the
        // session.
        let f = Fixture::new(true);
        dirs(&f, 10);
        let mut f = f;

        let plan = f.plan(Some(4));
        assert_eq!(plan.dirs.len(), 4, "the cap is the cap (root included)");
        assert_eq!(plan.frontier.len(), 7, "every directory it could not take is named");
        assert!(plan.dirs.contains(&f.root), "the root is watched first");
    }

    #[test]
    fn test_no_cap_watches_everything() {
        let f = Fixture::new(true);
        dirs(&f, 10);
        let mut f = f;
        let plan = f.plan(None);
        assert_eq!(plan.dirs.len(), 11, "root + 10");
        assert!(plan.frontier.is_empty());
    }

    #[test]
    fn test_an_excluded_directory_and_its_subtree_go_unwatched() {
        // The field is inherited like `mf_watch`: excluding a directory excludes
        // what is under it, which is what lets a user free a whole folder's
        // worth of watches in one write.
        let f = Fixture::new(true);
        std::fs::create_dir_all(f.root.join("big/inner/deep")).unwrap();
        std::fs::create_dir_all(f.root.join("small")).unwrap();
        let mut f = f;
        f.mark_exceeded("/big", true);

        let watched = f.watched();
        assert!(watched.contains(&f.root.join("small")), "the rest is untouched");
        assert!(!watched.contains(&f.root.join("big")), "the excluded directory");
        assert!(!watched.contains(&f.root.join("big/inner")), "and everything under it");
        assert!(!watched.contains(&f.root.join("big/inner/deep")));
    }

    #[test]
    fn test_an_override_below_an_excluded_subtree_is_watched_again() {
        // Nearest ancestor decides, a direct value overrides — the same rule as
        // `mf_watch`. This is how a user keeps one directory live inside a
        // subtree they have otherwise given up on.
        let f = Fixture::new(true);
        std::fs::create_dir_all(f.root.join("big/inner/deep")).unwrap();
        let mut f = f;
        f.mark_exceeded("/big", true);
        f.mark_exceeded("/big/inner", false);

        let watched = f.watched();
        assert!(!watched.contains(&f.root.join("big")), "still excluded");
        assert!(watched.contains(&f.root.join("big/inner")), "the override is watched");
        assert!(
            watched.contains(&f.root.join("big/inner/deep")),
            "and inheritance resumes below it"
        );
    }

    // ── Inside uncovered mounts only ─────────────────────────────────────────

    #[test]
    fn test_inside_uncovered_mounts_only_what_is_in_them_is_watched() {
        let f = Fixture::new(true);
        std::fs::create_dir_all(f.root.join("enc/inner")).unwrap();
        std::fs::create_dir_all(f.root.join("plain/sub")).unwrap();
        let want: HashSet<PathBuf> = [f.root.join("enc"), f.root.join("enc/inner")].into();
        assert_eq!(f.watched_within(&["enc"]), want);
        assert_eq!(f.watched_within(&[]), HashSet::new(), "nothing uncovered, nothing watched");
    }

    #[test]
    fn test_an_uncovered_mount_the_walk_would_not_reach_is_not_watched() {
        // The repository watched nowhere: the mount is not watched either.
        let f = Fixture::new(false);
        std::fs::create_dir_all(f.root.join("enc/inner")).unwrap();
        assert_eq!(f.watched_within(&["enc"]), HashSet::new());
    }

    #[test]
    fn test_an_uncovered_mount_in_an_excluded_subtree_follows_the_exclusion() {
        let mut f = Fixture::new(true);
        std::fs::create_dir_all(f.root.join("big/enc/inner")).unwrap();
        f.mark_exceeded("/big", true);
        assert_eq!(f.watched_within(&["big/enc"]), HashSet::new());
        // An override on it brings it back, as the whole walk would.
        f.mark_exceeded("/big/enc", false);
        let want: HashSet<PathBuf> = [f.root.join("big/enc"), f.root.join("big/enc/inner")].into();
        assert_eq!(f.watched_within(&["big/enc"]), want);
    }

    /// notify flags a lost stretch of events with `Rescan` — inotify's queue
    /// overflowing, `ReadDirectoryChangesW`'s buffer — and names no path: no
    /// event comes of it, but the gap is announced, never swallowed, with
    /// what closes it (doc "Watch sources and regimes").
    #[test]
    fn test_a_rescan_is_announced_never_swallowed() {
        use notify::event::{EventKind, Flag};
        let repo = uuid::Uuid::new_v4();
        let root = PathBuf::from("/r");
        let internal = crate::untracked::Untracked::new(root.join(".metafolder/internal"));
        let mut renames = crate::watcher::UntrackedRenames::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let event = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        deliver(Ok(event), &root, &internal, repo, &mut renames, &tx);

        assert!(rx.try_recv().is_err(), "no event comes of it");
        let said: Vec<_> = crate::diagnostics::read(0, usize::MAX)
            .entries
            .into_iter()
            .filter(|d| d.repo.as_deref() == Some(repo.as_simple().to_string().as_str()))
            .collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].level, crate::diagnostics::Level::Error);
        assert!(said[0].message.contains("mf reconcile"), "{}", said[0].message);
    }
}
