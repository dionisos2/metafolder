//! In-memory daemon state: the set of loaded repositories.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use metafolder_core::sync::MutexExt;
use serde::Serialize;
use uuid::Uuid;

use crate::config::RepoConfig;
use crate::daemon_config::DaemonSettings;
use crate::error::ApiError;
use crate::executor::FlushProgress;
use crate::forest::Forest;
use crate::phase::{Phase, Watchdog};
use crate::reconcile::ProgressFn;
use crate::repo::{self, OpenedRepo, RepoLocator};

/// How long one filesystem event must take before the load report names it
/// with its cost. Below it the event is ordinary and saying so would drown the
/// one that is not.
const SLOW_EVENT: std::time::Duration = std::time::Duration::from_secs(1);

/// The published rule index of a repository, with the two counters that say
/// whether the ingest thread may filter against it (doc "Event batching").
#[derive(Default)]
struct RulesSlot {
    rules: Option<Arc<crate::eligibility::WatchRules>>,
    /// The HEAD the rules are known to describe: the one they were read at, or
    /// a later one whose writes moved no rule.
    valid_at: Option<Option<i64>>,
    /// Bumped by the ingest thread once it has buffered a batch holding an
    /// event that touches a rule (a move or removal of a rule-carrying
    /// directory or of one of its ancestors).
    touched: u64,
    /// The `touched` a flush read *before* draining the buffer, recorded once
    /// that flush committed and the rules were re-read: every touching event
    /// counted in it has been applied.
    covered: u64,
}

/// One loaded repository. The store sits behind its own mutex; blocking work
/// runs in `spawn_blocking`.
pub struct RepoState {
    pub conn: Mutex<crate::store::Handle>,
    tree: Forest,
    pub config: RepoConfig,
    /// The repository's display name. Starts at `config.name` but is mutable
    /// (rename, doc "Repository endpoints") — persisted to `config.json` and
    /// the single source of truth for uniqueness and the repo listing.
    pub name: Mutex<String>,
    pub metafolder_dir: PathBuf,
    pub case_insensitive: bool,
    /// Watcher + executor; None until started (or in unit tests).
    pub handles: Mutex<Option<RepoHandles>>,
    /// Loaded user schema; replaced atomically on reload (doc "Schema").
    pub schema: Mutex<Option<crate::schema::CompiledSchema>>,
    /// The per-repo embedded-metadata extraction map (doc "The metadata map").
    /// Read by `load_config`; empty until then, so a `RepoState` that never
    /// loaded its configuration extracts nothing.
    pub metadata_map: Mutex<crate::metadata_map::MetadataMap>,
    /// Coordinated-revert lock (doc "Filesystem coordination"): `Some` while a
    /// coordinated revert is in progress, carrying the operations `start`
    /// fixed. Never persisted — a crash restarts unlocked.
    pub revert_lock: Mutex<Option<RevertLock>>,
    /// Observable background tasks for this repository (doc "Tasks"). In memory,
    /// separate from `conn` so progress reads never block behind a running
    /// reconcile.
    pub tasks: crate::tasks::TaskRegistry,
    /// The repository's declared mount points as of the last read that could
    /// take the repository (doc "Mount status"). Filled by the
    /// load and refreshed by every unblocked `GET …/mounts`; served as it stands
    /// while a long write holds the connection, where waiting for it would buy
    /// no freshness — a writer in flight has committed
    /// nothing, so this *is* the committed set.
    declared_mounts: Mutex<Arc<Vec<crate::mount::DeclaredMount>>>,
    /// Percentage of the kernel's watch limit this repository may spend
    /// (`[settings] watch-budget-share`).
    watch_budget_share: u8,
    /// Where the fanotify broker is probed at load (`[settings] watchd-socket`).
    watchd_socket: PathBuf,
    /// This repository, weakly: what a placement hands the thread that records
    /// its frontier, since the placement runs under the store's lock and the
    /// record is a write (see [`Self::refresh_watches`]). Set when the watcher
    /// starts — no watcher, no placement.
    this: std::sync::OnceLock<std::sync::Weak<RepoState>>,
    /// The kernel refused watches while this daemon was still under its own
    /// ceiling: another program holds the budget. A *state*, not a message —
    /// it lasts as long as the condition, so a client can keep it on screen
    /// (doc "The watch budget").
    starved_watches: std::sync::atomic::AtomicBool,
    /// Subtree roots carrying `mfr_watch_exceeded = true`, counted at each
    /// placement (see [`RepoState::exceeded_dirs`]).
    exceeded_dirs: std::sync::atomic::AtomicUsize,
    /// Whether the repository can serve data. False from the moment it is
    /// registered until [`RepoState::warm`] has built the accelerators and
    /// started the watcher. The accelerators are not optional — the query
    /// engine and the executor both run against them — so a repository that is
    /// not warm cannot answer slowly, it cannot answer at all: data endpoints
    /// return `503` while this is false (doc "Creating and loading a repository").
    ready: std::sync::atomic::AtomicBool,
    /// Quiet period the executor waits out before flushing (`[settings]
    /// watch-quiet-period-ms`). Held here so warming a repository needs nothing
    /// but the repository.
    watch_quiet_period: std::time::Duration,
    /// The watcher's buffered filesystem events, awaiting a flush
    /// (doc "Event batching"). In memory, deliberately: a daemon
    /// that is down misses every event anyway, and closing *that* gap needs a
    /// reconcile — which closes this one too. Persisting the buffer bought no
    /// coherence, cost a transaction on the watcher's hot path, and made a batch
    /// the executor could not apply outlive a restart.
    pub pending: Mutex<Vec<(crate::executor::FsEvent, Option<i64>)>>,
    /// How many events the watcher delivered under each path since the load
    /// (doc "Watch activity"). In memory, like the buffer, and
    /// separate from `conn`: counting is on the ingest path and reading it must
    /// answer while a flush holds the connection.
    pub watch_activity: Mutex<crate::watch_activity::WatchActivity>,
    /// The files waiting for their hash to be refreshed (doc "Content hashes
    /// kept fresh"), filled by the flush and reconcile, drained by the worker.
    pub hash_queue: crate::hashing::HashQueue,
    /// When the repository last had activity, which the folding worker waits
    /// out (doc "Folding in idle time").
    pub activity: Arc<crate::folding::Activity>,
    /// The rule index (doc "The watch rule index") and how far the
    /// ingest filter may trust it. Behind its own lock, held for a pointer copy:
    /// the ingest thread reads it without ever waiting for the connection.
    watch_rules: Mutex<RulesSlot>,
    /// How much history this repository's event log keeps behind HEAD: its own
    /// `config.json` override where set, the daemon's `[settings]` otherwise.
    /// Applied by every writer built through [`Self::writer`].
    log_retention: crate::log::Retention,
    /// The most records a write of each kind changes one at a time
    /// (`mass-write-threshold-*`, doc "Mass writes in the store").
    /// Set again by a calibration asked to write ([`Self::set_mass_write_thresholds`]).
    mass_write_threshold: Mutex<crate::log::MassThresholds>,
    /// Held while `config.json` is read back, changed and written, so that
    /// two such writes never lose each other's change.
    config_write: Mutex<()>,
    /// Mass-orphan circuit breaker (`[settings] orphan-cascade-limit`), read by
    /// the executor before applying a cascade.
    pub orphan_cascade_limit: usize,
    /// Ingestion of filesystem events is paused (doc "Pausing the watcher"): the watcher keeps
    /// buffering events into
    /// `pending_operation`, the executor applies none until a resume. Set by
    /// stopping a flush, and by `POST /watch/pause`. In memory like the task
    /// registry: a reload or a restart starts ingesting again.
    pub ingestion_paused: std::sync::atomic::AtomicBool,
    /// Paths whose events the executor keeps buffered until they are released
    /// (doc "Running a sync"): a sync run holds a linked file it is replacing,
    /// so that no flush applies the old file's departure before the new one
    /// takes its name. In memory: a reload releases everything; nothing
    /// expires on its own, a run that died is cleared by `mf watch release`.
    held_paths: Mutex<std::collections::BTreeSet<crate::relpath::RelPath>>,
    /// Where this repository's slow operations are written (doc "Slow log").
    /// Held per repository because the log lives inside it, and shared as an
    /// `Arc` because every instrumented path takes a clone.
    pub slowlog: Arc<metafolder_core::slowlog::Recorder>,
    /// The root directory's identity (`st_dev`, `st_ino`) when the repository
    /// was opened: what tells the root moved, removed or replaced from a root
    /// still there (doc "When the root moves"). `None` where it could not be
    /// read then, and nothing is checked.
    root_identity: Option<metafolder_core::file_identity::FileIdentity>,
    /// The root was found gone ([`RepoState::root_present`]). Sticky: the
    /// repository stays frozen until it is loaded again, even if the root
    /// comes back.
    root_lost: std::sync::atomic::AtomicBool,
    /// What finding the root lost sets off: the [`AppState`] holding this
    /// repository unloads it (see [`AppState::register`]). Unset in a
    /// repository built outside one (unit tests): it is only frozen.
    on_root_lost: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Asked to be held in memory (`POST /repos/load` with `in_memory`, doc
    /// "Holding a repository in memory"): the warmup reads the store in.
    in_memory: std::sync::atomic::AtomicBool,
    /// What the store holds in memory, once read in: read by [`Self::info`]
    /// without waiting on the store.
    residency: std::sync::OnceLock<crate::kvstore::memory::ResidencyHandle>,
    /// Where a store held in memory is copied (`[settings] memory-dir`).
    memory_dir: PathBuf,
    /// Why the repository was taken out of service, when it was for another
    /// reason than its root going away (see [`Self::take_out_of_service`]).
    lost_message: std::sync::OnceLock<String>,
}

/// State of an in-progress coordinated revert. It suspends the watcher's
/// execution and refuses writes: a client is about to move files, and the
/// metadata explaining those moves is not written yet (doc "Filesystem
/// coordination").
pub struct RevertLock {
    /// The operations `start` fixed. `commit` may only narrow this set, never
    /// widen it.
    pub ops: Vec<i64>,
    /// The log context the revert undoes whole, when its target was one (doc "Log context
    /// summaries").
    pub log_context: Option<i64>,
}

/// The pair stores a repository hosts close with it (doc "The sync database").
impl Drop for RepoState {
    fn drop(&mut self) {
        crate::sync::forget_under(&self.internal_dir());
    }
}

impl RepoState {
    /// Absolute path of `.metafolder/internal/` — the part of the
    /// repository excluded from tracking (watcher and reconcile, through
    /// [`Self::untracked`]).
    pub fn internal_dir(&self) -> PathBuf {
        self.metafolder_dir.join(repo::INTERNAL_DIR)
    }

    /// What the watcher and reconcile never track: [`Self::internal_dir`],
    /// and for a borrowed copy the remote's `internal/` too, which sits in
    /// the root it watches (doc "Cross-machine sync").
    pub fn untracked(&self) -> crate::untracked::Untracked {
        let own = crate::untracked::Untracked::new(self.internal_dir());
        match &self.config.borrowed {
            Some(b) => own.with(b.metafolder.join(repo::INTERNAL_DIR)),
            None => own,
        }
    }

    /// Builds a `RepoState`, applying the tunable daemon settings (log
    /// retention, watcher quiet period).
    pub fn from_opened_with(opened: OpenedRepo, settings: &DaemonSettings) -> Self {
        let repo_uuid = opened.config.repo_uuid;
        let name = Mutex::new(opened.config.name.clone());
        let log_retention = opened.config.log_retention(settings.log_retention());
        let mass_write_threshold =
            opened.config.mass_write_thresholds(settings.mass_write_thresholds());
        let root_identity = root_identity_of(&opened.config.root);
        let slow_dir =
            metafolder_core::slowlog::slow_dir(&opened.metafolder_dir.join(repo::INTERNAL_DIR));
        let slowlog = Arc::new(
            metafolder_core::slowlog::Recorder::new(
                Some(slow_dir),
                "daemon",
                settings.slow_operation_threshold_ms,
            )
            .with_reads_threshold(settings.slow_operation_reads_threshold)
            .with_read_threshold(settings.slow_read_threshold_ms),
        );
        Self {
            conn: Mutex::new(opened.conn),
            // No forest in memory: the store answers (doc "The forest in the store").
            tree: Forest::new(opened.case_insensitive),
            config: opened.config,
            name,
            metafolder_dir: opened.metafolder_dir,
            case_insensitive: opened.case_insensitive,
            handles: Mutex::new(None),
            schema: Mutex::new(None),
            metadata_map: Mutex::new(crate::metadata_map::MetadataMap::default()),
            revert_lock: Mutex::new(None),
            tasks: crate::tasks::TaskRegistry::new(repo_uuid),
            declared_mounts: Mutex::new(Arc::new(Vec::new())),
            ready: std::sync::atomic::AtomicBool::new(false),
            watch_budget_share: settings.watch_budget_share,
            watchd_socket: settings.watchd_socket.clone(),
            this: std::sync::OnceLock::new(),
            starved_watches: std::sync::atomic::AtomicBool::new(false),
            exceeded_dirs: std::sync::atomic::AtomicUsize::new(0),
            watch_quiet_period: settings.watch_quiet_period(),
            pending: Mutex::new(Vec::new()),
            watch_activity: Mutex::new(crate::watch_activity::WatchActivity::new(
                metafolder_core::date::now_ms(),
                crate::watch_activity::DEFAULT_CAP,
            )),
            hash_queue: crate::hashing::HashQueue::default(),
            activity: Arc::default(),
            watch_rules: Mutex::new(RulesSlot::default()),
            orphan_cascade_limit: settings.orphan_cascade_limit,
            log_retention,
            mass_write_threshold: Mutex::new(mass_write_threshold),
            config_write: Mutex::new(()),
            ingestion_paused: std::sync::atomic::AtomicBool::new(false),
            held_paths: Mutex::new(std::collections::BTreeSet::new()),
            slowlog,
            root_identity,
            root_lost: std::sync::atomic::AtomicBool::new(false),
            on_root_lost: std::sync::OnceLock::new(),
            in_memory: std::sync::atomic::AtomicBool::new(false),
            residency: std::sync::OnceLock::new(),
            memory_dir: settings.memory_dir.clone(),
            lost_message: std::sync::OnceLock::new(),
        }
    }

    /// Asks the warmup to read the store into memory (doc "Holding a
    /// repository in memory"). Before [`Self::warm`]: asked later, nothing reads it in.
    pub fn hold_in_memory(&self) {
        self.in_memory.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether it was loaded to be held in memory.
    pub fn held_in_memory(&self) -> bool {
        self.in_memory.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether the root is still the directory the repository was opened on.
    /// Once it is not — moved, removed, unmounted, or another directory in its
    /// place — the repository is frozen for good, then unloaded by the
    /// [`AppState`] holding it (doc "When the root moves"):
    /// every path under the old root reads as gone, and acting on that would
    /// orphan the whole repository. Following the root is deliberately not
    /// done: `mf repo load <new root>` resumes it, explicitly.
    pub fn root_present(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.root_lost.load(Ordering::Acquire) {
            return false;
        }
        let Some(expected) = self.root_identity else { return true };
        if root_identity_of(&self.config.root) == Some(expected) {
            return true;
        }
        self.take_out_of_service(None);
        false
    }

    /// Takes the repository out of service for good, then has the
    /// [`AppState`] holding it unload it, listing it as lost (doc "When the
    /// root moves"): its root went away (`None`), or — `message` — its store
    /// can no longer be trusted (doc "Holding a repository in memory").
    pub fn take_out_of_service(&self, message: Option<String>) {
        use std::sync::atomic::Ordering;
        if let Some(message) = message {
            let _ = self.lost_message.set(message);
        }
        if !self.root_lost.swap(true, Ordering::AcqRel) {
            crate::diagnostics::warn_for("repo", self.root_lost_message(), self.uuid());
            if let Some(unload) = self.on_root_lost.get() {
                unload();
            }
        }
    }

    /// What a request to a repository taken out of service is told: why.
    pub fn root_lost_message(&self) -> String {
        if let Some(message) = self.lost_message.get() {
            return format!("repository '{}' is out of service: {message}", self.name());
        }
        format!(
            "the root of repository '{}' is no longer at {} (moved, removed or unmounted): \
             the repository is frozen, nothing is recorded or orphaned for it — if it moved, \
             load it where it is now: `mf repo load <its new root>` (an external .metafolder: \
             correct `root` in its config.json, then `mf repo load --metafolder <dir>`)",
            self.name(),
            self.config.root.display()
        )
    }

    /// Opens a logged write on this repository. The only way a loaded
    /// repository is written: it is what applies the configured log retention,
    /// so a path that reaches for [`crate::log::Writer::begin`] directly keeps
    /// the whole history whatever the configuration says.
    ///
    /// Refused with `423` while a coordinated revert holds the repository
    /// (doc "Filesystem coordination"). Asked here, with the store in hand —
    /// `revert/start` takes the lock under the store too — and not only when
    /// the work was asked for: a task checked when it was started, before it
    /// had the store, and wrote under a lock taken in between.
    pub fn writer<'c>(
        &self,
        conn: &'c mut dyn crate::store::Database,
        context: crate::log::WriteContext,
    ) -> anyhow::Result<crate::log::Writer<'c>> {
        if self.is_revert_locked() {
            return Err(crate::error::DomainError::Locked(
                "repository is in a coordinated revert; commit or abort it first".into(),
            )
            .into());
        }
        let mut writer = crate::log::Writer::begin_in(conn, context, self.log_retention)?;
        writer.set_mass_thresholds(self.mass_write_thresholds());
        Ok(writer)
    }

    /// [`Self::writer`] for the one write a revert lock lets through: the
    /// revert's own commit.
    pub fn revert_writer<'c>(
        &self,
        conn: &'c mut dyn crate::store::Database,
        context: crate::log::WriteContext,
    ) -> anyhow::Result<crate::log::Writer<'c>> {
        let mut writer = crate::log::Writer::begin_in(conn, context, self.log_retention)?;
        writer.set_mass_thresholds(self.mass_write_thresholds());
        Ok(writer)
    }

    /// This repository's effective log retention.
    pub fn log_retention(&self) -> crate::log::Retention {
        self.log_retention
    }

    /// The repository's current (mutable) display name.
    pub fn name(&self) -> String {
        self.name.lock_recover().clone()
    }

    /// This repository's uuid, as diagnostics and tasks spell it.
    pub fn uuid(&self) -> Uuid {
        self.config.repo_uuid
    }

    /// This repository's listing info (the `GET /repos` / `GET /repos/:repo`
    /// shape), reading the live name.
    pub fn info(&self) -> RepoInfo {
        RepoInfo {
            repo_uuid: self.config.repo_uuid,
            name: self.name(),
            root: self.config.root.clone(),
            internal_dir: self.internal_dir(),
            created_at: self.config.created_at,
            system: self.config.system,
            lost: self.root_lost.load(std::sync::atomic::Ordering::Acquire),
            lost_reason: self.lost_message.get().cloned(),
            in_memory: self.residency.get().and_then(|handle| handle.get()),
            ready: self.is_ready(),
            borrowed_from: self.config.borrowed.as_ref().map(|b| b.metafolder.clone()),
            mass_write_thresholds: self.mass_write_thresholds(),
        }
    }

    /// Renames the repository: rewrites `config.json` with the new name, then
    /// swaps the in-memory name. Uniqueness is enforced by the caller
    /// ([`AppState::rename_repo`]).
    pub fn rename(&self, new_name: String) -> anyhow::Result<()> {
        self.update_config(|cfg| cfg.name = new_name.clone())?;
        *self.name.lock_recover() = new_name;
        Ok(())
    }

    /// Changes `config.json` as it is on disk now — not as it was loaded: a
    /// change written since the load (a calibration's thresholds) stays.
    fn update_config(&self, change: impl FnOnce(&mut RepoConfig)) -> anyhow::Result<()> {
        let _held = self.config_write.lock_recover();
        let mut cfg = RepoConfig::read(&self.metafolder_dir)?;
        change(&mut cfg);
        cfg.write(&self.metafolder_dir)
    }

    /// The most records a write of each kind changes one at a time.
    pub fn mass_write_thresholds(&self) -> crate::log::MassThresholds {
        *self.mass_write_threshold.lock_recover()
    }

    /// Sets this repository's thresholds in `config.json`, and in force for
    /// the next writes (doc "Calibrating the mass-write thresholds").
    pub fn set_mass_write_thresholds(&self, t: crate::log::MassThresholds) -> anyhow::Result<()> {
        self.update_config(|cfg| cfg.set_mass_write_thresholds(t))?;
        *self.mass_write_threshold.lock_recover() = t;
        Ok(())
    }
    /// The rule index, current as of the connection's HEAD: re-read when a
    /// write since the last read may have moved a rule, and published for
    /// the ingest thread. One `log_head` read when nothing changed.
    pub fn watch_rules(
        &self,
        conn: &dyn crate::store::Store,
    ) -> anyhow::Result<Arc<crate::eligibility::WatchRules>> {
        let head = conn.head()?;
        {
            let slot = self.watch_rules.lock_recover();
            if let (Some(rules), Some(valid_at)) = (&slot.rules, slot.valid_at) {
                if valid_at == head {
                    return Ok(rules.clone());
                }
            }
        }
        let _phase = metafolder_core::slowlog::phase("rules.load");
        let rules = Arc::new(crate::eligibility::WatchRules::load(conn, self.case_insensitive)?);
        let mut slot = self.watch_rules.lock_recover();
        slot.rules = Some(rules.clone());
        slot.valid_at = Some(rules.head());
        Ok(rules)
    }

    /// Brings the rule index in step with a write just committed: re-read
    /// when it wrote a rule or moved a metarecord a rule depends on, otherwise
    /// only re-stamped with the new HEAD. A failure is logged — the next reader
    /// re-reads.
    fn settle_watch_rules(
        &self,
        conn: &dyn crate::store::Store,
        effects: &crate::log::WriteEffects,
    ) {
        let moved_a_rule = {
            let slot = self.watch_rules.lock_recover();
            match &slot.rules {
                None => return, // Never read: the first reader will.
                Some(rules) => {
                    effects.touches_watch()
                        || effects
                            .moved_cells()
                            .iter()
                            .any(|c| c.field == "mfr_path" && rules.affects(c.uuid))
                }
            }
        };
        let result = if moved_a_rule {
            let _phase = metafolder_core::slowlog::phase("settle.rules");
            crate::eligibility::WatchRules::load(conn, self.case_insensitive).map(|rules| {
                let mut slot = self.watch_rules.lock_recover();
                slot.valid_at = Some(rules.head());
                slot.rules = Some(Arc::new(rules));
            })
        } else {
            conn.head().map(|head| {
                let mut slot = self.watch_rules.lock_recover();
                // Only a stamp that described the state this write started
                // from moves forward: one already behind (a write that did
                // not settle, such as a flush) stays behind, and the next
                // reader re-reads.
                if slot.valid_at == Some(effects.base_head()) {
                    slot.valid_at = Some(head);
                }
            })
        };
        if let Err(e) = result {
            self.watch_rules.lock_recover().valid_at = None;
            crate::diagnostics::warn_for(
                "watcher",
                format!("could not bring the watch rules up to the new write: {e:#}"),
                self.uuid(),
            );
        }
    }

    /// What the ingest thread filters with: the published rules, and whether
    /// they can be trusted to drop ineligible events — not while a buffered
    /// event that moves a rule is waiting for its flush.
    pub fn ingest_rules(&self) -> (Option<Arc<crate::eligibility::WatchRules>>, bool) {
        let slot = self.watch_rules.lock_recover();
        (slot.rules.clone(), slot.touched <= slot.covered)
    }

    /// Records that a batch touching a rule has been buffered: filtering stays
    /// off until a flush that drained it has committed ([`Self::rules_covered`]).
    pub fn rules_touched(&self) {
        self.watch_rules.lock_recover().touched += 1;
    }

    /// The touch count a flush reads *before* draining the buffer.
    pub fn rules_touch_mark(&self) -> u64 {
        self.watch_rules.lock_recover().touched
    }

    /// A flush that read `mark` before draining has committed, and the rules
    /// were re-read after it: the touching events it counted are in them.
    /// Whether the flush drained any — it may have moved a rule, and the
    /// watches placed since then were placed against the old ones.
    pub fn rules_covered(&self, mark: u64) -> bool {
        let mut slot = self.watch_rules.lock_recover();
        let drained = mark > slot.covered;
        slot.covered = slot.covered.max(mark);
        drained
    }

    /// The repository's forest lookups. A copy: they hold nothing but the
    /// case sensitivity and read the store on every call, so there is nothing
    /// to share or to lock.
    pub fn tree(&self) -> Forest {
        self.tree
    }

    /// The resident declared mount points (see the field): the answer
    /// `GET …/mounts` falls back on while the repository is busy.
    pub fn declared_mounts(&self) -> Arc<Vec<crate::mount::DeclaredMount>> {
        Arc::clone(&self.declared_mounts.lock_recover())
    }

    /// Replaces the resident declared mount points with a set just read from
    /// the database. Takes the `Arc` the caller keeps, so the answer it serves
    /// and the one it leaves behind are the same snapshot.
    pub fn set_declared_mounts(&self, mounts: Arc<Vec<crate::mount::DeclaredMount>>) {
        *self.declared_mounts.lock_recover() = mounts;
    }

    /// True while a coordinated revert holds the lock.
    pub fn is_revert_locked(&self) -> bool {
        self.revert_lock.lock_recover().is_some()
    }

    /// True while filesystem-event ingestion is paused for this repository.
    pub fn is_ingestion_paused(&self) -> bool {
        self.ingestion_paused.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Pauses ingestion and stops the flush in progress, if any: the running
    /// flush observes the cancellation at its next event, abandons the group it
    /// was applying and leaves the whole batch buffered. Returns whether a
    /// flush was actually asked to stop.
    pub fn pause_ingestion(&self) -> bool {
        self.ingestion_paused.store(true, std::sync::atomic::Ordering::Relaxed);
        match self.tasks.active_id(crate::tasks::TaskKind::Flush) {
            Some(id) => self.tasks.request_cancel(id) == crate::tasks::CancelOutcome::Requested,
            None => false,
        }
    }

    /// Holds `paths`: their events stay buffered until released.
    pub fn hold_paths(&self, paths: &[crate::relpath::RelPath]) {
        self.held_paths.lock_recover().extend(paths.iter().cloned());
    }

    /// Releases `paths` — every held path for `None` — and pings the executor,
    /// so what they held is applied after the usual quiet period.
    pub fn release_paths(&self, paths: Option<&[crate::relpath::RelPath]>) {
        {
            let mut held = self.held_paths.lock_recover();
            match paths {
                Some(paths) => paths.iter().for_each(|p| {
                    held.remove(p);
                }),
                None => held.clear(),
            }
        }
        let handles = self.handles.lock_recover();
        if let Some(handles) = handles.as_ref() {
            handles.executor.pinger().ping();
        }
    }

    /// The held paths, in order.
    pub fn held_paths(&self) -> Vec<crate::relpath::RelPath> {
        self.held_paths.lock_recover().iter().cloned().collect()
    }

    /// Resumes ingestion and pings the executor, so what accumulated while
    /// paused is flushed after the usual quiet period. No-op when not paused.
    pub fn resume_ingestion(&self) {
        self.ingestion_paused.store(false, std::sync::atomic::Ordering::Relaxed);
        let handles = self.handles.lock_recover();
        if let Some(handles) = handles.as_ref() {
            handles.executor.pinger().ping();
        }
    }

    /// Brings this repository's in-memory state back in step with a write
    /// that has just been committed on `conn`: the watch rules and, when the
    /// write changed the watched scope, the watch set. The forest and the query
    /// index need nothing — they are the store's own, derived in the write's
    /// transaction.
    pub fn settle(
        &self,
        conn: &dyn crate::store::Store,
        effects: &crate::log::WriteEffects,
    ) -> anyhow::Result<()> {
        self.settle_watch_rules(conn, effects);
        if effects.touches_watch() {
            let _phase = metafolder_core::slowlog::phase("settle.watches");
            self.refresh_watches(conn);
        }
        Ok(())
    }

    /// Recomputes the watcher's eligible-directory set after a manual write that
    /// changed `mf_watch`/`mf_ignore` (doc "Watch and ignore fields"),
    /// so a subtree just made eligible starts being watched immediately (and one
    /// just excluded stops). No-op when the watcher is not running (unit tests,
    /// or a repository being torn down). `conn` is the already-locked
    /// connection.
    pub fn refresh_watches(&self, conn: &dyn crate::store::Store) -> usize {
        let _scope = crate::diagnostics::in_repo(self.uuid());
        // The ingest filter reads the published rules: a write that restored
        // or took away a rule without settling must not leave it filtering
        // against the old ones.
        if let Err(err) = self.watch_rules(conn) {
            crate::diagnostics::warn_for(
                "watcher",
                format!("could not re-read the watch rules: {err:#}"),
                self.uuid(),
            );
        }
        let cap = crate::watcher::budget_cap_for(self.watch_budget_share);
        // The walk runs on a copy of the handle, not under `handles`: it reads
        // every eligible directory — seconds on a large tree — and `GET /watch`
        // takes that lock, while the GUI polls it through a load. Two
        // placements cannot overlap anyway: each caller holds the store's lock.
        let Some(watcher) = self.handles.lock_recover().as_ref().map(|h| h.watcher.clone()) else {
            return 0;
        };
        let placement =
            watcher.refresh(conn, &self.tree(), &self.config.root, &self.untracked(), cap);
        if !placement.frontier.is_empty() {
            // Not here: every caller holds the store's lock (`conn` is its
            // guard), and recording is a write that takes it — a deadlock of the
            // whole repository the first time the budget ran out on a load or
            // after a rule change. The record waits for the lock on its own
            // thread, holding the repository weakly; its write settles like any
            // other, and the marked subtrees leave the next placement's frontier.
            if let Some(this) = self.this.get().cloned() {
                let frontier = placement.frontier;
                std::thread::spawn(move || {
                    if let Some(repo) = this.upgrade() {
                        repo.record_watch_frontier(&frontier);
                    }
                });
            }
        }
        self.starved_watches.store(placement.starved > 0, std::sync::atomic::Ordering::Relaxed);
        let excluded = crate::lookup::holding(
            conn,
            crate::eligibility::WATCH_EXCEEDED,
            &metafolder_core::metarecord::Value::Bool(true),
        )
        .map_or(0, |v| v.len());
        self.exceeded_dirs.store(excluded, std::sync::atomic::Ordering::Relaxed);
        placement.watched
    }

    /// The mount points at `points` came, went or changed volume (doc
    /// "Offline subtrees"): what was watched at and under them was another
    /// directory, and the watch set is placed again — the mount table read
    /// afresh, a drive plugged in is live and one unplugged frozen.
    pub fn mounts_changed(&self, points: &[std::path::PathBuf]) {
        // Not a request: it names itself (doc "What the slow log records").
        let _timed = metafolder_core::slowlog::begin(self.slowlog.clone(), "watcher.remount");
        let conn = metafolder_core::slowlog::timed("wait:conn", || self.conn.lock_recover());
        let Some(watcher) = self.handles.lock_recover().as_ref().map(|h| h.watcher.clone()) else {
            return;
        };
        watcher.remounted(points);
        self.refresh_watches(&conn);
    }

    /// Records the subtree roots the watch budget could not afford, as
    /// `mfr_watch_exceeded = true` (doc "The watch budget").
    ///
    /// Only the frontier reaches here — the subtrees the placement did not
    /// enter — so a repository too large to watch does not also pay one write
    /// per directory to say so.
    pub fn record_watch_frontier(&self, frontier: &[crate::relpath::RelPath]) {
        let mut conn = self.conn.lock_recover();
        let cache = self.tree();
        // Settled like any other write: the rule index learns the new
        // exclusions, and the placement it sets off counts them.
        let written = write_watch_frontier(self, &mut conn, &cache, &self.config.root, frontier)
            .and_then(|effects| self.settle(&**conn, &effects));
        if let Err(err) = written {
            crate::diagnostics::warn_for(
                "watcher",
                format!("could not record the watch frontier: {err:#}"),
                self.uuid(),
            );
        }
    }

    /// Directories currently watched — one inotify watch each, on a budget
    /// shared with every other program on the machine that watches files.
    pub fn watched_dirs(&self) -> usize {
        self.handles.lock_recover().as_ref().map_or(0, |h| h.watcher.watched())
    }

    /// The active watch source's wire name — `GET /watch`'s `backend`
    /// (doc "Watch sources and regimes"). While the watcher is
    /// not running (unit tests, a repository being torn down) the platform's
    /// notify backend is named, so the view still answers.
    /// Why this repository is not on the fanotify broker, when it is not
    /// (`GET /watch` `backend_reason`); `None` on the broker, or before the
    /// watcher started.
    pub fn watch_backend_reason(&self) -> Option<String> {
        self.handles
            .lock_recover()
            .as_ref()
            .and_then(|h| h.watcher.backend_reason().map(str::to_string))
    }

    pub fn watch_backend(&self) -> &'static str {
        self.handles
            .lock_recover()
            .as_ref()
            .map_or_else(crate::watcher::inotify::platform_backend_name, |h| h.watcher.backend())
    }

    /// Whether the watch-budget vocabulary applies to this repository's source
    /// (doc "Watch sources and regimes"): `watch_budget` and
    /// `watched_dirs` carry nothing under the coverage regime, where one
    /// registration covers the tree and there is no per-directory state.
    pub fn watch_budget_regime(&self) -> bool {
        self.handles
            .lock_recover()
            .as_ref()
            .is_none_or(|h| h.watcher.regime() == crate::watcher::Regime::Budget)
    }

    /// The filesystems mounted beneath the root that the fanotify broker
    /// cannot cover, watched with inotify instead (doc "Uncovered mounts").
    pub fn watch_gaps(&self) -> Vec<crate::watcher::Gap> {
        self.handles.lock_recover().as_ref().map_or_else(Vec::new, |h| h.watcher.gaps())
    }

    /// The absolute paths of the directories currently watched, as a snapshot
    /// (what `POST /watch/check` answers against). Empty while the repository's
    /// watcher is not running.
    pub fn watched_dir_set(&self) -> HashSet<PathBuf> {
        self.handles.lock_recover().as_ref().map_or_else(HashSet::new, |h| h.watcher.watched_set())
    }

    /// Prepares a freshly loaded repository to serve: reads its declared mount
    /// points. There is nothing else to warm — the queries and the forest are
    /// answered by the store itself (doc "Storage") — but the load
    /// is still reported through `progress` `(phase, done, total)`, a no-op
    /// for the synchronous callers (startup auto-load, `init`).
    pub fn warmup(&self, progress: ProgressFn) -> Result<(), ApiError> {
        let mut conn = metafolder_core::slowlog::timed("wait:conn", || self.conn.lock_recover());
        progress("mounts", None, None);
        // The declared mount points, read once here so they are resident from
        // the start: a repository is very often opened *while* something writes
        // to it (the load's own event replay, an auto-reconcile), and the first
        // listing must not be the one that loses the unavailable-volume marking.
        // A handful of rows off an indexed field — no phase of its own.
        self.set_declared_mounts(Arc::new(crate::mount::declared_set(&conn, &self.tree())?));
        if self.held_in_memory() {
            self.read_in(&mut conn, &|done, total| progress("memory", Some(done), Some(total)))?;
        }
        Ok(())
    }

    /// Copies the store into memory (doc "Holding a repository in memory"),
    /// `conn` held: nothing is written meanwhile.
    fn read_in(
        &self,
        conn: &mut crate::store::Handle,
        progress: &dyn Fn(u64, u64),
    ) -> Result<(), ApiError> {
        let _p = Phase::begin(&self.name(), "copy the store into memory");
        let kv = conn
            .as_kv_mut()
            .ok_or_else(|| ApiError::internal("only the key-value store can be held in memory"))?;
        // Weakly: the store belongs to this repository.
        let this = self.this.get().cloned().unwrap_or_default();
        let on_lost = Box::new(move |message: String| {
            if let Some(repo) = this.upgrade() {
                repo.take_out_of_service(Some(message));
            }
        });
        kv.hold_in_memory(&self.memory_dir, on_lost, progress)
            .map_err(|e| ApiError::internal(format!("{e:#}")))?;
        let _ = self.residency.set(kv.residency_handle());
        Ok(())
    }

    /// Holds the loaded store in memory, or lets go of it, without unloading
    /// (`POST /repos/:repo/memory`, doc "Holding a repository in memory").
    /// Already so, nothing is done. Copying in holds the store — every other
    /// request waits — for as long as the load's `memory` phase would.
    pub fn set_in_memory(&self, on: bool) -> Result<(), ApiError> {
        if let (true, Some(reason)) = (on, crate::kvstore::memory::REFUSED) {
            return Err(ApiError::bad_request(reason));
        }
        let mut conn = metafolder_core::slowlog::timed("wait:conn", || self.conn.lock_recover());
        if on {
            self.read_in(&mut conn, &|_, _| {})?;
        } else if let Some(kv) = conn.as_kv_mut() {
            kv.release_memory();
        }
        self.in_memory.store(on, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Reads the repository's configuration files: the user schema and the
    /// embedded-metadata map (doc "Schema", doc "The metadata map").
    ///
    /// Deliberately *not* part of [`Self::warm`]. These are small files that
    /// need no accelerator, and an invalid one makes the repository bad rather
    /// than slow: it must fail the load itself, with the `400` naming the
    /// offending constraint, instead of surfacing later as a warmup that
    /// happens to have failed on a repository already registered.
    pub fn load_config(&self) -> Result<(), ApiError> {
        let _scope = crate::diagnostics::in_repo(self.uuid());
        let who = self.name();
        crate::repo::refuse_legacy_config(&self.metafolder_dir, &self.config)
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        {
            let _p = Phase::begin(&who, "load the schema");
            let schema = crate::schema::load_for_repo(&self.metafolder_dir, &self.config)
                .map_err(ApiError::bad_request)?;
            *self.schema.lock_recover() = schema;
        }
        {
            let _p = Phase::begin(&who, "load the metadata map");
            let metadata_map = crate::metadata_map::MetadataMap::load(&self.metafolder_dir)
                .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
            *self.metadata_map.lock_recover() = metadata_map;
        }
        Ok(())
    }

    /// Where this repository's backups go by default: `internal/backups/`,
    /// which is never tracked.
    fn backups_dir(&self) -> PathBuf {
        self.internal_dir().join("backups")
    }

    /// Takes a verified backup (`mf repo backup`, doc "Backups and restore")
    /// into `dest` — which must not exist — or, by default, into a new
    /// `internal/backups/manual-<time>/` (`-2`, `-3`… when a backup of the
    /// same second holds the name: `write_backup` replaces its destination).
    pub fn backup(&self, dest: Option<PathBuf>) -> Result<crate::backup::BackupInfo, ApiError> {
        // Held while the name is chosen, so two requests cannot pick the same.
        let conn = self.conn.lock_recover();
        let dest = match dest {
            Some(dest) => {
                if dest.exists() {
                    return Err(ApiError::bad_request(format!(
                        "{} already exists; a backup goes to a new directory",
                        dest.display()
                    )));
                }
                dest
            }
            None => {
                let stamp = metafolder_core::date::iso8601_from_ms(metafolder_core::date::now_ms())
                    .replace(':', "-");
                let dir = self.backups_dir();
                let mut dest = dir.join(format!("manual-{stamp}"));
                let mut n = 1;
                while dest.exists() {
                    n += 1;
                    dest = dir.join(format!("manual-{stamp}-{n}"));
                }
                dest
            }
        };
        self.backup_task(Some(conn), &dest)
            .map_err(|e| ApiError::internal(format!("backup failed: {e:#}")))
    }

    /// Writes the backup at `dest` as a `backup` task (doc "Tasks"), so the
    /// task bar shows it: the copy under the store handle — `conn` when the
    /// caller holds it already — then the check of the copy without it.
    fn backup_task(
        &self,
        conn: Option<std::sync::MutexGuard<'_, crate::store::Handle>>,
        dest: &std::path::Path,
    ) -> anyhow::Result<crate::backup::BackupInfo> {
        use crate::tasks::TaskKind;
        let task = self.tasks.start(TaskKind::Backup);
        self.tasks.mark_running(task);
        self.tasks.set_progress(task, "copying the store", None, None);
        let copied = {
            let conn = conn.unwrap_or_else(|| {
                metafolder_core::slowlog::timed("wait:conn", || self.conn.lock_recover())
            });
            let _phase = metafolder_core::slowlog::phase("backup.copy");
            crate::backup::copy_store(&**conn, &self.metafolder_dir, dest)
        };
        self.tasks.set_progress(task, "checking the copy", None, None);
        let outcome = {
            let _phase = metafolder_core::slowlog::phase("backup.check");
            copied.and_then(crate::backup::finish_backup)
        };
        match &outcome {
            Ok(_) => self.tasks.finish(task, None),
            Err(e) => self.tasks.fail(task, &format!("{e:#}")),
        }
        outcome
    }

    /// Takes the automatic backup when it is due: when the one in
    /// `internal/backups/auto/` is older than `every_days` days (or missing).
    /// One slot, replaced — and only by a backup that checks clean, so a
    /// damaged store keeps the last good one. `every_days = 0` turns it off.
    pub fn auto_backup_if_due(
        &self,
        now_ms: i64,
        every_days: u32,
    ) -> Result<Option<crate::backup::BackupInfo>, ApiError> {
        if every_days == 0 {
            return Ok(None);
        }
        let dest = self.backups_dir().join("auto");
        let interval = i64::from(every_days) * 24 * 3600 * 1000;
        if let Some(last) = crate::backup::read_info(&dest) {
            if now_ms - last.created_at_ms < interval {
                return Ok(None);
            }
        }
        // Not a request: it names itself (doc "What the slow log records").
        // Only the copy holds the store; the check runs on the copy.
        let _timed = metafolder_core::slowlog::begin(self.slowlog.clone(), "backup.auto");
        self.backup_task(None, &dest)
            .map(Some)
            .map_err(|e| ApiError::internal(format!("automatic backup failed: {e:#}")))
    }

    /// What no longer holds together in the store (`mf repo check`,
    /// doc "Backups and restore"); empty when healthy.
    pub fn check_store(&self) -> Result<Vec<String>, ApiError> {
        let mut conn = self.conn.lock_recover();
        // What is pending (the lists of writes to many records, the deletions
        // waiting for their fold) changes nothing the data says, but the check
        // holds the indexes to the rows, which a fold brings in step: the
        // histograms count the rows a pending deletion has deleted.
        if let Some(kv) = conn.as_kv_mut() {
            kv.fold()
                .map_err(|e| ApiError::internal(format!("the check could not fold: {e:#}")))?;
        }
        let mut problems = crate::store::Begin::check(&conn)
            .map_err(|e| ApiError::internal(format!("the check could not run: {e:#}")))?;
        problems.extend(
            crate::store::one_position_problems(&**conn)
                .map_err(|e| ApiError::internal(format!("the check could not run: {e:#}")))?,
        );
        Ok(problems)
    }

    /// Derives again what the store derives (`mf repo reindex`).
    pub fn reindex_store(&self) -> Result<(), ApiError> {
        let mut conn = self.conn.lock_recover();
        crate::store::Begin::reindex(&mut conn)
            .map_err(|e| ApiError::internal(format!("reindex failed: {e:#}")))
    }

    /// Rewrites the store without its free pages (`mf repo compact`, doc
    /// "Compacting a repository"), holding the repository throughout. A store
    /// that could not be opened again takes the repository out of service:
    /// it would answer from an empty stand-in.
    pub fn compact_store(&self) -> Result<crate::kvstore::Compacted, ApiError> {
        let mut conn = metafolder_core::slowlog::timed("wait:conn", || self.conn.lock_recover());
        let kv = conn
            .as_kv_mut()
            .ok_or_else(|| ApiError::bad_request("this store cannot be compacted".to_string()))?;
        kv.compact().map_err(|e| {
            if let Some(closed) = e.downcast_ref::<crate::kvstore::StoreClosed>() {
                self.take_out_of_service(Some(closed.to_string()));
                return ApiError::internal(format!("compact failed: {e:#}"));
            }
            match e.downcast_ref::<crate::error::DomainError>() {
                Some(_) => ApiError::from(e),
                None => ApiError::internal(format!("compact failed: {e:#}")),
            }
        })
    }

    /// Makes the repository usable: [`Self::warmup`], then [`Self::activate`],
    /// then declares it ready — the *whole* load, in the one order that is not
    /// a special case. Until it is ready the repository refuses its data
    /// ([`AppState::ready_repo`]).
    ///
    /// `progress` reports `(phase, done, total)` for the load progress bar; it
    /// is a no-op for the synchronous callers (startup auto-load, `init`).
    pub fn warm(self: &Arc<Self>, progress: ProgressFn) -> Result<(), ApiError> {
        let _scope = crate::diagnostics::in_repo(self.uuid());
        let _ = self.this.set(Arc::downgrade(self));
        self.warmup(progress)?;
        self.activate()?;
        self.ready.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Applies whatever the watcher buffered, then starts the watcher and its
    /// executor and places the watches. Runs *after* [`Self::warmup`].
    fn activate(self: &Arc<Self>) -> Result<(), ApiError> {
        // Each step is announced: the replay below applies whatever the
        // filesystem did while the daemon was down, which on a repository that
        // moved a lot is the longest part of a load (doc "The daemon's startup report").
        let who = self.name();
        {
            let mut p = Phase::begin(&who, "replay the buffered filesystem events");
            // The backlog is whatever the filesystem did while the daemon was
            // down: it is the one phase whose size is unknowable from outside,
            // so it reports its own.
            // The replay reports per event *and* per scanned directory entry;
            // one line a second is what a person can read, and is enough to
            // tell "still moving, here" from "stuck, here".
            let throttle = std::cell::RefCell::new(Phase::progress_throttle());
            // The steps below announce themselves *before* they run, which says
            // nothing once one of them stops coming back — so a watcher outside
            // the flush reports whatever step stays current.
            let watchdog = Watchdog::start(&who, SLOW_EVENT);
            // The step names alone ("resolve path") do not say which event is
            // stuck; the current event log contexts them.
            let current = std::cell::RefCell::new(String::new());
            let stats =
                crate::executor::flush_pending_reported(self, &|progress| match progress {
                    FlushProgress::Buffered(n) => {
                        eprintln!("[load {who}]   {n} event(s) buffered")
                    }
                    FlushProgress::Compacted(n) => {
                        eprintln!("[load {who}]   {n} event(s) after compaction")
                    }
                    // The first and the last event always get a line: without
                    // them a batch shorter than the interval says nothing at
                    // all — which is exactly the case that looked like a hang.
                    FlushProgress::Applying { index, total, event } => {
                        let what = crate::executor::describe(event);
                        if index == 1 || index == total || throttle.borrow_mut().ready() {
                            eprintln!("[load {who}]   event {index}/{total}: {what}");
                        }
                        *current.borrow_mut() = format!("event {index}/{total}: {what}");
                        watchdog.doing(current.borrow().clone());
                    }
                    FlushProgress::Scanning { dir, ingested } => {
                        if throttle.borrow_mut().ready() {
                            eprintln!(
                                "[load {who}]     scanning {}: {ingested} entries ingested",
                                dir.display()
                            );
                        }
                        // The count is part of what the scan declares, so a
                        // scan that is *progressing* keeps resetting the
                        // watchdog's clock and it stays quiet — while one that
                        // stops on a single entry is reported like any other
                        // stuck step.
                        watchdog.doing(format!(
                            "{} — scanning {} ({ingested} entries in)",
                            current.borrow(),
                            dir.display()
                        ));
                    }
                    // A step line is only ever printed because the throttle let
                    // it through, which means the event has already been running
                    // for a while: exactly the case where knowing the step is
                    // the answer.
                    FlushProgress::Step { name } => {
                        watchdog.doing(format!("{} — {name}", current.borrow()))
                    }
                    // A fast event says nothing; a slow one is named with what
                    // it cost, so the report keeps a record of where the time
                    // went even after the load finishes.
                    FlushProgress::Applied { index, total, elapsed } => {
                        if elapsed >= SLOW_EVENT {
                            eprintln!("[load {who}]   event {index}/{total} took {elapsed:?}");
                        }
                    }
                })?;
            // Stopped as soon as the flush returns: the last step stays current
            // until the watcher is dropped, and a tick landing in that window
            // reports a step that has already finished.
            drop(watchdog);
            p.detail(format!("{} events, {} writes", stats.events, stats.revisions));
        }
        let quiet = self.watch_quiet_period;
        let executor = crate::executor::spawn(self, quiet);
        let hasher = crate::hashing::spawn_worker(self);
        let folder = crate::folding::spawn_worker(self);
        let watcher = {
            let _p = Phase::begin(&who, "start the watcher");
            crate::watcher::start(self, executor.pinger())?
        };
        *self.handles.lock_recover() = Some(RepoHandles { watcher, executor, hasher, folder });
        // Before the placement: a drive plugged in meanwhile is a change.
        crate::mount::follow::register(self);

        // The watches go last: placing them walks every eligible directory, and
        // that walk reads each directory's eligibility from the rule index
        // (`WatchRules`) instead of asking the store per directory.
        {
            let mut p = Phase::begin(&who, "place the filesystem watches");
            let conn = self.conn.lock_recover();
            let watched = self.refresh_watches(&conn);
            // What coverage looks like is regime-specific (doc "Watch sources and regimes"):
            // one inotify watch per directory —
            // worth stating, the budget is per user and shared — or the whole
            // tree under one registration.
            p.detail(if self.watch_budget_regime() {
                format!("{watched} directories")
            } else {
                format!("tree covered ({})", self.watch_backend())
            });
        }
        Ok(())
    }

    /// How long the executor waits with no new event before flushing.
    pub fn watch_quiet_period(&self) -> std::time::Duration {
        self.watch_quiet_period
    }

    /// The share of the kernel's watch limit this repository may spend.
    pub fn watch_budget_share(&self) -> u8 {
        self.watch_budget_share
    }

    /// Where the fanotify broker is probed at load (`[settings] watchd-socket`).
    pub fn watchd_socket(&self) -> &Path {
        &self.watchd_socket
    }

    /// How many subtree roots carry `mfr_watch_exceeded = true` — what the
    /// budget could not afford, and what `mf watch exceeded` reshapes.
    ///
    /// Kept in memory rather than counted on demand: `GET /watch` must answer
    /// while a flush holds the connection — that is the whole point of being
    /// able to `pause` one — so it may take no lock the flush could be holding.
    /// Refreshed by every placement, which is when it can change (a write to
    /// the field triggers one, `Writer::touched_watch`).
    pub fn exceeded_dirs(&self) -> usize {
        self.exceeded_dirs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the kernel is refusing watches although this daemon is under its
    /// own ceiling (doc "The watch budget").
    pub fn starved_watches(&self) -> bool {
        self.starved_watches.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the repository can serve data (see [`RepoState::ready`]).
    pub fn is_ready(&self) -> bool {
        self.ready.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Rejects a metadata write with `423 Locked` while a coordinated revert
    /// is in progress (doc "Filesystem coordination").
    /// Records that the user is at work: what is pending is folded only
    /// after a quiet while (doc "Folding in idle time").
    pub fn note_activity(&self) {
        self.activity.note();
    }

    pub fn ensure_writable(&self) -> Result<(), ApiError> {
        if self.is_revert_locked() {
            Err(ApiError::locked("repository is in a coordinated revert; commit or abort it first"))
        } else {
            Ok(())
        }
    }
}

/// Unloads a repository whose root went away, whatever it was doing: nothing
/// it runs can succeed without its files (doc "When the root moves"). Its
/// tasks are asked to stop and a revert lock is dropped, then the watcher
/// and executor are stopped *here* — joined from this thread, never the
/// executor's own — so the last reference, wherever it ends, releases the
/// store and nothing else.
fn let_go(repo: Arc<RepoState>) {
    for task in repo.tasks.list() {
        if task.status.is_active() {
            let _ = repo.tasks.request_cancel(task.id);
        }
    }
    *repo.revert_lock.lock_recover() = None;
    let handles = repo.handles.lock_recover().take();
    drop(handles);
}

/// How a client names the repository at `locator` to load it again.
fn locator_text(locator: &RepoLocator) -> String {
    match locator {
        RepoLocator::Root(root) => root.display().to_string(),
        RepoLocator::Metafolder(dir) => format!("--metafolder {}", dir.display()),
    }
}

/// Unloads `repo`, whose root went away, listing it as lost — if it is still
/// the one loaded under `uuid`. The hook calling this runs on a thread of its
/// own: by then a `load` that found the root lost may have put the
/// repository back, and that one stays.
fn unload_lost(
    repos: &Mutex<HashMap<Uuid, Arc<RepoState>>>,
    lost: &Mutex<HashMap<Uuid, LostRepo>>,
    uuid: Uuid,
    repo: &std::sync::Weak<RepoState>,
) {
    let removed = {
        let mut repos = repos.lock_recover();
        match repos.get(&uuid) {
            Some(current) if std::ptr::eq(Arc::as_ptr(current), repo.as_ptr()) => {
                repos.remove(&uuid)
            }
            _ => None,
        }
    };
    let Some(repo) = removed else { return };
    let entry = LostRepo { info: repo.info(), message: repo.root_lost_message() };
    lost.lock_recover().insert(uuid, entry);
    let_go(repo);
}

/// The identity of the directory at `root` (`st_dev`, `st_ino`; the volume
/// serial and file id on Windows), following a symlinked root as the
/// repository does; `None` when it cannot be read.
fn root_identity_of(root: &Path) -> Option<metafolder_core::file_identity::FileIdentity> {
    metafolder_core::file_identity::of(root, true)
}

/// Writes `mfr_watch_exceeded = true` on each subtree root of `frontier`,
/// creating the directory's metarecord when it has none yet. Returns what the
/// write did, for the caller to settle.
fn write_watch_frontier(
    repo: &RepoState,
    conn: &mut dyn crate::store::Database,
    cache: &Forest,
    root: &Path,
    frontier: &[crate::relpath::RelPath],
) -> anyhow::Result<crate::log::WriteEffects> {
    let mut writer = repo.writer(conn, crate::log::WriteContext::new("watch budget"))?;
    // By exact bytes: a name that is not UTF-8 resolved through its display
    // made a phantom directory named after the escape (doc "Tree names").
    for path in frontier {
        let uuid = match cache.resolve_rel(writer.store(), "mfr_path", path)? {
            Some(uuid) => uuid,
            None => {
                // Not tracked yet — a directory the placement met before
                // reconcile did. It gets the metarecord its exclusion hangs on.
                let parent =
                    crate::executor::ensure_parent_metarecords(&mut writer, cache, root, path)?;
                let name = path.name().cloned().unwrap_or_default();
                let created = writer.create_metarecord(vec![
                    metafolder_core::metarecord::Field::new(
                        "mfr_path",
                        metafolder_core::metarecord::Value::TreeRef {
                            parent: Some(parent),
                            name: name.clone(),
                        },
                    ),
                    metafolder_core::metarecord::Field::new(
                        "mfr_type",
                        metafolder_core::metarecord::Value::String("dir".into()),
                    ),
                ])?;
                created.uuid
            }
        };
        writer.set_field(
            uuid,
            crate::eligibility::WATCH_EXCEEDED,
            metafolder_core::metarecord::Value::Bool(true),
        )?;
    }
    let effects = writer.effects();
    writer.commit()?;
    Ok(effects)
}

/// Background machinery of a loaded repository. Held by the RepoState so it
/// is dropped (watcher stopped, executor joined) when the repo is unloaded.
pub struct RepoHandles {
    pub watcher: crate::watcher::WatcherHandle,
    pub executor: crate::executor::ExecutorHandle,
    pub hasher: crate::hashing::WorkerHandle,
    pub folder: crate::folding::FoldHandle,
}

pub struct AppState {
    /// Shared, weakly, with each repository's root-lost hook ([`AppState::register`]),
    /// which unloads it without holding the state itself.
    repos: Arc<Mutex<HashMap<Uuid, Arc<RepoState>>>>,
    /// Repositories unloaded because their root went away, still listed.
    lost: Arc<Mutex<HashMap<Uuid, LostRepo>>>,
    /// Tunable UX/performance settings from `config.toml`'s `[settings]`, applied
    /// to every repository this state opens (log retention, watcher quiet
    /// period, watch budget share).
    settings: DaemonSettings,
    /// The daemon's `config.toml`, read again at each lookup of a repository
    /// known by name (doc "Known repositories"); none: nothing is known.
    config_file: Option<PathBuf>,
}

/// Public description of a loaded repository (`GET /repos`).
#[derive(Clone, Debug, Serialize)]
pub struct RepoInfo {
    #[serde(with = "metafolder_core::metarecord::hex_uuid")]
    pub repo_uuid: Uuid,
    pub name: String,
    pub root: PathBuf,
    /// `.metafolder/internal/`, always excluded from tracking; exposed so
    /// clients can flag it without guessing the metafolder location.
    pub internal_dir: PathBuf,
    pub created_at: u64,
    /// A daemon-internal repository (the sync plan repo, doc "The sync plan"), hidden from the
    /// default `GET /repos` listing.
    pub system: bool,
    /// Its root went away (doc "When the root moves"): the repository was
    /// unloaded, and is listed — by `GET /repos?lost=true` only — so that
    /// clients can say why it answers nothing, until it is loaded again or
    /// unloaded.
    pub lost: bool,
    /// Why it was taken out of service, when its root did not go away: its
    /// copy in memory fell behind its disk (doc "Holding a repository in
    /// memory"). `null` otherwise.
    pub lost_reason: Option<String>,
    /// What of its store is held in memory — `null` unless it was loaded with
    /// `in_memory` (doc "Holding a repository in memory").
    pub in_memory: Option<crate::kvstore::memory::Residency>,
    /// Its load is done (doc "Creating and loading a repository"): until then
    /// its data endpoints answer `503`, so a client offers to open it only
    /// once this is true.
    pub ready: bool,
    /// For a borrowed copy, the remote `.metafolder/` it is given back to
    /// (doc "Cross-machine sync"); `null` otherwise.
    pub borrowed_from: Option<PathBuf>,
    /// The most records a write of each kind changes one at a time (doc
    /// "Mass writes in the store").
    pub mass_write_thresholds: crate::log::MassThresholds,
}

/// A repository unloaded because its root went away: what is still said about
/// it, until it is loaded again or unloaded (doc "When the root moves").
#[derive(Clone)]
struct LostRepo {
    info: RepoInfo,
    message: String,
}

impl AppState {
    /// A state applying the tunable settings (`config.toml` `[settings]`) to
    /// every repository it opens.
    pub fn new(settings: DaemonSettings) -> Self {
        AppState {
            repos: Default::default(),
            lost: Default::default(),
            settings,
            config_file: None,
        }
    }

    /// Sets the configuration file whose `[[load]]` and `[[known]]` entries
    /// name the repositories known by name (doc "Known repositories").
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        self.config_file = Some(path);
        self
    }

    /// The repositories the configuration file names, as it is now — edited
    /// since the daemon started or not — each marked whether it is loaded.
    pub fn known_repos(&self) -> Result<Vec<crate::daemon_config::KnownRepo>, ApiError> {
        let Some(path) = &self.config_file else { return Ok(Vec::new()) };
        let config = crate::daemon_config::read_config(path)
            .map_err(|e| ApiError::internal(format!("{e:#}")))?;
        let mut known = config.known_repos();
        let repos = self.repos.lock_recover();
        for k in &mut known {
            k.loaded = k.repo_uuid.is_some_and(|u| repos.get(&u).is_some_and(|r| r.root_present()));
        }
        Ok(known)
    }

    /// Loads the known repository named `name` (doc "Known repositories"),
    /// held in memory when its entry or `in_memory` asks. `404` when none is
    /// named so, `409` when several are.
    pub fn load_known(&self, name: &str, in_memory: bool) -> Result<Uuid, ApiError> {
        let mut matching: Vec<_> =
            self.known_repos()?.into_iter().filter(|k| k.name.as_deref() == Some(name)).collect();
        match matching.len() {
            0 => Err(ApiError::not_found(format!(
                "no known repository named '{name}' (doc \"Known repositories\": [[known]] in \
                 the daemon's config.toml)"
            ))),
            1 => {
                let known = matching.remove(0);
                self.load_repo_with(known.locator, in_memory || known.in_memory)
            }
            _ => {
                let places: Vec<String> = matching
                    .iter()
                    .filter_map(|k| k.root.as_ref().map(|p| p.display().to_string()))
                    .collect();
                Err(ApiError::conflict(format!(
                    "several known repositories are named '{name}': {}; load one by its path",
                    places.join(", ")
                )))
            }
        }
    }

    /// Initialises a new repository and registers it as loaded.
    pub fn init_repo(
        &self,
        root: &Path,
        metafolder: Option<&Path>,
        name: Option<&str>,
        system: bool,
    ) -> Result<Uuid, ApiError> {
        // Before anything is written: a refused name must leave no repository
        // behind, or the same root could not be initialised under another one.
        // A root that does not resolve is `init_repository`'s to report.
        if let Some(name) = name.map(str::to_string).or_else(|| {
            metafolder_core::fsentry::canonical(root).ok().map(|root| repo::default_name(&root))
        }) {
            self.ensure_name_available(&name)?;
        }
        let opened = repo::init_repository(root, metafolder, name, system)?;
        let uuid = opened.config.repo_uuid;
        // Again: a load of the same name may have registered meanwhile.
        self.ensure_name_available(&opened.config.name)?;
        let repo_state = Arc::new(RepoState::from_opened_with(opened, &self.settings));
        repo_state.load_config()?;
        // A fresh repository is tiny, so warm it synchronously (no progress bar):
        // `init` returns a repository that already answers.
        repo_state.warm(&|_, _, _| {})?;
        self.register(repo_state);
        Ok(uuid)
    }

    /// Loads an existing repository. Loading an already-loaded repository is
    /// idempotent and returns its UUID (the store's exclusive lock would make
    /// a second real open fail anyway).
    pub fn load_repo(&self, locator: RepoLocator) -> Result<Uuid, ApiError> {
        self.load_repo_with(locator, false)
    }

    /// [`Self::load_repo`], held in memory when `in_memory` (doc "Holding a
    /// repository in memory"): the warmup reads the store in. A repository
    /// already loaded the ordinary way is refused (`409`) — its load would
    /// read nothing in.
    pub fn load_repo_with(&self, locator: RepoLocator, in_memory: bool) -> Result<Uuid, ApiError> {
        let metafolder_dir = match &locator {
            RepoLocator::Root(root) => metafolder_core::fsentry::canonical(root)
                .map_err(|_| {
                    ApiError::bad_request(format!(
                        "Cannot resolve path {root:?}: the root directory must exist"
                    ))
                })?
                .join(".metafolder"),
            RepoLocator::Metafolder(dir) => dir.clone(),
        };
        if RepoConfig::exists(&metafolder_dir) {
            let config = RepoConfig::read(&metafolder_dir)?;
            let loaded = self.repos.lock_recover().get(&config.repo_uuid).cloned();
            if let Some(loaded) = loaded {
                if loaded.root_present() {
                    if in_memory && !loaded.held_in_memory() {
                        return Err(ApiError::conflict(format!(
                            "'{}' is already loaded, not in memory: hold it in memory with \
                             POST /repos/{}/memory",
                            loaded.name(),
                            config.repo_uuid.as_simple()
                        )));
                    }
                    return Ok(config.repo_uuid);
                }
                // Lost, and its unload not done yet: this load is the explicit
                // word that it is here now (doc "When the root moves"). The
                // lost one lets go of its store first.
                drop(loaded);
                let removed = self.repos.lock_recover().remove(&config.repo_uuid);
                if let Some(removed) = removed {
                    let_go(removed);
                }
            }
        }
        if let (true, Some(reason)) = (in_memory, crate::kvstore::memory::REFUSED) {
            return Err(ApiError::bad_request(reason));
        }
        let opened = repo::load_repository(RepoLocator::Metafolder(metafolder_dir))?;
        let uuid = opened.config.repo_uuid;
        self.ensure_name_available(&opened.config.name)?;
        // Registered, not yet ready: the caller warms it — synchronously, or as
        // the observable `load` task `POST /repos/load` returns. Until then it
        // reports its state and refuses data (`RepoState::ready`).
        let repo_state = Arc::new(RepoState::from_opened_with(opened, &self.settings));
        if in_memory {
            repo_state.hold_in_memory();
        }
        // Before registering: an invalid schema must fail the load, not leave a
        // registered repository that never becomes ready.
        repo_state.load_config()?;
        self.register(repo_state);
        Ok(uuid)
    }

    /// Rejects a name already held by a loaded repository — names are unique
    /// among loaded repos, so the CLI's `-n <name>` selector resolves to exactly
    /// one UUID (doc "Global options").
    fn ensure_name_available(&self, name: &str) -> Result<(), ApiError> {
        if self.repos.lock_recover().values().any(|r| r.name() == name) {
            return Err(ApiError::conflict(format!(
                "a repository named '{name}' is already loaded; names must be unique"
            )));
        }
        Ok(())
    }

    /// Makes `repo_state` one of the loaded repositories — and the one it
    /// replaces, if it was lost, no longer listed. Installs the hook that
    /// unloads it when its root goes away (doc "When the root moves"): on a
    /// thread of its own, since the root can be found gone by the executor,
    /// whose thread the unload joins.
    fn register(&self, repo_state: Arc<RepoState>) {
        let uuid = repo_state.uuid();
        let name = repo_state.name();
        // Weakly: the map holds this repository, so a strong reference here
        // would keep both alive — and the store locked — after the state is gone.
        let repos = Arc::downgrade(&self.repos);
        let lost = Arc::downgrade(&self.lost);
        let this = Arc::downgrade(&repo_state);
        let _ = repo_state.on_root_lost.set(Box::new(move || {
            let (repos, lost, this) = (repos.clone(), lost.clone(), this.clone());
            std::thread::spawn(move || {
                let (Some(repos), Some(lost)) = (repos.upgrade(), lost.upgrade()) else { return };
                unload_lost(&repos, &lost, uuid, &this);
            });
        }));
        // A lost repository of the same uuid is this one back; one of the same
        // name would make `-n <name>` ambiguous.
        self.lost.lock_recover().retain(|u, l| *u != uuid && l.info.name != name);
        self.repos.lock_recover().insert(uuid, repo_state);
    }

    /// Takes the automatic backup of every loaded repository that is due
    /// (`auto-backup-days`); a failure is a warning in that repository's
    /// diagnostics, its previous backup untouched.
    pub fn run_auto_backups(&self) {
        let days = self.settings.auto_backup_days;
        if days == 0 {
            return;
        }
        let repos: Vec<Arc<RepoState>> = self
            .repos
            .lock_recover()
            .values()
            .filter(|r| !r.config.system && r.is_ready())
            .cloned()
            .collect();
        for repo in repos {
            match repo.auto_backup_if_due(metafolder_core::date::now_ms(), days) {
                Ok(Some(info)) => {
                    eprintln!("[backup] {}: {}", repo.name(), info.path.display());
                }
                Ok(None) => {}
                Err(e) => crate::diagnostics::warn_for("backup", e.message, repo.uuid()),
            }
        }
    }

    /// Runs [`Self::run_auto_backups`] now, then every hour, for as long as
    /// the daemon lives.
    pub fn start_auto_backups(self: &Arc<Self>) {
        let state = Arc::downgrade(self);
        std::thread::spawn(move || loop {
            let Some(live) = state.upgrade() else { return };
            live.run_auto_backups();
            drop(live);
            std::thread::sleep(std::time::Duration::from_secs(3600));
        });
    }

    /// Unloads a repository and waits until its store is released — a
    /// request still running holds it a moment longer, and its store (and
    /// its lock) goes with the last reference. Answers where it lives, to
    /// load it back.
    fn release(&self, repo_uuid: Uuid) -> Result<RepoLocator, ApiError> {
        self.release_within(repo_uuid, std::time::Duration::from_secs(60))
    }

    /// [`Self::release`], giving up after `patience`.
    fn release_within(
        &self,
        repo_uuid: Uuid,
        patience: std::time::Duration,
    ) -> Result<RepoLocator, ApiError> {
        let repo_state = self.repo(repo_uuid)?;
        let locator = RepoLocator::Metafolder(repo_state.metafolder_dir.clone());
        let released = Arc::downgrade(&repo_state);
        drop(repo_state);
        self.unload_repo(repo_uuid)?;
        let deadline = std::time::Instant::now() + patience;
        while released.strong_count() > 0 {
            if std::time::Instant::now() > deadline {
                // Not loaded back: whatever still holds it holds the store's
                // exclusive lock too, so a reload could only fail.
                return Err(ApiError::conflict(format!(
                    "the repository is unloaded, but still in use: nothing was restored; \
                     load it again (`mf repo load {}`) once the work holding it is done",
                    locator_text(&locator)
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(locator)
    }

    /// Restores a repository from a backup (`mf repo restore`, doc "Backups and restore"): `from`,
    /// or its most recent one. A loaded repository is
    /// released, restored and loaded back — on its old store when the
    /// restore failed, which then changed nothing; one that is not loaded
    /// (its store may be what no longer loads) is restored and then loaded.
    pub fn restore_repo(
        &self,
        locator: RepoLocator,
        from: Option<PathBuf>,
    ) -> Result<(Uuid, crate::backup::Restored), ApiError> {
        // Resolved by hand: `config.json` may be what was lost.
        let metafolder = match &locator {
            RepoLocator::Root(root) => metafolder_core::fsentry::canonical(root)
                .map_err(|_| {
                    ApiError::bad_request(format!(
                        "Cannot resolve path {root:?}: the root directory must exist"
                    ))
                })?
                .join(".metafolder"),
            RepoLocator::Metafolder(dir) => dir.clone(),
        };
        if !metafolder.is_dir() {
            return Err(ApiError::bad_request(format!(
                "No repository found at {metafolder:?} (no such directory)"
            )));
        }
        let loaded = RepoConfig::read(&metafolder)
            .ok()
            .map(|config| config.repo_uuid)
            .filter(|uuid| self.repos.lock_recover().contains_key(uuid));
        let metafolder = match loaded {
            Some(uuid) => match self.release(uuid)? {
                RepoLocator::Metafolder(dir) => dir,
                RepoLocator::Root(_) => unreachable!("release answers the metafolder"),
            },
            None => metafolder,
        };
        let restored = crate::backup::restore(&metafolder, from.as_deref());
        if restored.is_ok() || loaded.is_some() {
            let back = self.reload(RepoLocator::Metafolder(metafolder.clone()));
            if restored.is_ok() {
                back?;
            }
        }
        let restored = restored.map_err(ApiError::from)?;
        let uuid = RepoConfig::read(&metafolder)?.repo_uuid;
        Ok((uuid, restored))
    }

    /// Borrows a repository of another machine (`mf repo borrow`, doc
    /// "Cross-machine sync"): marked there, copied to `req.to`, and the copy
    /// loaded and warmed. A borrow that cannot load leaves nothing behind.
    pub fn borrow_repo(&self, req: crate::borrow::BorrowRequest) -> Result<Uuid, ApiError> {
        let (_, remote, config) = crate::borrow::remote_of(&req)?;
        // A load of a uuid already loaded answers the one loaded.
        if self.repos.lock_recover().contains_key(&config.repo_uuid) {
            return Err(ApiError::conflict(format!(
                "a repository with the uuid of '{}' is already loaded here",
                config.name
            )));
        }
        let copy = crate::borrow::borrow(&req)?;
        match self.load_repo(RepoLocator::Metafolder(copy.clone())) {
            Ok(uuid) => match self.repo(uuid).and_then(|r| r.warm(&|_, _, _| {})) {
                Ok(()) => Ok(uuid),
                Err(e) => {
                    let _ = self.release(uuid);
                    crate::borrow::undo(&remote, &copy);
                    Err(e)
                }
            },
            Err(e) => {
                crate::borrow::undo(&remote, &copy);
                Err(e)
            }
        }
    }

    /// Gives a borrowed copy back (`mf repo give-back`, doc "Cross-machine
    /// sync"): released, sent home, deleted. Refused, and left loaded, when it
    /// is no copy or its remote is no longer marked as lent to it; loaded back
    /// when the sending fails. Answers the remote `.metafolder/`.
    pub fn give_back_repo(&self, repo_uuid: Uuid) -> Result<PathBuf, ApiError> {
        let repo_state = self.repo(repo_uuid)?;
        let local = repo_state.metafolder_dir.clone();
        let Some(borrowed) = repo_state.config.borrowed.clone() else {
            return Err(ApiError::bad_request(format!(
                "'{}' is not a borrowed copy",
                repo_state.name()
            )));
        };
        drop(repo_state);
        crate::borrow::check_still_borrowed(&local, &borrowed)?;
        // A sync plan the copy hosts is loaded from inside it, and goes with it.
        let inside: Vec<Uuid> = self
            .repos
            .lock_recover()
            .iter()
            .filter(|(uuid, r)| **uuid != repo_uuid && r.metafolder_dir.starts_with(&local))
            .map(|(uuid, _)| *uuid)
            .collect();
        for uuid in inside {
            self.release(uuid)?;
        }
        self.release(repo_uuid)?;
        match crate::borrow::give_back(&local) {
            Ok(remote) => Ok(remote),
            Err(e) => {
                let _ = self.reload(RepoLocator::Metafolder(local));
                Err(e.into())
            }
        }
    }

    /// Loads a repository back and warms it before it answers.
    fn reload(&self, locator: RepoLocator) -> Result<(), ApiError> {
        let uuid = self.load_repo(locator)?;
        self.repo(uuid)?.warm(&|_, _, _| {})
    }

    /// Unloads a repository: removes it from the loaded set, stops its watcher
    /// and executor, and releases the store's exclusive lock — so it can be
    /// re-loaded or opened by another daemon (doc "Repository endpoints").
    ///
    /// An unknown repository is a 404 (no idempotency claimed). The unload is
    /// refused with 409 if:
    /// - a coordinated revert is in progress (its lock must not be silently
    ///   dropped — commit or abort it first), or
    /// - a cancellable task (reconcile/query) is in flight: the caller is asked
    ///   to stop it first (`POST …/tasks/:id/cancel`), so the repository is
    ///   never pulled out from under running work. Transient `flush` tasks do
    ///   not block the unload.
    /// - a `load` warmup is in flight: it holds the connection, so the unload
    ///   waits for it to finish (warmup is not cancellable).
    pub fn unload_repo(&self, repo_uuid: Uuid) -> Result<(), ApiError> {
        // Already unloaded, its root gone: unloading it forgets it.
        if self.lost.lock_recover().remove(&repo_uuid).is_some() {
            return Ok(());
        }
        let removed = {
            let mut repos = self.repos.lock_recover();
            let Some(repo_state) = repos.get(&repo_uuid) else {
                return Err(ApiError::not_found(format!("Repository not found: {repo_uuid}")));
            };
            if repo_state.is_revert_locked() {
                return Err(ApiError::conflict(
                    "repository is in a coordinated revert; commit or abort it first",
                ));
            }
            if repo_state.tasks.has_active_cancellable() {
                return Err(ApiError::conflict(
                    "a task is in progress; stop it first, then unload",
                ));
            }
            if repo_state.tasks.has_active_load() {
                // The warmup holds the connection; removing the repo now would
                // leave its database locked with no reachable task to wait on.
                return Err(ApiError::conflict(
                    "repository is warming up; wait for the load to finish, then unload",
                ));
            }
            repos.remove(&repo_uuid)
            // The `repos` guard is released at the end of this block, before the
            // `Arc` is dropped below.
        };
        // Dropping the last `Arc` runs `RepoHandles::drop` (watcher stopped,
        // executor joined) and closes the connection (releasing the lock). Done
        // outside the map lock so the executor-thread join cannot block another
        // repository operation that needs the map.
        drop(removed);
        Ok(())
    }

    /// Fetches a loaded repository or fails with 404.
    pub fn repo(&self, repo_uuid: Uuid) -> Result<Arc<RepoState>, ApiError> {
        if let Some(repo) = self.repos.lock_recover().get(&repo_uuid) {
            return Ok(Arc::clone(repo));
        }
        if let Some(lost) = self.lost.lock_recover().get(&repo_uuid) {
            return Err(ApiError::unavailable(lost.message.clone()));
        }
        Err(ApiError::not_found(format!("Repository not found: {repo_uuid}")))
    }

    /// The repository, if it can serve *data*.
    ///
    /// A repository is registered before it is warm, so that its state — its
    /// entry in the listing, and the `load` task carrying the phase it is on —
    /// is readable while it warms. Its data is not: the query engine and the
    /// executor both run against accelerators that are not built yet, so there
    /// is no slower answer to give, only none (doc "Creating and loading a repository").
    pub fn ready_repo(&self, repo_uuid: Uuid) -> Result<Arc<RepoState>, ApiError> {
        let repo = self.repo(repo_uuid)?;
        if !repo.is_ready() {
            return Err(ApiError::unavailable(format!(
                "repository {repo_uuid} is still loading; watch its `load` task"
            )));
        }
        if !repo.root_present() {
            return Err(ApiError::unavailable(repo.root_lost_message()));
        }
        Ok(repo)
    }

    /// Loaded repositories, sorted by UUID. `include_system` keeps daemon-internal
    /// repos (sync plan repos, doc "The sync plan") that are otherwise hidden.
    pub fn list_repos(&self, include_system: bool) -> Vec<RepoInfo> {
        // A repository found lost a moment ago is still in the map until its
        // unload runs: it is not one a client can use any more.
        let mut infos: Vec<RepoInfo> =
            self.repos.lock_recover().values().map(|r| r.info()).collect();
        infos.retain(|i| (include_system || !i.system) && !i.lost);
        infos.sort_by_key(|i| i.repo_uuid);
        infos
    }

    /// The repositories unloaded because their root went away, still listed
    /// until they are loaded again or unloaded (doc "When the root moves") —
    /// what `GET /repos?lost=true` adds. Apart from the loaded ones on purpose:
    /// a client mapping paths to repositories must not find one under a root
    /// that is no longer its own.
    pub fn lost_repos(&self, include_system: bool) -> Vec<RepoInfo> {
        let mut infos: Vec<RepoInfo> =
            self.repos.lock_recover().values().map(|r| r.info()).filter(|i| i.lost).collect();
        let tombstones = self.lost.lock_recover();
        infos.retain(|i| !tombstones.contains_key(&i.repo_uuid));
        infos.extend(tombstones.values().map(|l| l.info.clone()));
        infos.retain(|i| include_system || !i.system);
        infos.sort_by_key(|i| i.repo_uuid);
        infos
    }

    /// One loaded repository's info, or 404.
    pub fn repo_info(&self, repo_uuid: Uuid) -> Result<RepoInfo, ApiError> {
        let repo = self.repo(repo_uuid)?;
        if !repo.root_present() {
            return Err(ApiError::unavailable(repo.root_lost_message()));
        }
        Ok(repo.info())
    }

    /// Renames a loaded repository, keeping names unique among loaded repos
    /// (409 on clash) and persisting to `config.json`.
    pub fn rename_repo(&self, repo_uuid: Uuid, new_name: &str) -> Result<RepoInfo, ApiError> {
        let target = {
            let repos = self.repos.lock_recover();
            if repos.iter().any(|(u, r)| *u != repo_uuid && r.name() == new_name) {
                return Err(ApiError::conflict(format!(
                    "a repository named '{new_name}' is already loaded; names must be unique"
                )));
            }
            repos
                .get(&repo_uuid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("Repository not found: {repo_uuid}")))?
        };
        target
            .rename(new_name.to_string())
            .map_err(|e| ApiError::internal(format!("failed to persist the rename: {e}")))?;
        Ok(target.info())
    }

    /// All tasks across every loaded repository (global `GET /tasks`).
    pub fn all_tasks(&self) -> Vec<crate::tasks::TaskView> {
        let repos = self.repos.lock_recover();
        let mut tasks: Vec<crate::tasks::TaskView> =
            repos.values().flat_map(|r| r.tasks.list()).collect();
        tasks.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        tasks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::{Placement, Regime, Source, WatcherHandle};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A source whose placement signals that it started, then blocks until
    /// the test releases it — a walk of a large tree, made to last.
    struct BlockingSource {
        entered: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Source for BlockingSource {
        fn name(&self) -> &'static str {
            "blocking"
        }
        fn regime(&self) -> Regime {
            Regime::Budget
        }
        fn refresh(
            &self,
            _conn: &dyn crate::store::Store,
            _cache: &Forest,
            _root: &Path,
            _internal_dir: &crate::untracked::Untracked,
            _cap: Option<usize>,
        ) -> Placement {
            let _ = self.entered.lock_recover().send(());
            let _ = self.release.lock_recover().recv();
            Placement { watched: 0, starved: 0, frontier: Vec::new() }
        }
        fn watched(&self) -> usize {
            0
        }
        fn watched_set(&self) -> HashSet<PathBuf> {
            HashSet::new()
        }
        fn maintain(
            &self,
            _repo: &RepoState,
            _root: &Path,
            _internal_dir: &crate::untracked::Untracked,
            _events: &[(crate::executor::FsEvent, Option<i64>)],
        ) {
        }
    }

    /// `GET /watch` is what the GUI polls while a repository loads, and the
    /// load's last step places the watches — a walk of every eligible
    /// directory, seconds on a large tree. The view must not wait for it: the
    /// slow log of a real repository held a `GET /watch` of 2 to 2.6 s.
    #[test]
    fn the_watch_view_answers_while_the_watches_are_placed() {
        let root = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf_state_watch_view_{}", Uuid::new_v4()));
        crate::repo::seed_test_config(&root);
        let state = AppState::new(
            crate::daemon_config::parse_config(
                include_str!("../default-config/config.toml"),
                std::path::Path::new("shipped"),
            )
            .unwrap()
            .settings,
        );
        let uuid = state.init_repo(&root, None, None, false).unwrap();
        let repo = state.repo(uuid).unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let source = Arc::new(BlockingSource {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        });
        repo.handles.lock_recover().as_mut().unwrap().watcher = WatcherHandle::from_source(source);

        let walking = Arc::clone(&repo);
        let walker = std::thread::spawn(move || {
            let conn = walking.conn.lock_recover();
            walking.refresh_watches(&conn);
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).expect("the placement started");

        let (answer_tx, answer_rx) = mpsc::channel();
        let viewing = Arc::clone(&repo);
        std::thread::spawn(move || {
            let _ = answer_tx.send((
                viewing.watched_dirs(),
                viewing.watch_backend(),
                viewing.watch_budget_regime(),
                viewing.watch_backend_reason(),
            ));
        });
        let answered = answer_rx.recv_timeout(Duration::from_secs(5));

        release_tx.send(()).unwrap();
        walker.join().unwrap();
        drop(repo);
        state.unload_repo(uuid).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        let (_, backend, budget, _) = answered.expect("the watch view waited for the placement");
        assert_eq!(backend, "blocking");
        assert!(budget);
    }

    /// A release that gives up says the repository is unloaded — it is, and
    /// loading it back could only fail while the store is held.
    #[test]
    fn a_release_that_gives_up_says_the_repository_is_unloaded() {
        let settings = crate::daemon_config::parse_config(
            include_str!("../default-config/config.toml"),
            std::path::Path::new("shipped"),
        )
        .unwrap()
        .settings;
        let state = AppState::new(settings);
        let root = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf_state_release_{}", Uuid::new_v4()));
        crate::repo::seed_test_config(&root);
        let uuid = state.init_repo(&root, None, None, false).unwrap();
        let held = state.repo(uuid).unwrap();

        let answer = state.release_within(uuid, Duration::from_millis(20));
        let loaded = state.repos.lock_recover().contains_key(&uuid);
        drop(held);
        let _ = std::fs::remove_dir_all(&root);

        let error = answer.expect_err("the release gave up");
        assert!(error.message.contains("unloaded"), "{}", error.message);
        assert!(error.message.contains("mf repo load"), "{}", error.message);
        assert!(!loaded, "the repository is listed loaded");
    }

    /// The hook a lost root sets off runs on a thread of its own, so it can
    /// come after a `load` that found the root lost has already put the
    /// repository back (doc "When the root moves"): it must unload the one that
    /// fired it, never whatever holds the uuid by then.
    #[test]
    fn a_lost_root_unloads_only_the_repository_that_lost_it() {
        let settings = crate::daemon_config::parse_config(
            include_str!("../default-config/config.toml"),
            std::path::Path::new("shipped"),
        )
        .unwrap()
        .settings;
        let state = AppState::new(settings);
        let dir = |tag: &str| {
            let root = std::env::temp_dir()
                .join("metafolder-tests")
                .join(format!("mf_state_lost_{tag}_{}", Uuid::new_v4()));
            crate::repo::seed_test_config(&root);
            root
        };
        let (old_root, new_root) = (dir("old"), dir("new"));
        let old_uuid = state.init_repo(&old_root, None, None, false).unwrap();
        let new_uuid = state.init_repo(&new_root, None, None, false).unwrap();
        let old = state.repos.lock_recover().remove(&old_uuid).unwrap();
        // The repository loaded back under the uuid, as far as the map can tell.
        let back = state.repo(new_uuid).unwrap();
        state.repos.lock_recover().insert(old_uuid, Arc::clone(&back));

        unload_lost(&state.repos, &state.lost, old_uuid, &Arc::downgrade(&old));

        let still = state.repos.lock_recover().get(&old_uuid).cloned();
        let lost = state.lost.lock_recover().contains_key(&old_uuid);
        state.repos.lock_recover().remove(&old_uuid);
        drop((back, old));
        state.unload_repo(new_uuid).unwrap();
        let _ = std::fs::remove_dir_all(&old_root);
        let _ = std::fs::remove_dir_all(&new_root);

        assert!(still.is_some(), "the repository loaded back was unloaded");
        assert!(!lost, "the repository loaded back was listed lost");
    }
}
