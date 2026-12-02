//! The tree source (doc "Watch sources and regimes"): `notify` watching the
//! repository's root *recursively* — one registration covering the whole
//! tree, as `ReadDirectoryChangesW` and FSEvents do natively. The coverage
//! regime, like the fanotify source: nothing is placed directory by
//! directory, nothing runs out, and `mfr_watch_exceeded` is honoured by
//! dropping what happens beneath it. The source off Linux; on Linux notify
//! emulates it with inotify, which is how it is tested there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use notify::Watcher as _;

use crate::executor::FsEvent;
use crate::forest::Forest;
use crate::state::RepoState;
use crate::watcher::inotify::{notify_watcher, platform_backend_name};
use crate::watcher::{Placement, Regime};

pub(crate) struct Source {
    /// Kept for its registration: dropping it ends the delivery.
    _watcher: Mutex<notify::RecommendedWatcher>,
}

impl Source {
    /// Creates the watcher and registers the root, recursively: from here on
    /// every change in the tree reaches the ingest thread through `tx`.
    pub(crate) fn start(
        repo: &Arc<RepoState>,
        tx: std::sync::mpsc::Sender<Vec<(FsEvent, Option<i64>)>>,
    ) -> Result<Arc<Self>> {
        let mut watcher = notify_watcher(repo, tx)?;
        let root = &repo.config.root;
        watcher
            .watch(root, notify::RecursiveMode::Recursive)
            .with_context(|| format!("watch {}", root.display()))?;
        Ok(Arc::new(Source { _watcher: Mutex::new(watcher) }))
    }
}

impl crate::watcher::Source for Source {
    fn name(&self) -> &'static str {
        platform_backend_name()
    }

    fn regime(&self) -> Regime {
        Regime::Coverage
    }

    fn refresh(
        &self,
        _conn: &dyn crate::store::Store,
        _cache: &Forest,
        _root: &Path,
        _internal_dir: &crate::untracked::Untracked,
        _cap: Option<usize>,
    ) -> Placement {
        // The registration holds the tree whatever eligibility says: the
        // event filter applies it (doc "Watch sources and regimes").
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
        _events: &[(FsEvent, Option<i64>)],
    ) {
        // The registration follows the tree's shape on its own.
    }
}
