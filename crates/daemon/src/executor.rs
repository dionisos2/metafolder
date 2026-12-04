//! Pending-event executor (doc "Event batching"): the watcher
//! buffers raw filesystem events in memory; after a quiet period the executor
//! compacts them, groups them by resulting operation type (one write per
//! group), and applies the event semantics to the data tables through the
//! logged write flow.
//!
//! The buffer is deliberately *not* persisted. It used to be, so that a crash
//! would lose no event — but a daemon that is down misses every event anyway,
//! and closing that gap needs a reconcile, which closes this one too. Paid for,
//! the persistence cost a transaction on the watcher's hot path and let a batch
//! the executor could not apply survive a restart, wedging tracking for good;
//! it needed a failure budget of its own to be survivable.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use uuid::Uuid;

use metafolder_core::metarecord::{Field, TreeName, Value};
use metafolder_core::sync::MutexExt;

use crate::eligibility::WatchRules;
use crate::forest::Forest;
use crate::fs_meta;
use crate::log::{self, OpType, Writer};
use crate::relpath::RelPath;
use crate::state::RepoState;
use crate::store::Rows;

/// A raw filesystem event, as enqueued by the watcher. Paths are
/// repo-root-relative with a leading `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    Create(RelPath),
    Remove(RelPath),
    /// Correlated rename: both paths are inside the repository.
    Rename(RelPath, RelPath),
    /// The file definitively left the repository.
    RenameFrom(RelPath),
    /// The file arrived from outside the repository.
    RenameTo(RelPath),
    ModifyData(RelPath),
    ModifyMeta(RelPath),
    /// Made by compaction only: a path created, then renamed (to the second
    /// path), within the window. Applied as a creation at the second path —
    /// unless a reconcile recorded the first meanwhile, whose record then
    /// moves (doc "Event batching").
    CreatedThenRenamed(RelPath, RelPath),
    /// Made by compaction only: a path created (at this path), then removed,
    /// within the window. Settled before the flush applies anything
    /// ([`settle_removed_creations`]): dropped, unless a reconcile recorded
    /// the path meanwhile, when it is that record's removal.
    CreatedThenRemoved(RelPath),
}

/// Buffers one event for `repo`. `tracker` is the rename correlation cookie
/// (notify's inotify cookie) for `RenameFrom`/`RenameTo` events, used by
/// [`correlate_renames`] to fuse a split rename; `None` for everything else.
pub fn enqueue(repo: &RepoState, ev: FsEvent, tracker: Option<i64>) {
    repo.pending.lock_recover().push((ev, tracker));
}

/// Buffers a whole batch at once — what the watcher's ingest thread hands over.
pub fn enqueue_all(repo: &RepoState, events: Vec<(FsEvent, Option<i64>)>) {
    repo.pending.lock_recover().extend(events);
}

/// How many events are waiting to be applied. Exact and lock-free with respect
/// to the database connection, which is what lets `GET /watch` answer while a
/// flush holds it.
pub fn pending_count(repo: &RepoState) -> usize {
    repo.pending.lock_recover().len()
}

/// Takes the buffer for a flush — all of it but the events of a held path
/// (doc "Running a sync"), which stay, in order, until released; so does the
/// other half of a held rename, which could not be fused back otherwise.
/// Events buffered while the flush runs land in the buffer and are picked up
/// by the next round.
fn take_pending(repo: &RepoState) -> Vec<(FsEvent, Option<i64>)> {
    let held = repo.held_paths();
    let mut pending = repo.pending.lock_recover();
    if held.is_empty() {
        return std::mem::take(&mut *pending);
    }
    let held: HashSet<RelPath> = held.into_iter().collect();
    let touches = |ev: &FsEvent| {
        crate::watch_activity::event_paths(ev).into_iter().any(|p| {
            std::iter::successors(Some(p.clone()), |a| (!a.is_root()).then(|| a.parent()))
                .any(|a| held.contains(&a))
        })
    };
    let cookies: HashSet<i64> =
        pending.iter().filter(|(ev, _)| touches(ev)).filter_map(|(_, c)| *c).collect();
    let (kept, taken): (Vec<_>, Vec<_>) = std::mem::take(&mut *pending)
        .into_iter()
        .partition(|(ev, c)| touches(ev) || c.is_some_and(|c| cookies.contains(&c)));
    *pending = kept;
    taken
}

/// Puts a batch back at the head of the buffer, in order, after a flush that
/// did not apply it — a failure to be retried, or a stop the user asked for.
fn return_pending(repo: &RepoState, events: Vec<(FsEvent, Option<i64>)>) {
    let mut pending = repo.pending.lock_recover();
    pending.splice(0..0, events);
}

/// Fuses a rename that the notify backend delivered as separate
/// `RenameFrom`/`RenameTo` events (its From/To correlation can fail under load)
/// back into a single [`FsEvent::Rename`], by pairing events that carry the
/// same non-null inotify cookie. Without this, an intra-tree rename would
/// degrade into a delete + arrival (two writes, and the metarecord orphaned
/// until an `mf orphan relink`). Events without a
/// cookie, and genuine one-sided renames (a file that left or entered the
/// repository, with no matching cookie), are left untouched.
fn correlate_renames(events: Vec<(FsEvent, Option<i64>)>) -> Vec<FsEvent> {
    let mut slots: Vec<Option<(FsEvent, Option<i64>)>> = events.into_iter().map(Some).collect();
    // Departures still looking for their other half, per cookie, most recent
    // last. Scanning backwards for one instead is quadratic in the batch, and
    // the worst case is the ordinary one: files moved in from *outside* the
    // repository carry a cookie whose `RenameFrom` will never be in the batch,
    // so every one of them walks the whole batch to find nothing.
    let mut waiting: HashMap<i64, Vec<usize>> = HashMap::new();
    for i in 0..slots.len() {
        match &slots[i] {
            Some((FsEvent::RenameFrom(_), Some(cookie))) => {
                waiting.entry(*cookie).or_default().push(i);
                continue;
            }
            Some((FsEvent::RenameTo(_), Some(_))) => {}
            _ => continue,
        }
        let (to_path, cookie) = match &slots[i] {
            Some((FsEvent::RenameTo(b), Some(cookie))) => (b.clone(), *cookie),
            _ => unreachable!("filtered to a cookied RenameTo above"),
        };
        // The most recent earlier RenameFrom sharing this cookie is the source
        // (inotify cookies are unique per rename); taking it removes it from
        // the waiting set, so it pairs at most once.
        let Some(j) = waiting.get_mut(&cookie).and_then(Vec::pop) else { continue };
        let from_path = match slots[j].take() {
            Some((FsEvent::RenameFrom(a), _)) => a,
            _ => unreachable!("only unpaired RenameFrom events are registered"),
        };
        slots[i] = Some((FsEvent::Rename(from_path, to_path), None));
    }
    slots.into_iter().flatten().map(|(ev, _)| ev).collect()
}

/// Compaction rules of doc "Event batching": redundant sequences within the
/// batching window are simplified before any database write.
///
/// Each rule looks for the *last* live earlier event matching a path in a
/// particular role (a `Create`'s path, a `Rename`'s to-path, a `RenameFrom`/
/// `RenameTo`'s path, a `Modify`'s path). Instead of an O(n²) `rposition` scan
/// per event, we keep one `path -> {live indices}` set per role: the set's max
/// is exactly that "last matching", and every null-out / in-place rewrite / push
/// updates the sets so lookups stay O(log n). Validated to match the former
/// linear-scan implementation byte-for-byte by the `compact_matches_reference`
/// fuzz test.
fn compact(events: Vec<FsEvent>) -> Vec<FsEvent> {
    use std::collections::{BTreeSet, HashMap};

    /// Highest live index registered for `key`, or `None` (the `find_last`).
    fn last(map: &HashMap<RelPath, BTreeSet<usize>>, key: &RelPath) -> Option<usize> {
        map.get(key).and_then(|s| s.last().copied())
    }
    fn insert(map: &mut HashMap<RelPath, BTreeSet<usize>>, key: &RelPath, i: usize) {
        map.entry(key.clone()).or_default().insert(i);
    }
    fn unregister(map: &mut HashMap<RelPath, BTreeSet<usize>>, key: &RelPath, i: usize) {
        if let Some(s) = map.get_mut(key) {
            s.remove(&i);
        }
    }
    fn any(map: &HashMap<RelPath, BTreeSet<usize>>, key: &RelPath) -> bool {
        map.get(key).is_some_and(|s| !s.is_empty())
    }

    let mut out: Vec<Option<FsEvent>> = Vec::with_capacity(events.len());
    // One live-index set per lookup role (keyed by the path that role uses).
    let mut create: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    let mut rename_from: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    let mut rename_to: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    let mut rename_by_to: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    // Renames indexed by their *source*, to spot the collapse that would create
    // a cycle (see the chain branch below).
    let mut rename_by_from: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    let mut modify_data: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();
    let mut modify_meta: HashMap<RelPath, BTreeSet<usize>> = HashMap::new();

    for ev in events {
        match ev {
            FsEvent::Remove(p) => {
                // Create A, Remove A → a mark at A that the flush drops unless
                // a reconcile recorded A meanwhile. (Remove is never looked
                // up, so when it survives it needs no index.)
                if let Some(i) = last(&create, &p) {
                    out[i] = Some(match out[i].take() {
                        Some(FsEvent::CreatedThenRenamed(first, _)) => {
                            FsEvent::CreatedThenRemoved(first)
                        }
                        _ => FsEvent::CreatedThenRemoved(p.clone()),
                    });
                    unregister(&mut create, &p, i);
                } else {
                    out.push(Some(FsEvent::Remove(p)));
                }
            }
            FsEvent::Rename(a, b) => {
                // The notify backend emits Rename(From) + Rename(To) and then the
                // correlated Rename(Both) for the same move: the one-sided pair is
                // absorbed by the Both event.
                if let Some(i) = last(&rename_from, &a) {
                    out[i] = None;
                    unregister(&mut rename_from, &a, i);
                }
                if let Some(i) = last(&rename_to, &b) {
                    out[i] = None;
                    unregister(&mut rename_to, &b, i);
                }
                if let Some(i) = last(&create, &a) {
                    // Create A, Rename A→B → a creation at B that remembers A:
                    // a reconcile may have recorded A meanwhile, and that
                    // record must move rather than be left behind.
                    out[i] = Some(match out[i].take() {
                        Some(FsEvent::CreatedThenRenamed(first, _)) => {
                            FsEvent::CreatedThenRenamed(first, b.clone())
                        }
                        _ => FsEvent::CreatedThenRenamed(a.clone(), b.clone()),
                    });
                    unregister(&mut create, &a, i);
                    insert(&mut create, &b, i);
                } else if let Some(i) = last(&rename_by_to, &a)
                    .filter(|&i| last(&rename_by_from, &b).is_none_or(|j| j <= i))
                {
                    // Rename X→A, Rename A→B → Rename X→B.
                    //
                    // Not when B is the source of a rename that has not been
                    // applied yet (a later index): collapsing would hoist the
                    // arrival at B in front of B's own departure, and the two
                    // renames would form a cycle — the swap `a→tmp, b→a, tmp→b`
                    // becomes `a→b, b→a`, which no sequential order can honour
                    // (one metarecord per tree position). Keeping the hop
                    // through the intermediate path costs one extra `file_moved`
                    // and breaks the cycle, exactly as it did on disk.
                    let Some(FsEvent::Rename(x, _)) = out[i].clone() else { unreachable!() };
                    out[i] = Some(FsEvent::Rename(x, b.clone()));
                    unregister(&mut rename_by_to, &a, i);
                    insert(&mut rename_by_to, &b, i);
                } else {
                    insert(&mut rename_by_to, &b, out.len());
                    insert(&mut rename_by_from, &a, out.len());
                    out.push(Some(FsEvent::Rename(a, b)));
                }
            }
            FsEvent::ModifyData(p) => {
                // Create A, Modify A → Create A; Modify ×N → one Modify.
                if !(any(&create, &p) || any(&modify_data, &p)) {
                    insert(&mut modify_data, &p, out.len());
                    out.push(Some(FsEvent::ModifyData(p)));
                }
            }
            FsEvent::ModifyMeta(p) => {
                if !(any(&create, &p) || any(&modify_meta, &p)) {
                    insert(&mut modify_meta, &p, out.len());
                    out.push(Some(FsEvent::ModifyMeta(p)));
                }
            }
            FsEvent::Create(p) => {
                insert(&mut create, &p, out.len());
                out.push(Some(FsEvent::Create(p)));
            }
            FsEvent::RenameFrom(p) => {
                insert(&mut rename_from, &p, out.len());
                out.push(Some(FsEvent::RenameFrom(p)));
            }
            FsEvent::RenameTo(p) => {
                insert(&mut rename_to, &p, out.len());
                out.push(Some(FsEvent::RenameTo(p)));
            }
            // Only compaction makes one; met again (a batch put back after a
            // failed flush is compacted anew from its raw events), it stays a
            // creation at its second path.
            FsEvent::CreatedThenRenamed(first, now) => {
                insert(&mut create, &now, out.len());
                out.push(Some(FsEvent::CreatedThenRenamed(first, now)));
            }
            ev @ FsEvent::CreatedThenRemoved(_) => out.push(Some(ev)),
        }
    }
    out.into_iter().flatten().collect()
}

/// Settles the [`FsEvent::CreatedThenRemoved`] marks of a compacted batch,
/// against the store as it was before the batch: a path tracked there and
/// gone from disk is a reconcile's record of a file created and removed
/// within the window, removed as such; any other mark goes. A file created
/// and deleted at once (a temporary file) thus costs one lookup, and no
/// event.
fn settle_removed_creations(
    store: &dyn Rows,
    cache: &Forest,
    root: &Path,
    events: Vec<FsEvent>,
) -> Result<Vec<FsEvent>> {
    let mut out = Vec::with_capacity(events.len());
    for ev in events {
        match ev {
            FsEvent::CreatedThenRemoved(p) => {
                if std::fs::symlink_metadata(p.to_abs(root)).is_err()
                    && cache.resolve_rel(store, "mfr_path", &p)?.is_some()
                {
                    out.push(FsEvent::Remove(p));
                }
            }
            ev => out.push(ev),
        }
    }
    Ok(out)
}

/// Groups for write splitting; each group becomes one write. Note:
/// arrivals (`Rename(To)`) form their own group because their resulting op
/// type (create vs file_moved) is only known per file at apply time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupKind {
    Create,
    Delete,
    Move,
    Modify,
    Arrival,
}

fn group_kind(ev: &FsEvent) -> GroupKind {
    match ev {
        // A creation still, whatever the reconcile did: grouped with them.
        FsEvent::Create(_) | FsEvent::CreatedThenRenamed(_, _) => GroupKind::Create,
        FsEvent::Remove(_) | FsEvent::RenameFrom(_) | FsEvent::CreatedThenRemoved(_) => {
            GroupKind::Delete
        }
        FsEvent::Rename(_, _) => GroupKind::Move,
        FsEvent::ModifyData(_) | FsEvent::ModifyMeta(_) => GroupKind::Modify,
        FsEvent::RenameTo(_) => GroupKind::Arrival,
    }
}

/// Splits a compacted batch into writes of one kind each (doc "Event
/// batching", step 3), applied in order.
///
/// An event joins the latest write of its kind that it can be moved in front
/// of: one that no event of a later write shares a path with — the same path,
/// or one above or below it. Unrelated events of a kind share a write, as
/// before; related ones keep their order on disk. Pulled into the first write
/// of its kind, the second removal of `rm a; mv b a; rm a` ran before the
/// move, which then left `b` tracked at `/a`, where nothing is.
fn group(events: Vec<FsEvent>) -> Vec<(GroupKind, Vec<FsEvent>)> {
    /// One write being built, and what its events touch: their paths, and
    /// every ancestor of them — so "shares a path" is two set lookups.
    struct Write {
        kind: GroupKind,
        events: Vec<FsEvent>,
        paths: HashSet<RelPath>,
        above: HashSet<RelPath>,
    }
    impl Write {
        fn shares_a_path(&self, paths: &[&RelPath]) -> bool {
            paths.iter().any(|p| {
                // `p` is touched, or lies above something touched…
                self.above.contains(*p)
                    // …or lies below something touched.
                    || std::iter::successors(Some(p.parent()), |a| {
                        (!a.is_root()).then(|| a.parent())
                    })
                    .any(|a| self.paths.contains(&a))
            })
        }
        fn add(&mut self, ev: FsEvent) {
            for p in crate::watch_activity::event_paths(&ev) {
                self.paths.insert(p.clone());
                let mut cur = p.clone();
                loop {
                    self.above.insert(cur.clone());
                    if cur.is_root() {
                        break;
                    }
                    cur = cur.parent();
                }
            }
            self.events.push(ev);
        }
    }

    let mut writes: Vec<Write> = Vec::new();
    for ev in events {
        let kind = group_kind(&ev);
        let paths = crate::watch_activity::event_paths(&ev);
        // From the last write back, as long as the event may move in front of
        // the writes it passes.
        let mut target = None;
        for (i, write) in writes.iter().enumerate().rev() {
            if write.kind == kind {
                target = Some(i);
                break;
            }
            if write.shares_a_path(&paths) {
                break;
            }
        }
        match target {
            Some(i) => writes[i].add(ev),
            None => {
                let mut write = Write {
                    kind,
                    events: Vec::new(),
                    paths: HashSet::new(),
                    above: HashSet::new(),
                };
                write.add(ev);
                writes.push(write);
            }
        }
    }
    writes.into_iter().map(|w| (w.kind, w.events)).collect()
}

#[derive(Debug, Default)]
pub struct FlushStats {
    pub events: usize,
    pub revisions: usize,
    /// The flush was stopped at the user's request: the group it was applying
    /// was abandoned, the buffer was left in place, and ingestion is now paused
    /// (doc "Pausing the watcher").
    pub cancelled: bool,
}

/// The error a flush unwinds with when it observes a cancellation request.
/// Carried through `anyhow` and recognised by downcast, so every `?` on the
/// way out abandons the group's transaction exactly as a failure would — but
/// the outcome is a pause, not a failure.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("flush cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Whether an error is the cancellation marker.
fn is_cancelled(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Cancelled>().is_some()
}

/// Processes the whole pending buffer: compaction, grouping, application.
///
/// On failure — or on a stop the user asked for — the batch goes back into the
/// buffer to be retried. It needs no escape hatch: the buffer is in memory, so
/// a batch that can never be applied dies with the daemon rather than wedging
/// tracking across restarts.
pub fn flush_pending(repo: &RepoState) -> Result<FlushStats> {
    flush_pending_reported(repo, &|_| {})
}

/// [`flush_pending`], reporting its progress to `report`.
///
/// A flush at runtime applies the handful of events of one quiet period and
/// has nobody watching. A flush that has fallen behind — a directory of a
/// hundred thousand files arriving at once, or a resume after a long pause —
/// is a different animal: it can take minutes, and its size cannot be guessed
/// from outside. It says how much it has to do and how far it has got
/// (doc "The daemon's startup report").
pub fn flush_pending_reported(repo: &RepoState, report: FlushReport) -> Result<FlushStats> {
    flush_pending_once(repo, report)
}

/// What a flush is doing, for whoever is watching it happen.
///
/// Borrowed rather than owned: a report fires per event *and per scanned
/// directory entry*, and the sink usually throttles them away — formatting a
/// path that is about to be dropped would cost more than the reporting is
/// worth. Deciding what to print, and how often, is the sink's job.
#[derive(Debug)]
pub enum FlushProgress<'a> {
    /// The buffer as read from the database, before compaction.
    Buffered(usize),
    /// What compaction left to apply.
    Compacted(usize),
    /// About to apply event `index` (1-based) of `total`.
    Applying { index: usize, total: usize, event: &'a FsEvent },
    /// Entries ingested so far under a directory that arrived whole. One event
    /// can hide an arbitrarily large subtree — a pasted or moved-in directory
    /// arrives as a single `Create` and its whole content rides on it — so the
    /// event counter alone can sit still for minutes.
    Scanning { dir: &'a RelPath, ingested: usize },
    /// The step of the current event that is about to run. Applying one event
    /// is a handful of steps of very different cost — an ancestor walk, a path
    /// resolution, a fingerprint search, a cascade — and naming the event alone
    /// does not say which of them is the slow one.
    Step { name: &'static str },
    /// Event `index` of `total` is done, and took `elapsed`.
    Applied { index: usize, total: usize, elapsed: std::time::Duration },
}

/// Where a flush reports its progress.
pub type FlushReport<'a> = &'a dyn Fn(FlushProgress<'_>);

/// A one-line description of an event, for a progress line.
pub fn describe(ev: &FsEvent) -> String {
    match ev {
        FsEvent::Create(p) => format!("create {}", p.display()),
        FsEvent::Remove(p) => format!("remove {}", p.display()),
        FsEvent::CreatedThenRemoved(p) => format!("created and removed {}", p.display()),
        FsEvent::Rename(a, b) => format!("rename {} -> {}", a.display(), b.display()),
        FsEvent::CreatedThenRenamed(a, b) => {
            format!("create {} (as {})", b.display(), a.display())
        }
        FsEvent::RenameFrom(p) => format!("moved away {}", p.display()),
        FsEvent::RenameTo(p) => format!("arrived {}", p.display()),
        FsEvent::ModifyData(p) => format!("modified {}", p.display()),
        FsEvent::ModifyMeta(p) => format!("touched {}", p.display()),
    }
}

/// How many events a summary line names before it starts counting. Enough to
/// recognise what happened ("my editor saved, twice"), short enough that a
/// mass arrival does not push a screenful into the message panel.
const SUMMARY_EVENTS: usize = 3;

/// The one line a flush leaves in the diagnostics feed — and so in the GUI's
/// message panel (doc "Event batching").
///
/// A flush runs because the watcher saw something, never on a timer, but the
/// events it saw may all be about ignored paths: from outside, that flush is
/// indistinguishable from one that happened for no reason. So the line says
/// what it saw, what it wrote, and how much of it was ignored.
///
/// `listed` is the first [`SUMMARY_EVENTS`] events as [`describe`]d them;
/// `total` is how many there were.
fn flush_summary(
    who: &str,
    total: usize,
    listed: &[String],
    revisions: usize,
    ignored: usize,
    elapsed: std::time::Duration,
) -> String {
    let plural = |n: usize, word: &str| {
        if n == 1 {
            format!("{n} {word}")
        } else {
            format!("{n} {word}s")
        }
    };
    let wrote = match revisions {
        0 => "nothing written".to_string(),
        n => plural(n, "write"),
    };
    let ignored = if ignored > 0 { format!(" ({ignored} ignored)") } else { String::new() };
    let mut events = listed.join(", ");
    if total > listed.len() {
        events.push_str(&format!(" (+{} more)", total - listed.len()));
    }
    format!(
        "flush on {who}: {} in {} ms -> {wrote}{ignored}; {events}",
        plural(total, "event"),
        elapsed.as_millis(),
    )
}

fn flush_pending_once(repo: &RepoState, report: FlushReport) -> Result<FlushStats> {
    // While a coordinated revert holds the lock, watcher events accumulate but
    // are not committed; they are replayed once the lock is released (doc
    // "Filesystem coordination").
    if repo.is_revert_locked() {
        return Ok(FlushStats::default());
    }
    // Ingestion paused (doc "Pausing the watcher"): the watcher
    // keeps buffering, nothing is applied until a resume.
    if repo.is_ingestion_paused() {
        return Ok(FlushStats::default());
    }
    // The root is gone (doc "When the root moves"): what the buffer holds is
    // named under a root that is not there, and every path would read as a
    // deletion. Dropped — a reconcile after the load at the new root is the
    // word on what changed meanwhile.
    if !repo.root_present() {
        drop(take_pending(repo));
        return Ok(FlushStats::default());
    }
    // Timed from here, waiting for the connection included: what the summary
    // line reports is how long the flush took, not how long it worked.
    let started = std::time::Instant::now();
    // A flush is not served over HTTP, so it names itself: it is the operation
    // most likely to be *holding* the repository when a query complains about
    // waiting for it (doc "Slow log").
    let _timed = metafolder_core::slowlog::begin(repo.slowlog.clone(), "watcher.flush");
    let mut conn = metafolder_core::slowlog::timed("wait:conn", || repo.conn.lock_recover());
    // Asked again with the store in hand: a `revert/start` takes the lock
    // under the store, and may have come in while this flush waited for it.
    if repo.is_revert_locked() {
        return Ok(FlushStats::default());
    }
    let cache = repo.tree();

    // Taken whole: whatever the watcher buffers while this flush runs lands in
    // the now-empty buffer and is picked up by the next round. On any path that
    // does not apply the batch, it goes back (`return_pending`).
    // Read *before* draining: every touching batch counted here is already in
    // the buffer, hence in this flush (doc "Event batching").
    let touch_mark = repo.rules_touch_mark();
    let taken = take_pending(repo);
    if taken.is_empty() {
        return Ok(FlushStats { events: 0, revisions: 0, cancelled: false });
    }
    report(FlushProgress::Buffered(taken.len()));
    metafolder_core::slowlog::note("buffered", taken.len().to_string());
    let events = metafolder_core::slowlog::timed("watcher.compact", || {
        compact(correlate_renames(taken.clone()))
    });
    let events = metafolder_core::slowlog::timed("watcher.pair", || {
        let events = settle_removed_creations(&*conn, &cache, &repo.config.root, events)?;
        pair_halves(&*conn, &cache, &repo.config.root, events)
    })?;
    let n_events = events.len();
    metafolder_core::slowlog::note("events", n_events.to_string());
    report(FlushProgress::Compacted(n_events));
    // Described now: the events are about to be moved into their groups, and
    // the summary is written once they have all been applied.
    let listed: Vec<String> = events.iter().take(SUMMARY_EVENTS).map(describe).collect();

    // Paths removed or renamed away with no matching arrival in this batch.
    // Either the file really left, or it moved into a directory the watcher
    // was not yet watching — `Apply::find_departed_match` tells the two apart
    // when the destination turns up in a new directory's scan. A removal
    // counts: a source that cannot pair a move reports its first half as one
    // (Windows, doc "Event semantics").
    let departed: Vec<RelPath> = events
        .iter()
        .filter_map(|ev| match ev {
            FsEvent::RenameFrom(p) | FsEvent::Remove(p) => Some(p.clone()),
            _ => None,
        })
        .collect();

    // Where the batch's whole moves land. A source that sees both sides of a
    // move into a directory created in the same batch (the fanotify broker
    // covers the whole filesystem) reports the directory's creation *and* the
    // move; the directory's scan must leave the moved path to the move, which
    // keeps its identity — ingesting it first created a second metarecord,
    // which the move then orphaned.
    let arriving: std::collections::HashSet<RelPath> = events
        .iter()
        .filter_map(|ev| match ev {
            // A folded creation may move a record too: the scan leaves it to
            // the event, which scans the path itself.
            FsEvent::Rename(_, to) | FsEvent::CreatedThenRenamed(_, to) => Some(to.clone()),
            _ => None,
        })
        .collect();

    // Both sides of the batch's whole moves: a directory among them may have
    // lost an entry whose departure was never delivered (see
    // `Apply::index_departures`).
    let moved: Vec<RelPath> = events
        .iter()
        .filter_map(|ev| match ev {
            FsEvent::Rename(from, to) => Some([from.clone(), to.clone()]),
            _ => None,
        })
        .flatten()
        .collect();

    let groups = group(events);

    // The declared-but-unmounted mount points, resolved once for the whole
    // flush: one stat pair per mount point, and none at all in the usual case
    // where the repository declares none.
    let offline = crate::mount::offline(&conn, &cache, &repo.config.root)?;

    // Observable while the events are applied (doc "Tasks"). Registered only
    // now that there is real work (non-empty events), to avoid churning the
    // registry with no-op flushes.
    let task = repo.tasks.start(crate::tasks::TaskKind::Flush);
    repo.tasks.mark_running(task);
    repo.tasks.set_progress(task, "flush", None, None);

    // The rule index as of the batch's start (doc "The watch rule index"): every eligibility
    // question of the flush is a lookup in it.
    // Handed from group to group: a group that moves a rule re-reads it, and
    // the groups after it must see where the rule went.
    let mut rules = repo.watch_rules(&conn)?;

    // Cooperative stop: the registry flag is read at every event boundary (and
    // inside the two loops one event can hide a whole tree behind — a directory
    // scan and an orphan cascade).
    // Either the task's own flag, or a pause that arrived while this flush was
    // still loading and compacting its batch — before the task existed for the
    // route to cancel. Without the second, a stop landing in that window would
    // be silently ignored, which on a huge batch is a window of seconds.
    let cancel = || repo.tasks.is_cancel_requested(task) || repo.is_ingestion_paused();

    let applying = metafolder_core::slowlog::phase("watcher.apply");
    let work = (|| -> Result<(usize, usize)> {
        let mut revisions = 0;
        let mut ignored = 0usize;
        let mut applied = 0usize;
        // The batch's groups, then — when it moved a directory — one last
        // write for the departures the source never delivered
        // (`Apply::remove_vanished_from_moved`).
        let sweep = (!moved.is_empty()).then(Vec::new);
        for (kind, group) in
            groups.into_iter().map(|(k, g)| (Some(k), g)).chain(sweep.map(|g| (None, g)))
        {
            // The filesystem's doing, not a client's (doc "Writes and
            // operations"): an arrival is a `create_metarecord` like any other,
            // so the operations have to say where they came from — the
            // watcher's context gives them its origin, under its own log context.
            let writer = repo.writer(&mut conn, log::WriteContext::Watcher)?;
            let mut apply = Apply {
                report,
                writer,
                cache: &cache,
                root: &repo.config.root,
                departed: &departed,
                moved: &moved,
                arriving: &arriving,
                offline: &offline,
                orphan_limit: repo.orphan_cascade_limit,
                repo_uuid: repo.uuid(),
                departed_index: None,
                rules: rules.clone(),
                cancel: &cancel,
                ignored: 0,
                to_hash: Vec::new(),
            };
            // What each event of the group wrote, for the activity counter.
            let mut written: Vec<(Vec<RelPath>, u64)> = Vec::new();
            for ev in group {
                apply.check_cancelled()?;
                applied += 1;
                report(FlushProgress::Applying { index: applied, total: n_events, event: &ev });
                let started = std::time::Instant::now();
                let paths: Vec<RelPath> =
                    crate::watch_activity::event_paths(&ev).into_iter().cloned().collect();
                let ops_before = apply.writer.op_count();
                apply.apply(ev)?;
                let ops = apply.writer.op_count() - ops_before;
                if ops > 0 {
                    written.push((paths, ops as u64));
                }
                report(FlushProgress::Applied {
                    index: applied,
                    total: n_events,
                    elapsed: started.elapsed(),
                });
            }
            if kind.is_none() {
                let ops_before = apply.writer.op_count();
                apply.remove_vanished_from_moved()?;
                let ops = apply.writer.op_count() - ops_before;
                if ops > 0 {
                    written.push((moved.clone(), ops as u64));
                }
            }
            let wrote = apply.writer.op_count() > 0;
            // Read before the commit moves the writer out of `apply`.
            ignored += apply.ignored;
            rules = apply.rules.clone();
            let to_hash = std::mem::take(&mut apply.to_hash);
            metafolder_core::slowlog::timed("commit", || apply.writer.commit())?;
            // Only once committed: the worker reads the stat this group wrote.
            repo.hash_queue.push(to_hash);
            if wrote {
                revisions += 1;
            }
            // Only once committed: a group that rolled back cost the log
            // nothing (doc "Watch activity").
            repo.watch_activity.lock_recover().record_operations(&written);
        }

        Ok((revisions, ignored))
    })();
    drop(applying);
    // Whatever the outcome: each group committed on its own, so a batch that
    // stopped half way still moved HEAD. The connection is still held here,
    // which is the whole point — the flush brings the index up with it rather
    // than leaving the delta to pile up for the next reader.

    match work {
        Ok((revisions, ignored)) => {
            // The batch is committed: re-read the rules at the new HEAD, and let
            // the ingest thread trust them for what this flush drained.
            match repo.watch_rules(&conn) {
                // A batch that moved a rule moved what it governs: the watch
                // set is placed again, as after a write to a rule (doc "Event
                // batching") — the arrival's watches were left to this.
                Ok(_) => {
                    if repo.rules_covered(touch_mark) {
                        repo.refresh_watches(&conn);
                    }
                }
                Err(err) => crate::diagnostics::warn_for(
                    "executor",
                    format!("could not re-read the watch rules after a flush: {err:#}"),
                    repo.uuid(),
                ),
            }
            repo.tasks.finish(task, None);
            crate::diagnostics::info_for(
                "executor",
                flush_summary(
                    &repo.name(),
                    n_events,
                    &listed,
                    revisions,
                    ignored,
                    started.elapsed(),
                ),
                repo.uuid(),
            );
            Ok(FlushStats { events: n_events, revisions, cancelled: false })
        }
        // Stopped by the user: the group in progress rolled back with its
        // writer, the batch goes back into the buffer, and ingestion stays
        // paused until a resume — without that, the next event would restart
        // the flush just stopped.
        Err(e) if is_cancelled(&e) => {
            return_pending(repo, taken);
            repo.pause_ingestion();
            repo.tasks.mark_cancelled(task);
            crate::diagnostics::warn_for(
                "executor",
                format!(
                    "flush stopped: {n_events} filesystem event(s) left buffered, \
                     ingestion paused until resumed"
                ),
                repo.uuid(),
            );
            Ok(FlushStats { events: n_events, revisions: 0, cancelled: true })
        }
        Err(e) => {
            // Retried on the next flush. Unlike the persistent buffer this
            // replaces, a batch that can never be applied no longer outlives a
            // restart, so it needs no failure budget to escape.
            return_pending(repo, taken);
            repo.tasks.fail(task, &e.to_string());
            Err(e)
        }
    }
}

/// Application context for one write (one group of events).
struct Apply<'a, 'c> {
    /// Where the subtree scan reports its progress: one event can hide an
    /// arbitrarily large tree, and the per-event counter cannot show it.
    report: FlushReport<'a>,
    writer: Writer<'c>,
    cache: &'a Forest,
    root: &'a Path,
    /// Paths renamed *out of* a watched directory in this same batch, whose
    /// destination the watcher never saw. See [`Apply::find_departed_match`].
    departed: &'a [RelPath],
    /// Both sides of this batch's whole moves: the tracked entries of a moved
    /// directory that are gone from disk are departures too. See
    /// [`Apply::index_departures`].
    moved: &'a [RelPath],
    /// Where this batch's whole moves land: a new directory's scan leaves them
    /// (and what is under them) to the move. See [`Apply::scan_dir`].
    arriving: &'a std::collections::HashSet<RelPath>,
    /// Mount points that are declared but not mounted right now: every event
    /// landing in one is dropped, because the content behind those paths is
    /// *unavailable*, not gone (doc "Offline subtrees").
    offline: &'a crate::mount::OfflineMounts,
    /// Mass-orphan circuit breaker (0 = disabled).
    orphan_limit: usize,
    /// The repository being applied to, so its diagnostics are recorded against
    /// it rather than shown in every open repository's message log.
    repo_uuid: Uuid,
    /// `departed` indexed by the stat a rename preserves, built on first use.
    /// Without it the pairing costs one stat and one database read per
    /// (arrival, departure) *pair*: a batch that both loses and gains a few
    /// hundred files then holds the connection for minutes, and every query
    /// queues behind it.
    departed_index: Option<HashMap<StatKey, Vec<Departure>>>,
    /// The rule index the flush's eligibility questions are answered from. The
    /// executor never writes a rule, but it moves paths: a move or an orphaning
    /// of a metarecord a rule depends on re-reads it from the uncommitted state
    /// ([`Apply::path_written`]), so the next event sees the rules where they
    /// now are.
    rules: Arc<WatchRules>,
    /// Cooperative stop probe (the flush task's cancellation flag). Read at
    /// every event, and inside the loops that can run long on a single event.
    cancel: &'a dyn Fn() -> bool,
    /// Paths this group turned away as ineligible. Watches are placed per
    /// *directory*, so an ignored file inside a watched one still reaches the
    /// buffer and is only filtered here — which is how a flush ends up writing
    /// nothing at all. Counted so the summary can say so.
    ignored: usize,
    /// The marked files whose content this group may have changed: handed to
    /// the hash worker once the group is committed (doc "Content hashes kept
    /// fresh").
    to_hash: Vec<Uuid>,
}

/// Which of the departures `open` (still tracked, alike to `arrival` by the
/// stat a rename keeps) the arrival is. The stat cannot tell alike files
/// apart, so the name decides — a move keeps it: the one departure of the
/// same name, else the only departure there is. Anything else is a guess,
/// and a wrong one hands a file another file's fields: no pair, the arrival
/// is tracked anew and the departures are orphaned, for `mf orphan relink`
/// to match by content.
fn pick_departure(arrival: &RelPath, open: Vec<RelPath>) -> Option<RelPath> {
    let named: Vec<&RelPath> = open.iter().filter(|from| from.name() == arrival.name()).collect();
    match (named.as_slice(), open.len()) {
        ([one], _) => Some((*one).clone()),
        ([], 1) => open.into_iter().next(),
        _ => None,
    }
}

/// A path that left in this batch, with the identity its record holds
/// (`mfr_inode`), when it holds one.
type Departure = (RelPath, Option<String>);

/// Which of the departures `open` (still tracked, alike to `arrival` by the
/// stat a move keeps) the arrival is, its identity first: the departure of the
/// arrival's own identity, when one has it. A departure of another identity is
/// another file; one with none (a record not refreshed since identities were
/// recorded, or a platform that records none) is left to the name, as
/// [`pick_departure`] does. The stat is required before the identity is
/// looked at: an inode number freed by a removal is handed out again, and a
/// new file holding it is no move (doc "Event semantics").
fn choose_departure(
    arrival: &RelPath,
    identity: Option<&str>,
    open: Vec<Departure>,
) -> Option<RelPath> {
    let open = match identity {
        Some(identity) => {
            if let Some((from, _)) = open.iter().find(|(_, id)| id.as_deref() == Some(identity)) {
                return Some(from.clone());
            }
            open.into_iter().filter(|(_, id)| id.is_none()).collect()
        }
        None => open,
    };
    pick_departure(arrival, open.into_iter().map(|(from, _)| from).collect())
}

/// The value of a `string` field among stat fields or a record's.
fn identity_of(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// A departure of the batch not paired yet: where it left, at which event,
/// and what its record says a move keeps.
struct Gone {
    index: usize,
    path: RelPath,
    key: Option<StatKey>,
    identity: Option<String>,
    /// What tells it from a new entry that took its number.
    mark: fs_meta::EntryMark,
}

/// `path` with its leading `from` replaced by `to`, when it lies at or under
/// `from`.
fn rebase(path: &RelPath, from: &RelPath, to: &RelPath) -> Option<RelPath> {
    let rest = path.components().strip_prefix(from.components())?;
    let mut components = to.components().to_vec();
    components.extend_from_slice(rest);
    Some(RelPath::from_components(components))
}

/// Where the store holds what is at `path` once the batch's `moves` so far are
/// applied: back through each move it came in by — `None` when a move took
/// away what the store holds at `path`, so whatever is there now is not it.
fn store_path(moves: &[(RelPath, RelPath)], path: &RelPath) -> Option<RelPath> {
    let mut path = path.clone();
    for (from, to) in moves.iter().rev() {
        if let Some(back) = rebase(&path, to, from) {
            path = back;
        } else if rebase(&path, from, from).is_some() {
            return None;
        }
    }
    Some(path)
}

/// Which of the departures `open` the arrival `to` (its stat fields `stat`)
/// is, as a position in `open`. Its identity first: the departure that is the
/// same entry ([`fs_meta::EntryMark::is_same_entry`]) — the same identity and
/// kind, and the same birth time when both have one, else the stat a move
/// keeps: an inode number freed by a removal is handed out again, and a new
/// file holding it is born later. A moved directory whose content changed in
/// the batch has another mtime, not another identity nor birth.
/// Then the stat, left to the name as [`pick_departure`] does, over the
/// departures not of another identity.
fn choose_gone(to: &RelPath, stat: &[Field], open: &[Gone]) -> Option<usize> {
    let of = |name: &str| stat.iter().find(|f| f.name == name).map(|f| &f.value);
    let key = stat_key(of("mfr_type"), of("mfr_size"), of("mfr_mtime"));
    let identity = identity_of(of("mfr_inode"));
    if identity.is_some() {
        let mark = fs_meta::EntryMark::of_fields(stat);
        let found = open.iter().position(|g| g.mark.is_same_entry(&mark));
        if found.is_some() {
            return found;
        }
    }
    key.as_ref()?;
    let alike: Vec<usize> = (0..open.len())
        .filter(|&k| open[k].key == key)
        .filter(|&k| identity.is_none() || open[k].identity.is_none())
        .collect();
    let from = pick_departure(to, alike.iter().map(|&k| open[k].path.clone()).collect())?;
    alike.into_iter().find(|&k| open[k].path == from)
}

/// Fuses the two halves of a move the source delivered apart into one
/// `Rename` (doc "Event semantics"): a departure — a removal or a rename away,
/// gone from disk, still tracked — and a later arrival — a creation or a
/// rename in, on disk, not tracked — that [`choose_gone`] finds to be the same
/// entry. Windows reports every move between directories so, the removal then
/// the creation. The `Rename` takes the departure's place and the arrival
/// goes: the rest of the flush then applies an ordinary move, which carries a
/// directory's subtree. Paths are read through the batch's moves so far —
/// `mv d e; mv e/y d/y` leaves `e/y` where the store holds `d/y`. Reads only;
/// a batch with no departure costs one pass over it.
fn pair_halves(
    store: &dyn Rows,
    cache: &Forest,
    root: &Path,
    events: Vec<FsEvent>,
) -> Result<Vec<FsEvent>> {
    if !events.iter().any(|ev| matches!(ev, FsEvent::Remove(_) | FsEvent::RenameFrom(_))) {
        return Ok(events);
    }
    let mut moves: Vec<(RelPath, RelPath)> = Vec::new();
    let mut open: Vec<Gone> = Vec::new();
    let mut seen: HashSet<&RelPath> = HashSet::new();
    // Departure index → its arrival's position and path.
    let mut paired: HashMap<usize, (usize, RelPath)> = HashMap::new();
    for (j, ev) in events.iter().enumerate() {
        match ev {
            FsEvent::Rename(from, to) => moves.push((from.clone(), to.clone())),
            FsEvent::Remove(from) | FsEvent::RenameFrom(from) => {
                if !seen.insert(from) || std::fs::symlink_metadata(from.to_abs(root)).is_ok() {
                    continue;
                }
                let Some(held) = store_path(&moves, from) else { continue };
                let Some(uuid) = cache.resolve_rel(store, "mfr_path", &held)? else { continue };
                let Some(record) = Rows::metarecord(store, uuid)? else { continue };
                open.push(Gone {
                    index: j,
                    path: from.clone(),
                    key: stat_key(
                        record.get("mfr_type"),
                        record.get("mfr_size"),
                        record.get("mfr_mtime"),
                    ),
                    identity: identity_of(record.get("mfr_inode")),
                    mark: fs_meta::EntryMark::of(|name| record.get(name)),
                });
            }
            FsEvent::Create(to) | FsEvent::RenameTo(to) | FsEvent::CreatedThenRenamed(_, to)
                if !open.is_empty() =>
            {
                let Ok(stat) = fs_meta::stat_fields(&to.to_abs(root)) else { continue };
                if let Some(held) = store_path(&moves, to) {
                    if cache.resolve_rel(store, "mfr_path", &held)?.is_some() {
                        continue; // Tracked already: a refresh, not an arrival.
                    }
                }
                if let Some(k) = choose_gone(to, &stat, &open) {
                    let gone = open.remove(k);
                    moves.push((gone.path, to.clone()));
                    paired.insert(gone.index, (j, to.clone()));
                }
            }
            _ => {}
        }
    }
    if paired.is_empty() {
        return Ok(events);
    }
    let arrivals: HashSet<usize> = paired.values().map(|(j, _)| *j).collect();
    Ok(events
        .into_iter()
        .enumerate()
        .filter(|(j, _)| !arrivals.contains(j))
        .map(|(i, ev)| match (paired.get(&i), ev) {
            (Some((_, to)), FsEvent::Remove(from) | FsEvent::RenameFrom(from)) => {
                FsEvent::Rename(from, to.clone())
            }
            (_, ev) => ev,
        })
        .collect())
}

/// The stat a rename preserves exactly — kind, size, mtime — as a lookup key.
type StatKey = (String, i64, i64);

/// The key of a record (or of a freshly stat-ed path), or `None` when one of
/// the three is missing or of another type: without all three there is nothing
/// to match a departure against.
fn stat_key(kind: Option<&Value>, size: Option<&Value>, mtime: Option<&Value>) -> Option<StatKey> {
    match (kind, size, mtime) {
        (Some(Value::String(k)), Some(Value::Int(s)), Some(Value::DateTime(m))) => {
            Some((k.clone(), *s, *m))
        }
        _ => None,
    }
}

impl Apply<'_, '_> {
    /// Fails with [`Cancelled`] once the user has asked the flush to stop.
    /// Every caller propagates it with `?`, so the group's writer is dropped
    /// (rolling its transaction back) on the way out.
    fn check_cancelled(&self) -> Result<()> {
        if (self.cancel)() {
            return Err(Cancelled.into());
        }
        Ok(())
    }

    fn apply(&mut self, ev: FsEvent) -> Result<()> {
        // An offline mount point holds no content to observe: whatever the
        // watcher reported there is about a volume that is not plugged in
        // (a stale watch, a replayed buffer, the unmount itself), and acting on
        // it would orphan records whose files are merely unavailable.
        if self.frozen(&ev) {
            return Ok(());
        }
        match ev {
            FsEvent::Create(p) => self.apply_create(&p),
            FsEvent::Remove(p) | FsEvent::RenameFrom(p) | FsEvent::CreatedThenRemoved(p) => {
                self.apply_remove(&p)
            }
            FsEvent::Rename(a, b) => self.apply_rename(&a, &b),
            FsEvent::CreatedThenRenamed(a, b) => self.apply_created_then_renamed(&a, &b),
            FsEvent::RenameTo(p) => self.apply_arrival(&p),
            FsEvent::ModifyData(p) => self.apply_modify_data(&p),
            FsEvent::ModifyMeta(p) => self.apply_modify_meta(&p),
        }
    }

    fn abs(&self, rel: &RelPath) -> std::path::PathBuf {
        rel.to_abs(self.root)
    }

    /// Whether any path of `ev` lies at or below an offline mount point. A
    /// rename is frozen if *either* side is: neither half of it can be trusted
    /// when one end is on a volume that is not there.
    fn frozen(&self, ev: &FsEvent) -> bool {
        if self.offline.is_empty() {
            return false;
        }
        match ev {
            FsEvent::Create(p)
            | FsEvent::Remove(p)
            | FsEvent::CreatedThenRemoved(p)
            | FsEvent::RenameFrom(p)
            | FsEvent::RenameTo(p)
            | FsEvent::ModifyData(p)
            | FsEvent::ModifyMeta(p) => self.offline.contains(&p.display()),
            FsEvent::Rename(a, b) | FsEvent::CreatedThenRenamed(a, b) => {
                self.offline.contains(&a.display()) || self.offline.contains(&b.display())
            }
        }
    }

    /// Announces the step about to run (see [`FlushProgress::Step`]).
    fn step(&self, name: &'static str) {
        (self.report)(FlushProgress::Step { name });
    }

    fn eligible(&mut self, rel: &RelPath) -> Result<bool> {
        self.step("eligibility walk");
        let eligible = self.rules.is_eligible(rel)?;
        if !eligible {
            self.ignored += 1;
        }
        Ok(eligible)
    }

    fn resolve(&mut self, rel: &RelPath) -> Result<Option<Uuid>> {
        self.step("resolve path");
        self.cache.resolve_rel(self.writer.store(), "mfr_path", rel)
    }

    /// Resolves the parent directory entry of `rel`, creating any missing
    /// intermediate directory metarecords (with their stat fields).
    fn ensure_parents(&mut self, rel: &RelPath) -> Result<Uuid> {
        self.step("ensure parent directories");
        ensure_parent_metarecords(&mut self.writer, self.cache, self.root, rel)
    }

    fn apply_create(&mut self, rel: &RelPath) -> Result<()> {
        if !self.create_or_refresh(rel)? {
            return Ok(()); // Ineligible: nothing created, nothing to descend into.
        }
        if self.is_dir(rel) {
            self.scan_dir(rel)?;
        }
        Ok(())
    }

    /// Scans a newly-tracked directory subtree and ingests everything already
    /// inside it. A directory pasted or moved in wholesale arrives as a single
    /// Create for the directory, but inotify's recursive watch is only
    /// registered *after* the directory exists — anything already inside it
    /// never fires its own event (the classic recursive-watch race). Children
    /// are ingested with arrival semantics (`ingest_arrival`), so what a move of
    /// this batch brings keeps its metarecord rather than arriving as a
    /// stranger. Idempotent with any child events that did fire.
    fn scan_dir(&mut self, rel: &RelPath) -> Result<()> {
        let mut stack = vec![rel.clone()];
        let mut ingested = 0usize;
        while let Some(dir) = stack.pop() {
            let abs = self.abs(&dir);
            let entries = match std::fs::read_dir(&abs) {
                Ok(entries) => entries,
                Err(_) => continue, // Vanished mid-scan; a reconcile can catch up.
            };
            for entry in crate::reconcile::readable_entries(&abs, entries, "executor") {
                // A pasted tree can be arbitrarily large, and it all rides on
                // one event: the stop is honoured here too, not only between
                // events — and so is the progress report, or this one event
                // would look like a hang.
                self.check_cancelled()?;
                // A sync run's copy, not yet renamed over its destination: the
                // watcher never reports one, and the scan must not meet it
                // either (doc "Running a sync").
                if metafolder_core::sync::content::is_unfinished(&entry.file_name()) {
                    continue;
                }
                ingested += 1;
                (self.report)(FlushProgress::Scanning { dir: rel, ingested });
                // A POSIX name is a byte string; such a file is ingested like
                // any other (doc "Tree names").
                let child = dir.child(TreeName::from_bytes(crate::relpath::file_name_bytes(
                    &entry.file_name(),
                )));
                // A move of this same batch lands here: it brings the path —
                // and a directory's whole subtree — with its identity.
                if self.arriving.contains(&child) {
                    continue;
                }
                // Descend into an eligible subdirectory to reach its own
                // contents; an ignored one (and its whole subtree) is skipped.
                if self.ingest_arrival(&child)? && self.is_dir(&child) {
                    stack.push(child);
                }
            }
        }
        Ok(())
    }

    /// Creates or refreshes the metarecord for a single path (no orphan
    /// matching). Returns whether the path was eligible — the caller uses this
    /// to decide whether to descend into a directory.
    fn create_or_refresh(&mut self, rel: &RelPath) -> Result<bool> {
        if !self.eligible(rel)? {
            return Ok(false);
        }
        match self.resolve(rel)? {
            // Already tracked (e.g. replay after crash, or a delivered child
            // event): refresh instead.
            Some(existing) => self.refresh_data(existing, rel)?,
            None => self.create_record(rel)?,
        }
        Ok(true)
    }

    /// Per-path arrival ingest (no subtree scan): refresh a known path, else
    /// re-pair it with a departure of this batch, otherwise create. Returns
    /// whether the path was eligible.
    fn ingest_arrival(&mut self, rel: &RelPath) -> Result<bool> {
        if !self.eligible(rel)? {
            return Ok(false);
        }
        if let Some(existing) = self.resolve(rel)? {
            self.refresh_data(existing, rel)?;
            return Ok(true);
        }
        // A file that arrives is tracked afresh. Re-homing an orphan that holds
        // its content is `orphan relink` (doc "Relinking orphans"): confirming that identity means
        // hashing the arriving file,
        // and one event can carry a whole subtree, so it belongs to a command
        // the user runs and not to the event path.
        // The other half of a move whose destination the watcher could not see
        // (a directory created in this same batch): re-pair it rather than let
        // the file arrive as a stranger. It is the only chance a moved
        // *directory* gets.
        if let Some(from) = self.find_departed_match(rel)? {
            self.apply_rename(&from, rel)?;
            return Ok(true);
        }
        self.create_record(rel)?;
        Ok(true)
    }

    /// Creates a fresh metarecord for `rel`: its `mfr_path` TreeRef plus the
    /// stat-derived fields. A no-op if the path vanished before the flush.
    fn create_record(&mut self, rel: &RelPath) -> Result<()> {
        self.step("create the metarecord");
        let Ok(stat) = fs_meta::stat_fields_in(self.root, &self.abs(rel)) else {
            return Ok(()); // The file disappeared before the flush.
        };
        let parent = self.ensure_parents(rel)?;
        let name = rel.name().cloned().unwrap_or_default();
        let mut fields = vec![Field::new(
            "mfr_path",
            Value::TreeRef { parent: Some(parent), name: name.clone() },
        )];
        fields.extend(stat);
        let created = self.writer.create_metarecord(fields)?;
        self.hand_over_if_marked(created.uuid)?;
        Ok(())
    }

    /// Hands a file to the hash worker when its hash is kept fresh (doc
    /// "Content hashes kept fresh"). Asked here, where the store is already in
    /// hand, rather than by the worker for every file a flush touched.
    fn hand_over_if_marked(&mut self, uuid: Uuid) -> Result<()> {
        let store = self.writer.store();
        let file = Rows::string_fields(store, uuid, "mfr_type")?.first().map(String::as_str)
            == Some("file");
        if file && crate::eligibility::mf_hash_of(store, uuid)? {
            self.to_hash.push(uuid);
        }
        Ok(())
    }

    /// Whether `rel` is a directory on disk (not following symlinks: a symlink
    /// to a directory is not descended into).
    fn is_dir(&self, rel: &RelPath) -> bool {
        std::fs::symlink_metadata(self.abs(rel)).map(|m| m.is_dir()).unwrap_or(false)
    }

    /// `Remove` / `Rename(From)`: the metarecord is preserved, `mfr_path` becomes
    /// Nothing, and the whole subtree is cleared in the same transaction.
    fn apply_remove(&mut self, rel: &RelPath) -> Result<()> {
        let Some(uuid) = self.resolve(rel)? else {
            return Ok(());
        };
        // The path exists again on disk: the deletion was undone within the
        // batching window — the file was recreated, or a `mf trash -f` +
        // `mf trash restore` round-trip put it back before the buffered
        // `file_deleted` flushed. Orphaning here would strand the live
        // metarecord and let the paired arrival create a duplicate (a
        // freshly-tracked file has no stored full hash for the fingerprint
        // search to re-home it). Skip the stale removal; the arrival/create in
        // the same batch refreshes the still-linked metarecord instead.
        //
        // A *directory* made again is another matter below it: what the old
        // one held is gone unless it came back too. A source that covers the
        // whole filesystem reports `rm -r d && mkdir d` as the removal of `d`
        // alone — the entries inside it name a parent that no longer resolves
        // by the time they are read — so the cascade is the only word on them.
        if std::fs::symlink_metadata(self.abs(rel)).is_ok() {
            if self.is_dir(rel) {
                self.orphan_what_is_gone_under(uuid, rel)?;
            }
            return Ok(());
        }
        if !self.eligible(rel)? {
            return Ok(()); // Out of watch scope: metadata left unchanged.
        }
        self.orphan_subtree(uuid)
    }

    /// The cascade of a removal under `rel`, a directory removed and made
    /// again: each tracked entry below it that is not on disk any more is
    /// orphaned with its subtree; one that is keeps its record, as `rel` does.
    fn orphan_what_is_gone_under(&mut self, uuid: Uuid, rel: &RelPath) -> Result<()> {
        let mut stack = vec![(uuid, rel.clone())];
        while let Some((dir, at)) = stack.pop() {
            for (_, child) in self.cache.children_of(self.writer.store(), "mfr_path", dir)? {
                self.check_cancelled()?;
                // The exact name, from the record: the cache's is for display.
                let name = Rows::rows_named(self.writer.store(), child, "mfr_path")?
                    .into_iter()
                    .find_map(|row| match row.value {
                        Value::TreeRef { parent: Some(p), name } if p == dir => Some(name),
                        _ => None,
                    });
                let Some(name) = name else { continue };
                let path = at.child(name);
                if !self.eligible(&path)? {
                    continue; // Out of watch scope: metadata left unchanged.
                }
                match std::fs::symlink_metadata(self.abs(&path)) {
                    Ok(meta) if meta.is_dir() => stack.push((child, path)),
                    Ok(_) => {}
                    Err(_) => self.orphan_subtree(child)?,
                }
            }
        }
        Ok(())
    }

    /// Orphans `uuid` and every descendant: `mfr_path` becomes Nothing, the
    /// metarecords themselves are preserved. Used when the content behind a
    /// path is gone — a deletion, a departure, or a file destroyed by something
    /// else being moved on top of it.
    fn orphan_subtree(&mut self, uuid: Uuid) -> Result<()> {
        self.step("orphan cascade over the subtree");
        let descendants = self.cache.descendants(self.writer.store(), "mfr_path", uuid)?;
        // Mass-orphan circuit breaker (doc "Orphan scan"): a single event that
        // would null thousands of paths is a filesystem going away, not a
        // deletion. Skipping is recoverable — the paths stay stale and
        // `mf orphan clear` confirms them after re-checking the disk — whereas
        // the cascade is not.
        let total = descendants.len() + 1;
        if self.orphan_limit > 0 && total > self.orphan_limit {
            crate::diagnostics::warn_for(
                "executor",
                format!(
                    "refusing to orphan {total} metarecords at once (limit {}): \
                     leaving the paths untouched — confirm with `mf orphan clear` if the \
                     deletion is real",
                    self.orphan_limit
                ),
                self.repo_uuid,
            );
            return Ok(());
        }
        // Snapshot every path *before* any write: `path_of` walks the store, and
        // clearing a parent's `mfr_path` would break its descendants' walk. `mfr_path_old` is a frozen String recording
        // where the orphan last lived (doc "Event semantics").
        let mut olds = Vec::with_capacity(descendants.len() + 1);
        for &u in std::iter::once(&uuid).chain(descendants.iter()) {
            olds.push((u, self.cache.path_of(self.writer.store(), "mfr_path", u)?));
        }
        for (u, old) in olds {
            // A cascade over a whole subtree is as long as the subtree.
            self.check_cancelled()?;
            if let Some(old) = old {
                self.writer.set_field_as(
                    OpType::FileDeleted,
                    u,
                    "mfr_path_old",
                    Value::String(old),
                )?;
            }
            self.writer.set_field_as(OpType::FileDeleted, u, "mfr_path", Value::Nothing)?;
            // No file, no duplicate — and the group it leaves is re-counted on
            // the spot. The *hashes* stay: re-homing this record when the file
            // reappears is exactly what they are for (doc "Duplicates"
            // "Invariant", "Leaving a group").
            crate::duplicates::leave_group(&mut self.writer, OpType::FileDeleted, u)?;
        }
        self.path_written(uuid)
    }

    /// Re-reads the rule index when `uuid`'s `mfr_path` just changed and a rule
    /// depends on it — it holds one, or is an ancestor of one.
    fn path_written(&mut self, uuid: Uuid) -> Result<()> {
        if self.rules.affects(uuid) {
            self.step("re-read the watch rules");
            let reread = WatchRules::load(self.writer.store(), self.cache.is_case_insensitive())?;
            self.rules = Arc::new(reread);
        }
        Ok(())
    }

    fn apply_rename(&mut self, from: &RelPath, to: &RelPath) -> Result<()> {
        let Some(src) = self.resolve(from)? else {
            // Unknown source: treat as an arrival at the destination.
            return self.apply_arrival(to);
        };
        if !self.eligible(to)? {
            return Ok(()); // Moved out of scope: keep the stale path.
        }
        // The destination was itself tracked: the rename destroyed the file
        // that was there (`mv a b`, a download, an editor saving atomically), so
        // its metarecord is orphaned exactly as a deletion would — its content
        // is gone. Skipping this is not an option: one metarecord may hold a
        // given tree position, so the move would fail the tree constraint, and
        // with it the whole flush — whose batch is then retried forever, leaving
        // the watcher recording nothing at all for this repository.
        if let Some(occupant) = self.resolve(to)? {
            if occupant != src {
                self.orphan_subtree(occupant)?;
            }
        }
        let parent = self.ensure_parents(to)?;
        let name = to.name().cloned().unwrap_or_default();
        self.writer.set_field_as(
            OpType::FileMoved,
            src,
            "mfr_path",
            Value::TreeRef { parent: Some(parent), name: name.clone() },
        )?;
        self.path_written(src)
    }

    /// A creation compaction folded into a later rename. The first path is
    /// normally unknown to the store, and this is a creation at the second;
    /// but a reconcile may have recorded the first while its creation was
    /// buffered: gone from disk, that record moves, as the file did, rather
    /// than being orphaned beside a new one (doc "Event batching").
    fn apply_created_then_renamed(&mut self, first: &RelPath, now: &RelPath) -> Result<()> {
        let gone = std::fs::symlink_metadata(self.abs(first)).is_err();
        if !gone || self.resolve(first)?.is_none() {
            return self.apply_create(now);
        }
        self.apply_rename(first, now)?;
        // What arrived in it within the window is under the new name: the
        // events naming it under the old one find nothing on disk.
        if self.is_dir(now) {
            self.scan_dir(now)?;
        }
        Ok(())
    }

    /// `Rename(To)`: a path arrived from outside. Reuse an orphaned metarecord
    /// when a full-hash fingerprint confirms identity, otherwise create; a
    /// directory also has its existing contents scanned (the recursive-watch
    /// race — see [`Self::scan_dir`]).
    fn apply_arrival(&mut self, rel: &RelPath) -> Result<()> {
        if !self.ingest_arrival(rel)? {
            return Ok(());
        }
        if self.is_dir(rel) {
            self.scan_dir(rel)?;
        }
        Ok(())
    }

    /// The path a file now arriving at `rel` was renamed away from earlier in
    /// this same batch, if any.
    ///
    /// inotify reports a move as a From/To pair that [`correlate_renames`] fuses
    /// back into one `Rename`. When the destination directory is *itself* new —
    /// "create a folder, drop a file into it", the most ordinary file-manager
    /// gesture — its watch cannot be in place before the kernel has told us the
    /// directory exists, so only the `From` half is ever delivered. The move
    /// would then decay into "the file left the repository" plus "an unrelated
    /// file appeared", which loses the metarecord: every tag, rating and note
    /// the user attached stays behind on an orphan while the file is tracked
    /// anew. The destination is found instead by the new directory's scan
    /// ([`Self::scan_dir`]), and this re-pairs the two halves.
    ///
    /// Candidates are only the paths renamed away in *this* batch that are gone
    /// from disk and still tracked; identity is settled on what a rename
    /// preserves exactly — kind, size and mtime. The fingerprint search cannot
    /// serve here: a metarecord the watcher created has no stored hashes, and
    /// its file has already left the old path, so there is nothing left to hash.
    fn find_departed_match(&mut self, rel: &RelPath) -> Result<Option<RelPath>> {
        self.step("re-pair a departed path");
        if self.departed.is_empty() && self.moved.is_empty() {
            return Ok(None);
        }
        let Ok(arriving) = fs_meta::stat_fields(&self.abs(rel)) else {
            return Ok(None); // Vanished mid-flush: nothing to re-pair.
        };
        let of = |name: &str| arriving.iter().find(|f| f.name == name).map(|f| &f.value);
        let Some(key) = stat_key(of("mfr_type"), of("mfr_size"), of("mfr_mtime")) else {
            return Ok(None);
        };
        self.index_departures()?;
        let candidates = match self.departed_index.as_ref().and_then(|m| m.get(&key)) {
            Some(paths) => paths.clone(),
            None => return Ok(None),
        };
        // Still tracked? An earlier arrival in this batch may have taken it.
        let mut open: Vec<Departure> = Vec::new();
        for (from, identity) in candidates {
            // The same path twice is one departure (a directory's watch and
            // its parent's both report it leaving), not two to choose from.
            if !open.iter().any(|(f, _)| *f == from) && self.resolve(&from)?.is_some() {
                open.push((from, identity));
            }
        }
        Ok(choose_departure(rel, identity_of(of("mfr_inode")).as_deref(), open))
    }

    /// Builds [`Apply::departed_index`] once per group: the batch's departures
    /// that are gone from disk and still tracked, keyed by their stat. One pass
    /// over the departures, so an arrival costs a hash lookup rather than a walk
    /// over all of them.
    fn index_departures(&mut self) -> Result<()> {
        if self.departed_index.is_some() {
            return Ok(());
        }
        self.step("index this batch's departures");
        let departed = self.departed; // a plain `&[String]`: not borrowed from `self`
        let mut index: HashMap<StatKey, Vec<Departure>> = HashMap::new();
        for from in departed {
            // Still there: it did not leave, so it is nobody's other half.
            if std::fs::symlink_metadata(self.abs(from)).is_ok() {
                continue;
            }
            let Some(uuid) = self.resolve(from)? else {
                continue; // Untracked, or already re-homed.
            };
            let Some(record) = Rows::metarecord(self.writer.store(), uuid)? else {
                continue;
            };
            let key =
                stat_key(record.get("mfr_type"), record.get("mfr_size"), record.get("mfr_mtime"));
            if let Some(key) = key {
                let identity = identity_of(record.get("mfr_inode"));
                index.entry(key).or_default().push((from.clone(), identity));
            }
        }
        // The entries a directory moved in this batch still holds in the
        // database but no longer on disk. The inotify source reads a move out
        // of a directory it has just seen move as the arrival alone: the
        // directory's watch still answers to its old path, and notify drops
        // the departure it can no longer place. Direct entries only — what a
        // hand moves out of a folder it just moved.
        let moved = self.moved; // a plain `&[RelPath]`: not borrowed from `self`
        for dir in moved {
            for (path, child) in self.vanished_entries(dir)? {
                let Some(record) = Rows::metarecord(self.writer.store(), child)? else {
                    continue;
                };
                let key = stat_key(
                    record.get("mfr_type"),
                    record.get("mfr_size"),
                    record.get("mfr_mtime"),
                );
                if let Some(key) = key {
                    let paths = index.entry(key).or_default();
                    if !paths.iter().any(|(p, _)| *p == path) {
                        let identity = identity_of(record.get("mfr_inode"));
                        paths.push((path, identity));
                    }
                }
            }
        }
        self.departed_index = Some(index);
        Ok(())
    }

    /// The direct entries `dir` (a directory this batch moved) still holds in
    /// the database but no longer on disk, with their metarecords. Where the
    /// directory is now, on disk and in the database: at a side it has left,
    /// every entry would look gone.
    fn vanished_entries(&mut self, dir: &RelPath) -> Result<Vec<(RelPath, Uuid)>> {
        let mut out = Vec::new();
        if !self.is_dir(dir) {
            return Ok(out);
        }
        let Some(uuid) = self.resolve(dir)? else { return Ok(out) };
        for (_, child) in self.cache.children_of(self.writer.store(), "mfr_path", uuid)? {
            // The exact name, from the record: the cache's is for display.
            let Some(name) = Rows::rows_named(self.writer.store(), child, "mfr_path")?
                .into_iter()
                .find_map(|row| match row.value {
                    Value::TreeRef { parent: Some(p), name } if p == uuid => Some(name),
                    _ => None,
                })
            else {
                continue;
            };
            let path = dir.child(name);
            if std::fs::symlink_metadata(self.abs(&path)).is_err() {
                out.push((path, child));
            }
        }
        Ok(out)
    }

    /// The departures from a moved directory that nothing re-paired: applied
    /// as removals once every arrival of the batch has had its chance. The
    /// inotify source never delivers them (see [`Apply::index_departures`]),
    /// so without this step `mv d e && rm e/x`, read late, left `e/x` tracked
    /// at a path that no longer exists — and reconcile, which never orphans,
    /// never took it back.
    fn remove_vanished_from_moved(&mut self) -> Result<()> {
        let moved = self.moved; // a plain `&[RelPath]`: not borrowed from `self`
        let mut seen = std::collections::HashSet::new();
        for dir in moved {
            if !seen.insert(dir) {
                continue;
            }
            for (path, _) in self.vanished_entries(dir)? {
                self.check_cancelled()?;
                self.apply(FsEvent::Remove(path))?;
            }
        }
        Ok(())
    }

    /// `Modify(Data)`: refresh size and mtime, invalidate the hashes.
    fn apply_modify_data(&mut self, rel: &RelPath) -> Result<()> {
        if !self.eligible(rel)? {
            return Ok(());
        }
        match self.resolve(rel)? {
            Some(uuid) => self.refresh_data(uuid, rel),
            // Modified but never tracked (e.g. lost create): treat as create.
            None => self.apply_create(rel),
        }
    }

    fn refresh_data(&mut self, uuid: Uuid, rel: &RelPath) -> Result<()> {
        self.step("refresh the stat fields");
        let Ok(stat) = fs_meta::stat_fields_in(self.root, &self.abs(rel)) else {
            return Ok(());
        };
        let new_of = |name: &str| stat.iter().find(|f| f.name == name).map(|f| f.value.clone());
        // Idempotent: when the recorded size *and* mtime already match the file,
        // this event describes a state the database is already in — produce no
        // operation (no version bump). It suppresses a watcher echo of a change
        // the daemon itself just recorded (a cross-repo sync file operation,
        // doc "Suppressing sync's echoes"), a crash replay, and the
        // spurious `Create`/`Modify` a tool can fire without touching content.
        //
        // The check deliberately looks at the *stat only*. It used to also
        // require the hashes to be absent, which made every such echo destroy a
        // valid hash cache — and, once duplicate detection existed, the
        // `mfr_duplicate_group` that went with it (doc "Duplicate groups"):
        // a scan's whole result could evaporate a second after it finished.
        // Size + mtime is the same evidence of "unchanged" the hash stamp
        // relies on, and it fails the same safe way: a same-second, same-size
        // rewrite is missed, and reconcile is what catches it.
        let unchanged = {
            let conn = self.writer.store();
            let stored = |name: &str| -> Option<Value> {
                Rows::rows_named(conn, uuid, name).ok().and_then(|rows| {
                    rows.into_iter().map(|r| r.value).find(|v| !matches!(v, Value::Nothing))
                })
            };
            stored("mfr_size") == new_of("mfr_size")
                && stored("mfr_mtime") == new_of("mfr_mtime")
                && new_of("mfr_mtime").is_some()
        };
        if unchanged {
            // The stat cannot tell a same-second, same-size rewrite from an
            // echo: the hashes stay (an echo must not destroy them, doc
            // "Watcher pitfalls"), and the worker reads the file again, writing
            // only if its content did change.
            return self.hand_over_if_marked(uuid);
        }
        for field in &stat {
            if matches!(field.name.as_str(), "mfr_size" | "mfr_mtime" | "mfr_inode" | "mfr_links") {
                self.writer.set_field_as(
                    OpType::FileModified,
                    uuid,
                    &field.name,
                    field.value.clone(),
                )?;
            }
        }
        clear_absent_conditional_stat_fields(&mut self.writer, uuid, &stat)?;
        // The content changed, so everything derived from it is stale — the
        // hashes, their stamp, and the duplicate group they justified. The group
        // link is the one that is never a bare clear: `leave_group` also
        // re-counts the group this file has just stopped belonging to.
        for name in crate::fingerprint::CONTENT_DERIVED_FIELDS {
            if *name == crate::duplicates::GROUP_FIELD {
                continue;
            }
            self.writer.clear_field_as(OpType::FileModified, uuid, name)?;
        }
        crate::duplicates::leave_group(&mut self.writer, OpType::FileModified, uuid)?;
        self.hand_over_if_marked(uuid)
    }

    /// `Modify(Metadata)`: refresh attributes; hashes stay valid.
    fn apply_modify_meta(&mut self, rel: &RelPath) -> Result<()> {
        if !self.eligible(rel)? {
            return Ok(());
        }
        let Some(uuid) = self.resolve(rel)? else {
            return Ok(());
        };
        let Ok(stat) = fs_meta::stat_fields(&self.abs(rel)) else {
            return Ok(());
        };
        for field in &stat {
            if matches!(
                field.name.as_str(),
                "mfr_permissions" | "mfr_uid" | "mfr_gid" | "mfr_mtime" | "mfr_inode" | "mfr_links"
            ) {
                self.writer.set_field_as(
                    OpType::FileModified,
                    uuid,
                    &field.name,
                    field.value.clone(),
                )?;
            }
        }
        // Gaining or losing a hard link is an attribute change, not a content
        // one, so this is where a link count crossing 1 is recorded.
        clear_absent_conditional_stat_fields(&mut self.writer, uuid, &stat)?;
        Ok(())
    }
}

/// Re-reads one record's file from disk *now*: every stat field that differs
/// from the stored one is written, and a size or mtime change also drops what
/// was derived from the old content — the hashes and the duplicate group —
/// exactly as the watcher's data refresh does (doc "Refreshing a record").
///
/// Writing nothing when the stored stat already matches is the point: the
/// watcher's own event for the same change then finds the database in the state
/// it describes and writes nothing either (its refresh is idempotent on size +
/// mtime), so the record's version does not move a second time. A cross-repo
/// sync calls it right after its own file operations for exactly that reason
/// (doc "Suppressing sync's echoes").
///
/// Unlike the watcher's refresh, the *whole* stat set is written, not only the
/// size and mtime: a record created before its file — a sync's bare record —
/// has none of them yet.
pub(crate) fn refresh_from_disk(
    writer: &mut Writer,
    root: &std::path::Path,
    uuid: Uuid,
    abs: &std::path::Path,
) -> Result<()> {
    let stat = fs_meta::stat_fields_in(root, abs)?;
    let stored = |writer: &Writer, name: &str| -> Result<Vec<Value>> {
        Ok(Rows::rows_named(writer.store(), uuid, name)?.into_iter().map(|r| r.value).collect())
    };
    let new_of = |name: &str| stat.iter().find(|f| f.name == name).map(|f| f.value.clone());
    let mut content_changed = false;
    for name in ["mfr_size", "mfr_mtime"] {
        content_changed |= stored(writer, name)?.into_iter().next() != new_of(name);
    }
    for field in &stat {
        if stored(writer, &field.name)? == [field.value.clone()] {
            continue;
        }
        writer.set_field_as(OpType::FileModified, uuid, &field.name, field.value.clone())?;
    }
    clear_absent_conditional_stat_fields(writer, uuid, &stat)?;
    if content_changed {
        for name in crate::fingerprint::CONTENT_DERIVED_FIELDS {
            if *name == crate::duplicates::GROUP_FIELD {
                continue;
            }
            writer.clear_field_as(OpType::FileModified, uuid, name)?;
        }
        crate::duplicates::leave_group(writer, OpType::FileModified, uuid)?;
    }
    Ok(())
}

/// Writes the *disappearance* of the conditional stat fields — today only
/// `mfr_links`, which a file carries while it has more than one name.
///
/// A stat field set is applied as "set these fields", never as "make the stored
/// set equal to this", so a field that stops being produced would otherwise
/// linger: a file that lost its second name would keep claiming to be
/// hard-linked, and the duplicate scan would under-count the space a removal
/// frees (doc "What counts as a duplicate"). Clearing an already-absent field is a
/// no-op, so this costs nothing in the common case.
pub(crate) fn clear_absent_conditional_stat_fields(
    writer: &mut Writer,
    uuid: Uuid,
    stat: &[Field],
) -> Result<()> {
    if !stat.iter().any(|f| f.name == "mfr_links") {
        writer.clear_field_as(OpType::FileModified, uuid, "mfr_links")?;
    }
    Ok(())
}

/// Resolves the parent directory entry of `rel`, creating any missing
/// intermediate directory metarecords along the way, with their stat fields.
/// Shared between the executor, reconcile, relink and the creation of a
/// path's metarecord.
pub(crate) fn ensure_parent_metarecords(
    writer: &mut Writer,
    cache: &Forest,
    root: &Path,
    rel: &RelPath,
) -> Result<Uuid> {
    let mut parent = cache
        .resolve_path(writer.store(), "mfr_path", "")?
        .context("filesystem root entry missing — was the repository initialised?")?;
    // Walk down the ancestors, creating what is missing. The prefix carries the
    // exact bytes, so a directory whose own name does not decode is created
    // like any other and its children still resolve underneath it.
    let mut prefix = RelPath::root();
    for comp in rel.parent().components() {
        prefix = prefix.child(comp.clone());
        if let Some(existing) = cache.resolve_rel(writer.store(), "mfr_path", &prefix)? {
            parent = existing;
            continue;
        }
        let mut fields = vec![Field::new(
            "mfr_path",
            Value::TreeRef { parent: Some(parent), name: comp.clone() },
        )];
        match fs_meta::stat_fields_in(root, &prefix.to_abs(root)) {
            Ok(stat) => fields.extend(stat),
            // Directory already gone: minimal metarecord, reconcile fixes it.
            Err(_) => fields.push(Field::new("mfr_type", Value::String("dir".into()))),
        }
        let created = writer.create_metarecord(fields)?;
        parent = created.uuid;
    }
    Ok(parent)
}

// ── Background executor ───────────────────────────────────────────────────────

enum ExecMsg {
    Activity,
    Shutdown,
}

/// Cloneable handle used by the watcher to signal activity.
#[derive(Clone)]
pub struct ExecutorPinger {
    tx: mpsc::Sender<ExecMsg>,
}

impl ExecutorPinger {
    pub fn ping(&self) {
        let _ = self.tx.send(ExecMsg::Activity);
    }
}

/// Background thread flushing the pending buffer after a quiet period
/// (default 2 s, `watch-quiet-period-ms`) with no new activity.
pub struct ExecutorHandle {
    tx: mpsc::Sender<ExecMsg>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ExecutorHandle {
    pub fn pinger(&self) -> ExecutorPinger {
        ExecutorPinger { tx: self.tx.clone() }
    }
}

impl Drop for ExecutorHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(ExecMsg::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub fn spawn(repo: &Arc<RepoState>, quiet: Duration) -> ExecutorHandle {
    // A Weak reference: the executor is owned (indirectly) by the RepoState;
    // holding an Arc here would create a cycle keeping the repository — and
    // its store's exclusive lock — alive forever.
    let repo = Arc::downgrade(repo);
    let (tx, rx) = mpsc::channel::<ExecMsg>();
    let join = std::thread::spawn(move || loop {
        match rx.recv() {
            Err(_) | Ok(ExecMsg::Shutdown) => return,
            Ok(ExecMsg::Activity) => loop {
                // Debounce: wait until `quiet` elapses with no new event.
                match rx.recv_timeout(quiet) {
                    Ok(ExecMsg::Activity) => continue,
                    Ok(ExecMsg::Shutdown) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let Some(repo) = repo.upgrade() else {
                            return; // Repository unloaded.
                        };
                        let _scope = crate::diagnostics::in_repo(repo.uuid());
                        if let Err(err) = flush_pending(&repo) {
                            crate::diagnostics::error_for(
                                "executor",
                                format!("flush failed: {err:#}"),
                                repo.uuid(),
                            );
                        }
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            },
        }
    });
    ExecutorHandle { tx, join: Some(join) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_freed_number_born_again_is_no_departure_even_with_its_stat() {
        // `rm a; cp -p b c` where c took a's number: the same size and mtime,
        // born later — not a's move.
        let gone = Gone {
            index: 0,
            path: RelPath::from("/a"),
            key: Some(("file".into(), 5, 20)),
            identity: Some("1:2".into()),
            mark: fs_meta::EntryMark {
                identity: Some("1:2".into()),
                kind: Some("file".into()),
                btime: Some(10),
                size: Some(5),
                mtime: Some(20),
            },
        };
        let stat = |btime: i64| {
            vec![
                Field::new("mfr_type", Value::String("file".into())),
                Field::new("mfr_size", Value::Int(5)),
                Field::new("mfr_mtime", Value::DateTime(20)),
                Field::new("mfr_btime", Value::DateTime(btime)),
                Field::new("mfr_inode", Value::String("1:2".into())),
            ]
        };
        let open = [gone];
        assert_eq!(choose_gone(&RelPath::from("/c"), &stat(10), &open), Some(0));
        assert_eq!(choose_gone(&RelPath::from("/c"), &stat(11), &open), None);
    }

    fn from(p: &str) -> FsEvent {
        FsEvent::RenameFrom(p.into())
    }
    fn to(p: &str) -> FsEvent {
        FsEvent::RenameTo(p.into())
    }
    fn rename(a: &str, b: &str) -> FsEvent {
        FsEvent::Rename(a.into(), b.into())
    }

    // Files moved *into* the repository from outside arrive as `RenameTo`
    // events carrying an inotify cookie whose `RenameFrom` half is not in the
    // batch — the source is outside the watch set, so nothing will ever pair
    // with them. Searching backwards for that half, per event, is quadratic in
    // the batch: the ordinary "drop a folder in" gesture then spends minutes
    // before a single database write, inside the flush's own task.
    //
    // A ratio again, not a duration: four times the events must cost about four
    // times as much, not sixteen.
    #[test]
    #[ignore = "timing: its outcome depends on the clock see the note Tests that fail under load"]
    fn correlate_is_linear_when_nothing_pairs() {
        fn timed(n: usize) -> std::time::Duration {
            let events: Vec<(FsEvent, Option<i64>)> =
                (0..n).map(|i| (to(&format!("/in/f{i}")), Some(i as i64 + 1))).collect();
            let start = std::time::Instant::now();
            let out = correlate_renames(events);
            let elapsed = start.elapsed();
            assert_eq!(out.len(), n, "unpaired arrivals are left untouched");
            elapsed
        }

        let base = timed(4_000);
        let four_times = timed(16_000);
        assert!(
            four_times < base * 8,
            "4000 unpaired arrivals correlated in {base:?} but 16000 in {four_times:?} — \
             the pairing is quadratic in the batch",
        );
    }

    #[test]
    fn correlate_pairs_split_rename_by_cookie() {
        let out = correlate_renames(vec![(from("/a"), Some(7)), (to("/b"), Some(7))]);
        assert_eq!(out, vec![rename("/a", "/b")]);
    }

    #[test]
    fn correlate_leaves_cookieless_or_mismatched_events_untouched() {
        // No cookie: genuine boundary crossings (a file left, another arrived).
        let out = correlate_renames(vec![(from("/a"), None), (to("/b"), None)]);
        assert_eq!(out, vec![from("/a"), to("/b")]);
        // Different cookies: unrelated renames, not fused.
        let out = correlate_renames(vec![(from("/a"), Some(1)), (to("/b"), Some(2))]);
        assert_eq!(out, vec![from("/a"), to("/b")]);
    }

    #[test]
    fn correlate_pairs_each_rename_by_its_own_cookie() {
        let out = correlate_renames(vec![
            (from("/a"), Some(1)),
            (from("/c"), Some(2)),
            (to("/d"), Some(2)),
            (to("/b"), Some(1)),
        ]);
        assert_eq!(out.len(), 2);
        assert!(out.contains(&rename("/a", "/b")));
        assert!(out.contains(&rename("/c", "/d")));
    }

    #[test]
    fn correlate_does_not_pair_a_lone_rename_to() {
        // A `To` whose cookie has no matching `From` is a real arrival.
        let out = correlate_renames(vec![(to("/b"), Some(5))]);
        assert_eq!(out, vec![to("/b")]);
    }

    // ── compact ────────────────────────────────────────────────────────────

    fn create(p: &str) -> FsEvent {
        FsEvent::Create(p.into())
    }
    fn remove(p: &str) -> FsEvent {
        FsEvent::Remove(p.into())
    }
    fn mdata(p: &str) -> FsEvent {
        FsEvent::ModifyData(p.into())
    }
    fn mmeta(p: &str) -> FsEvent {
        FsEvent::ModifyMeta(p.into())
    }

    fn kinds(groups: &[(GroupKind, Vec<FsEvent>)]) -> Vec<(GroupKind, usize)> {
        groups.iter().map(|(k, g)| (*k, g.len())).collect()
    }

    // Unrelated events of one kind share a write, whatever lies between them
    // (doc "Event batching", step 3).
    #[test]
    fn group_gathers_unrelated_events_of_a_kind() {
        let groups = group(vec![create("/a"), mdata("/b"), create("/c"), mdata("/d")]);
        assert_eq!(kinds(&groups), vec![(GroupKind::Create, 2), (GroupKind::Modify, 2)]);
    }

    // `rm a; mv b a; rm a`: the second removal is of the file the move brought.
    // Pulled into the first removal's write, it ran before the move, which then
    // left `b` tracked at `/a`, a path nothing is at.
    #[test]
    fn group_keeps_an_event_after_one_it_follows_on_the_same_path() {
        let groups = group(vec![remove("/a"), rename("/b", "/a"), remove("/a")]);
        assert_eq!(
            kinds(&groups),
            vec![(GroupKind::Delete, 1), (GroupKind::Move, 1), (GroupKind::Delete, 1)]
        );
    }

    // A directory and what is below it are the same story too.
    #[test]
    fn group_keeps_the_order_between_a_directory_and_its_entries() {
        let groups = group(vec![remove("/d/x"), create("/d"), remove("/d")]);
        assert_eq!(
            kinds(&groups),
            vec![(GroupKind::Delete, 1), (GroupKind::Create, 1), (GroupKind::Delete, 1)]
        );
        let groups = group(vec![remove("/d"), create("/d/x"), remove("/e")]);
        assert_eq!(kinds(&groups), vec![(GroupKind::Delete, 2), (GroupKind::Create, 1)]);
    }

    #[test]
    fn compact_create_then_remove_cancels() {
        let marked = FsEvent::CreatedThenRemoved("/a".into());
        assert_eq!(compact(vec![create("/a"), remove("/a")]), vec![marked]);
    }

    #[test]
    fn compact_create_then_rename_creates_at_destination() {
        let folded = FsEvent::CreatedThenRenamed("/a".into(), "/b".into());
        assert_eq!(compact(vec![create("/a"), rename("/a", "/b")]), vec![folded]);
    }

    #[test]
    fn compact_create_then_renames_remembers_the_first_name() {
        let events = vec![create("/a"), rename("/a", "/b"), rename("/b", "/c")];
        assert_eq!(compact(events), vec![FsEvent::CreatedThenRenamed("/a".into(), "/c".into())]);
        // Removed under its second name: the mark names the first.
        let events = vec![create("/a"), rename("/a", "/b"), remove("/b")];
        assert_eq!(compact(events), vec![FsEvent::CreatedThenRemoved("/a".into())]);
        let events = vec![create("/a"), rename("/a", "/b"), FsEvent::ModifyData("/b".into())];
        assert_eq!(compact(events), vec![FsEvent::CreatedThenRenamed("/a".into(), "/b".into())]);
    }

    #[test]
    fn compact_rename_chain_collapses() {
        assert_eq!(compact(vec![rename("/a", "/b"), rename("/b", "/c")]), vec![rename("/a", "/c")]);
    }

    // A swap through a temporary name. Collapsing `a→tmp` with `tmp→b` would
    // leave `[a→b, b→a]`: a cycle, and no sequential order can apply it — one
    // metarecord holds a given tree position, so whichever move goes first
    // lands on a position the other still occupies. The hop through the
    // intermediate path is what breaks the cycle, exactly as it did on disk.
    #[test]
    fn compact_keeps_the_hop_that_breaks_a_rename_cycle() {
        assert_eq!(
            compact(vec![rename("/a", "/tmp"), rename("/b", "/a"), rename("/tmp", "/b")]),
            vec![rename("/a", "/tmp"), rename("/b", "/a"), rename("/tmp", "/b")]
        );
        // The chain still collapses when its destination is nobody's source.
        assert_eq!(
            compact(vec![rename("/a", "/tmp"), rename("/tmp", "/b"), rename("/c", "/d")]),
            vec![rename("/a", "/b"), rename("/c", "/d")]
        );
    }

    #[test]
    fn compact_collapses_repeated_modify() {
        assert_eq!(
            compact(vec![mdata("/a"), mdata("/a"), mmeta("/a"), mmeta("/a")]),
            vec![mdata("/a"), mmeta("/a")]
        );
    }

    #[test]
    fn compact_modify_after_create_is_absorbed() {
        assert_eq!(compact(vec![create("/a"), mdata("/a"), mmeta("/a")]), vec![create("/a")]);
    }

    #[test]
    fn compact_absorbs_notify_rename_triplet() {
        assert_eq!(
            compact(vec![from("/a"), to("/b"), rename("/a", "/b")]),
            vec![rename("/a", "/b")]
        );
    }

    #[test]
    fn compact_preserves_unrelated_and_a_lone_remove() {
        assert_eq!(
            compact(vec![remove("/a"), create("/b"), mdata("/c")]),
            vec![remove("/a"), create("/b"), mdata("/c")]
        );
    }

    /// The pre-refactor O(n²) linear-scan implementation, kept as the oracle the
    /// index-based [`compact`] must match byte for byte (see `compact_matches_reference`).
    /// A creation, folded into renames or not, whose path is now `p`.
    fn is_born_at(e: &FsEvent, p: &RelPath) -> bool {
        matches!(e, FsEvent::Create(q) | FsEvent::CreatedThenRenamed(_, q) if q == p)
    }

    fn compact_reference(events: Vec<FsEvent>) -> Vec<FsEvent> {
        let mut out: Vec<Option<FsEvent>> = Vec::with_capacity(events.len());
        for ev in events {
            let find_last = |out: &Vec<Option<FsEvent>>, pred: &dyn Fn(&FsEvent) -> bool| {
                out.iter().rposition(|e| e.as_ref().is_some_and(pred))
            };
            match ev {
                FsEvent::Remove(p) => {
                    if let Some(i) = find_last(&out, &|e| is_born_at(e, &p)) {
                        out[i] = Some(match out[i].take() {
                            Some(FsEvent::CreatedThenRenamed(first, _)) => {
                                FsEvent::CreatedThenRemoved(first)
                            }
                            _ => FsEvent::CreatedThenRemoved(p),
                        });
                    } else {
                        out.push(Some(FsEvent::Remove(p)));
                    }
                }
                FsEvent::Rename(a, b) => {
                    if let Some(i) =
                        find_last(&out, &|e| matches!(e, FsEvent::RenameFrom(q) if *q == a))
                    {
                        out[i] = None;
                    }
                    if let Some(i) =
                        find_last(&out, &|e| matches!(e, FsEvent::RenameTo(q) if *q == b))
                    {
                        out[i] = None;
                    }
                    if let Some(i) = find_last(&out, &|e| is_born_at(e, &a)) {
                        out[i] = Some(match out[i].take() {
                            Some(FsEvent::CreatedThenRenamed(first, _)) => {
                                FsEvent::CreatedThenRenamed(first, b)
                            }
                            _ => FsEvent::CreatedThenRenamed(a, b),
                        });
                    } else if let Some(i) =
                        find_last(&out, &|e| matches!(e, FsEvent::Rename(_, q) if *q == a))
                            // The cycle guard: not when a rename still to be
                            // applied (a later index) starts from `b`.
                            .filter(|&i| {
                                !out.iter().skip(i + 1).any(
                                    |e| matches!(e, Some(FsEvent::Rename(src, _)) if *src == b),
                                )
                            })
                    {
                        let Some(FsEvent::Rename(x, _)) = out[i].clone() else { unreachable!() };
                        out[i] = Some(FsEvent::Rename(x, b));
                    } else {
                        out.push(Some(FsEvent::Rename(a, b)));
                    }
                }
                FsEvent::ModifyData(p) => {
                    let redundant = find_last(&out, &|e| {
                        is_born_at(e, &p) || matches!(e, FsEvent::ModifyData(q) if *q == p)
                    })
                    .is_some();
                    if !redundant {
                        out.push(Some(FsEvent::ModifyData(p)));
                    }
                }
                FsEvent::ModifyMeta(p) => {
                    let redundant = find_last(&out, &|e| {
                        is_born_at(e, &p) || matches!(e, FsEvent::ModifyMeta(q) if *q == p)
                    })
                    .is_some();
                    if !redundant {
                        out.push(Some(FsEvent::ModifyMeta(p)));
                    }
                }
                other => out.push(Some(other)),
            }
        }
        out.into_iter().flatten().collect()
    }

    /// Deterministic fuzz: thousands of random event streams over a tiny path
    /// alphabet, asserting the index-based `compact` equals the reference. A
    /// small alphabet maximises collisions (the interesting compaction cases).
    #[test]
    fn compact_matches_reference() {
        // A dependency-free LCG (numerical recipes constants).
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = |n: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) % n
        };
        let paths = ["/a", "/b", "/c"];
        for _ in 0..50_000 {
            let len = next(13) as usize; // 0..=12 events
            let mut events = Vec::with_capacity(len);
            for _ in 0..len {
                let p = RelPath::from(paths[next(paths.len() as u64) as usize]);
                let q = RelPath::from(paths[next(paths.len() as u64) as usize]);
                events.push(match next(7) {
                    0 => FsEvent::Create(p),
                    1 => FsEvent::Remove(p),
                    2 => FsEvent::Rename(p, q),
                    3 => FsEvent::RenameFrom(p),
                    4 => FsEvent::RenameTo(p),
                    5 => FsEvent::ModifyData(p),
                    _ => FsEvent::ModifyMeta(p),
                });
            }
            assert_eq!(
                compact(events.clone()),
                compact_reference(events.clone()),
                "divergence on {events:?}"
            );
        }
    }

    // ── flush_summary ──────────────────────────────────────────────────────

    #[test]
    fn a_summary_names_what_the_flush_saw_and_what_it_wrote() {
        let listed = vec![describe(&create("/a.txt"))];
        let line = flush_summary("photos", 1, &listed, 1, 0, Duration::from_millis(12));
        assert_eq!(line, "flush on photos: 1 event in 12 ms -> 1 write; create /a.txt");
    }

    #[test]
    fn a_summary_says_when_nothing_was_written_and_why() {
        // The answer to "why is there a flush when nothing happened": the
        // events were real, they were simply all ignored.
        let listed = vec![describe(&mmeta("/x")), describe(&mdata("/y"))];
        let line = flush_summary("photos", 2, &listed, 0, 2, Duration::from_millis(3));
        assert_eq!(
            line,
            "flush on photos: 2 events in 3 ms -> nothing written (2 ignored); \
             touched /x, modified /y"
        );
    }

    #[test]
    fn a_summary_lists_a_few_events_and_counts_the_rest() {
        let events = [create("/a"), mdata("/b"), rename("/c", "/d"), remove("/e")];
        let listed: Vec<String> = events.iter().take(SUMMARY_EVENTS).map(describe).collect();
        let line = flush_summary("photos", events.len(), &listed, 2, 0, Duration::from_millis(40));
        assert_eq!(
            line,
            "flush on photos: 4 events in 40 ms -> 2 writes; \
             create /a, modified /b, rename /c -> /d (+1 more)"
        );
    }
}
