//! Mount points (doc "Mount points", doc "Mount point detection").
//!
//! A directory inside a repository can be the mount point of a removable or
//! network volume. Unmounted, it is an ordinary empty directory — nothing in
//! its content tells that state apart from "the user deleted everything", so
//! the daemon records the mount point explicitly (`mfr_mount` on the directory
//! metarecord) and freezes the subtree while nothing is mounted there
//! (doc "Offline subtrees").
//!
//! Detection asks the kernel: on Linux, a path is a mount point iff it appears
//! in `/proc/self/mountinfo`, cached as a short-lived snapshot ([`table`]).
//! Elsewhere — and if that file cannot be read — it falls back to the device-id
//! comparison: a directory is a mount point iff its `st_dev` differs from its
//! parent's.
//!
//! The two disagree in both directions, which is why the table wins where it
//! exists. A bind mount of a directory from the *same* filesystem shares its
//! superblock, so its device id equals its parent's and `st_dev` misses it
//! entirely — yet `umount` still empties it. (Every real filesystem — ext4,
//! btrfs, tmpfs, NFS, and every FUSE mount such as gocryptfs or sshfs — has its
//! own superblock, so only that sharing case is invisible.) Conversely btrfs
//! gives each *subvolume* an anonymous device id, so `st_dev` calls a plain
//! subvolume boundary a mount point although nothing is mounted there and
//! nothing can be unplugged.
// The mount table and its following are Linux's (`/proc/self/mountinfo`):
// elsewhere the parser and the follower's state are unused (doc "Platform").
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use uuid::Uuid;

use crate::forest::Forest;

/// The daemon-written field marking a directory metarecord as a mount point.
pub const FIELD: &str = "mfr_mount";

/// The identity of the volume mounted at `abs` right now, or `None` when `abs`
/// is not a mount point. The string is best-effort and *opaque to callers*:
/// `uuid:…` / `label:…` / `device:…` / the bare `mounted` fallback
/// (doc "mfr_mount").
pub fn probe(abs: &Path) -> Option<String> {
    if !is_mount_point(abs) {
        return None;
    }
    Some(identity(abs).unwrap_or_else(|| "mounted".to_string()))
}

/// Whether `abs` is a mount point right now.
///
/// The kernel's table answers when it can be read (Linux): it is authoritative
/// — it sees a bind mount of the same filesystem, which shares its parent's
/// device id, and it does *not* mistake a btrfs subvolume boundary for a mount.
/// Otherwise the device-id comparison stands in (see the module docs).
pub fn is_mount_point(abs: &Path) -> bool {
    // Matched verbatim against the table's canonical paths: every path the
    // daemon builds starts at the canonicalized repository root and never
    // traverses a symlinked directory (neither the walk nor the watcher follows
    // one), so the two forms agree without a `canonicalize` syscall per probe.
    let table = table::current();
    if !table.is_empty() {
        return table.contains(abs);
    }
    dev_differs_from_parent(abs)
}

/// Fallback probe: `abs` sits on a different filesystem than its parent
/// directory. False for a path that cannot be stat-ed and for a filesystem root
/// (no parent to compare against).
#[cfg(unix)]
fn dev_differs_from_parent(abs: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = std::fs::symlink_metadata(abs) else {
        return false; // Gone or unreadable: not a live mount point.
    };
    let Some(parent) = abs.parent() else {
        return false; // A filesystem root has nothing to compare against.
    };
    match std::fs::metadata(parent) {
        Ok(pmd) => md.dev() != pmd.dev(),
        Err(_) => false,
    }
}

/// On Windows, a folder a volume is mounted in (`mountvol`, Disk Management):
/// no mount table to read, no device id to compare, but the system names the
/// volume mounted there (doc "Mount point detection").
#[cfg(not(unix))]
fn dev_differs_from_parent(abs: &Path) -> bool {
    metafolder_core::fsentry::volume_folder(abs)
}

/// State of a declared mount point, computed against the disk at request time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MountState {
    /// A volume is mounted and reports the expected identity.
    Online,
    /// A volume is mounted, but its identity differs from the recorded one.
    /// The subtree is *not* frozen: those files exist.
    Mismatch,
    /// Nothing is mounted there: the subtree is frozen.
    Offline,
}

/// One declared mount point (a metarecord carrying [`FIELD`]) and its state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MountPoint {
    #[serde(with = "metafolder_core::metarecord::hex_uuid")]
    pub uuid: Uuid,
    /// Repo-root-relative path, or `None` when `mfr_path` no longer resolves.
    pub path: Option<String>,
    /// The stored `mfr_mount` value.
    pub expected: String,
    /// The identity read from disk right now; `None` when nothing is mounted.
    pub current: Option<String>,
    pub state: MountState,
}

/// A declared mount point as the *database* knows it: a [`MountPoint`] without
/// the half that depends on the disk.
///
/// Split out because this is the half a reader can hold on to. It changes only
/// when a write declares or removes a mount point, whereas the state is probed
/// afresh on every request — so a reader that cannot take the repository right
/// now (a long write holds the connection for its whole transaction) still has the committed set in hand, and answers from it
/// (see [`crate::state::RepoState::declared_mounts`]).
#[derive(Debug, Clone)]
pub struct DeclaredMount {
    pub uuid: Uuid,
    /// Repo-root-relative path, as displayed, or `None` when `mfr_path` no
    /// longer resolves.
    pub path: Option<String>,
    /// The same path as its exact bytes: what is probed on disk. The displayed
    /// path of a name that is not UTF-8 names nothing there (doc "Tree names").
    pub rel: Option<crate::relpath::RelPath>,
    /// The stored `mfr_mount` value.
    pub expected: String,
}

/// The repository's declared mount points, read from the database: every
/// metarecord carrying [`FIELD`], with the path it sits at.
pub fn declared_set(conn: &dyn crate::store::Store, cache: &Forest) -> Result<Vec<DeclaredMount>> {
    let mut out = Vec::new();
    for (uuid, expected) in crate::lookup::string_owners(conn, FIELD)? {
        let rel = cache.rel_path_of(conn, uuid)?;
        let path = rel.as_ref().map(crate::relpath::RelPath::display);
        out.push(DeclaredMount { uuid, path, rel, expected });
    }
    Ok(out)
}

/// The state of each declared mount point, probed against the disk right now
/// (one `lstat` pair per mount point, no walk). Ordered by path.
pub fn states(declared: &[DeclaredMount], root: &Path) -> Vec<MountPoint> {
    let mut out: Vec<MountPoint> = declared
        .iter()
        .map(|m| {
            let current = m.rel.as_ref().and_then(|rel| probe(&rel.to_abs(root)));
            let state = match &current {
                None => MountState::Offline,
                Some(current) if *current == m.expected => MountState::Online,
                Some(_) => MountState::Mismatch,
            };
            MountPoint {
                uuid: m.uuid,
                path: m.path.clone(),
                expected: m.expected.clone(),
                current,
                state,
            }
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Every declared mount point of the repository, with its current state — the
/// two halves in one step, for a caller that already holds the repository.
pub fn declared(
    conn: &dyn crate::store::Store,
    cache: &Forest,
    root: &Path,
) -> Result<Vec<MountPoint>> {
    Ok(states(&declared_set(conn, cache)?, root))
}

/// The repo-root-relative paths of the mount points nothing may enter: the
/// *offline* ones, whose subtrees every component must leave frozen (doc
/// "Offline subtrees"), and the *second* mounts of what the repository
/// reaches already, walked and watched once, elsewhere (doc "Second mounts").
#[derive(Debug, Clone, Default)]
pub struct OfflineMounts {
    paths: Vec<String>,
    second: Vec<String>,
}

impl OfflineMounts {
    /// Whether `rel` (repo-root-relative, leading `/`) is at or below an
    /// offline mount point or a second mount.
    pub fn contains(&self, rel: &str) -> bool {
        self.paths.iter().chain(&self.second).any(|m| {
            rel == m
                || (rel.len() > m.len() && rel.starts_with(m) && rel.as_bytes()[m.len()] == b'/')
        })
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.second.is_empty()
    }

    /// The offline mount point paths themselves.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The second mounts' paths.
    pub fn second(&self) -> &[String] {
        &self.second
    }
}

/// Computes the offline mount points of the repository (one `lstat` pair per
/// declared mount point, no walk).
pub fn offline(
    conn: &dyn crate::store::Store,
    cache: &Forest,
    root: &Path,
) -> Result<OfflineMounts> {
    let mut paths = Vec::new();
    for (uuid, _) in crate::lookup::string_owners(conn, FIELD)? {
        // A mount point whose own `mfr_path` is gone freezes nothing: there is
        // no subtree left to protect, and its records are ordinary orphans.
        // Probed at its exact bytes, kept as displayed: what `contains` is
        // asked with.
        let Some(rel) = cache.rel_path_of(conn, uuid)? else {
            continue;
        };
        if !is_mount_point(&rel.to_abs(root)) {
            paths.push(rel.display());
        }
    }
    let second = table::current()
        .second_mounts_under(root)
        .iter()
        .filter_map(|abs| {
            let rel = abs.strip_prefix(root).ok()?;
            let mut out = crate::relpath::RelPath::root();
            for name in rel.iter() {
                out = out.child(metafolder_core::metarecord::TreeName::from_bytes(
                    crate::relpath::file_name_bytes(name),
                ));
            }
            Some(out.display())
        })
        .collect();
    Ok(OfflineMounts { paths, second })
}

/// Whether a filesystem type is a network one: a key-value store refuses to
/// live there (doc "Storage safety": LMDB's memory map and locks are not
/// safe over NFS, SMB or SSHFS). FUSE is judged by what it carries — a local
/// drive through `fuse.ntfs-3g` is not remote.
pub fn is_network_filesystem(fstype: &str) -> bool {
    const NETWORK: &[&str] = &[
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "ncpfs",
        "9p",
        "afs",
        "ceph",
        "glusterfs",
        "lustre",
        "gfs2",
        "ocfs2",
        "davfs",
        "fuse.sshfs",
        "fuse.rclone",
        "fuse.s3fs",
        "fuse.gcsfuse",
        "fuse.glusterfs",
        "fuse.cephfs",
        "fuse.davfs2",
    ];
    NETWORK.contains(&fstype)
}

/// The network filesystem `abs` is on, if it is on one (see
/// [`is_network_filesystem`]). Where the mount table cannot be read, nothing
/// is known, and nothing is refused.
pub fn network_filesystem(abs: &Path) -> Option<String> {
    let table = table::current();
    table.filesystem_of(abs).filter(|t| is_network_filesystem(t)).map(str::to_string)
}

/// A snapshot of the kernel's mount table: which paths are mount points, and
/// what is mounted there.
#[derive(Debug, Default)]
pub struct MountTable {
    by_path: HashMap<PathBuf, MountInfoEntry>,
}

impl MountTable {
    /// Parses `/proc/self/mountinfo` content.
    #[cfg(test)]
    fn from_text(text: &str) -> Self {
        Self::from_bytes(text.as_bytes())
    }

    /// Parses `/proc/self/mountinfo` content as its bytes: the kernel writes a
    /// mount point's name as it is, UTF-8 or not.
    fn from_bytes(bytes: &[u8]) -> Self {
        MountTable { by_path: parse_mountinfo(bytes) }
    }

    /// Whether `abs` is itself a mount point (not merely below one).
    pub fn contains(&self, abs: &Path) -> bool {
        self.by_path.contains_key(abs)
    }

    /// The mount points strictly under `root`, each with its device — what a
    /// repository's watch set depends on ([`follow`]). Sorted.
    pub fn points_under(&self, root: &Path) -> Vec<(PathBuf, (u64, u64))> {
        let mut out: Vec<(PathBuf, (u64, u64))> = self
            .by_path
            .iter()
            .filter(|(p, _)| p.starts_with(root) && p.as_path() != root)
            .map(|(p, e)| (p.clone(), (e.major, e.minor)))
            .collect();
        out.sort();
        out
    }

    /// The mount points under `root` showing what the repository reaches
    /// already (doc "Second mounts"): a filesystem, or a part of it, seen
    /// through the root itself or through a mount made before it. Entered once
    /// — like a symlinked directory, a second mount is an entry, never walked.
    /// A mount beneath one of them is not reached at all, and not listed.
    /// Sorted.
    pub fn second_mounts_under(&self, root: &Path) -> Vec<PathBuf> {
        let Some((at, own)) = root.ancestors().find_map(|a| self.by_path.get_key_value(a)) else {
            return Vec::new();
        };
        // Where the root itself is, in its own filesystem.
        let inside = root.strip_prefix(at).unwrap_or(Path::new(""));
        let mut reached = vec![((own.major, own.minor), own.root.join(inside))];
        let mut under: Vec<(&PathBuf, &MountInfoEntry)> = self
            .by_path
            .iter()
            .filter(|(p, _)| p.starts_with(root) && p.as_path() != root)
            .collect();
        under.sort_by_key(|(_, e)| e.order);
        let mut out: Vec<PathBuf> = Vec::new();
        for (point, e) in under {
            if out.iter().any(|second| point.starts_with(second)) {
                continue;
            }
            let dev = (e.major, e.minor);
            if reached.iter().any(|(d, part)| *d == dev && e.root.starts_with(part)) {
                out.push(point.clone());
            } else {
                reached.push((dev, e.root.clone()));
            }
        }
        out.sort();
        out
    }

    /// The type of the filesystem `abs` is on: its nearest mount point's.
    /// `None` when the table is empty (unreadable).
    pub fn filesystem_of(&self, abs: &Path) -> Option<&str> {
        abs.ancestors().find_map(|dir| self.by_path.get(dir)).map(|e| e.fstype.as_str())
    }

    fn entry(&self, abs: &Path) -> Option<&MountInfoEntry> {
        self.by_path.get(abs)
    }

    fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }
}

/// The kernel mount table, re-read at most once per [`TTL`].
///
/// Every directory a reconcile creates or refreshes asks "is this a mount
/// point?", and `/proc/self/mountinfo` is regenerated by the kernel on each
/// read — so reading it per directory would cost thousands of syscalls a run.
/// A process-wide snapshot with a short time-to-live costs one read per second
/// instead, and staleness is harmless here: plugging a volume in triggers no
/// reconcile of its own, and the next operation picks it up.
pub mod table {
    use super::*;
    use metafolder_core::sync::MutexExt;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// How long a snapshot is reused. Short enough that a volume plugged in
    /// mid-session is seen almost at once, long enough that a walk of 100 000
    /// directories reads the file a handful of times.
    const TTL: Duration = Duration::from_secs(1);

    /// The snapshot and when it was read.
    type Cached = Option<(Instant, Arc<MountTable>)>;

    static CACHE: OnceLock<Mutex<Cached>> = OnceLock::new();

    /// Drops the snapshot: the table has changed ([`super::follow`]), and the
    /// next caller reads it again.
    pub fn invalidate() {
        if let Some(cell) = CACHE.get() {
            *cell.lock_recover() = None;
        }
    }

    /// The current snapshot, re-reading the table when the cached one has
    /// expired. An unreadable table (no `/proc`, a hardened container) yields
    /// an empty one, and callers then fall back to the device-id comparison.
    pub fn current() -> Arc<MountTable> {
        let cell = CACHE.get_or_init(|| Mutex::new(None));
        let mut guard = cell.lock_recover();
        if let Some((read_at, table)) = guard.as_ref() {
            if read_at.elapsed() < TTL {
                return Arc::clone(table);
            }
        }
        let table = Arc::new(read_table());
        *guard = Some((Instant::now(), Arc::clone(&table)));
        table
    }

    #[cfg(target_os = "linux")]
    fn read_table() -> MountTable {
        // Bytes, never text: one mount point anywhere whose name is not
        // UTF-8 made the whole table unreadable as text.
        match std::fs::read("/proc/self/mountinfo") {
            Ok(bytes) => MountTable::from_bytes(&bytes),
            Err(_) => MountTable::default(),
        }
    }

    /// No mount table without `/proc`: the empty snapshot sends every caller to
    /// the device-id comparison (doc "Mount point detection").
    #[cfg(not(target_os = "linux"))]
    fn read_table() -> MountTable {
        MountTable::default()
    }
}

// ── Following the table ─────────────────────────────────────────────────────

/// Follows the kernel's mount table for the loaded repositories (doc "Offline
/// subtrees"): a drive plugged in or unplugged under a root changes what the
/// budget regime must watch — an inotify watch is on an inode, and the path
/// of a mount point names another one once something is mounted there or
/// leaves it. The kernel signals a change of `/proc/self/mountinfo`
/// ([`metafolder_watchd::fanotify::MountWatch`], as the broker follows it);
/// each repository whose mount points changed is told which
/// ([`crate::state::RepoState::mounts_changed`]).
///
/// One thread for the process, holding the repositories weakly. Where the
/// table cannot be watched (no `/proc`), nothing is followed: a drive plugged
/// in is then watched from the next placement on.
pub mod follow {
    use super::*;
    use crate::state::RepoState;
    use metafolder_core::sync::MutexExt;
    use std::sync::{Mutex, OnceLock, Weak};

    struct Followed {
        repo: Weak<RepoState>,
        root: PathBuf,
        points: Vec<(PathBuf, (u64, u64))>,
    }

    static FOLLOWED: OnceLock<Option<Mutex<Vec<Followed>>>> = OnceLock::new();

    /// Starts following the mount points under `repo`'s root.
    pub fn register(repo: &Arc<RepoState>) {
        let Some(followed) = FOLLOWED.get_or_init(start) else { return };
        let mut followed = followed.lock_recover();
        followed.retain(|f| f.repo.strong_count() > 0);
        // Under the lock the thread compares under: a change it reads before
        // this entry is in is in `points` already.
        table::invalidate();
        let root = repo.config.root.clone();
        let points = table::current().points_under(&root);
        followed.push(Followed { repo: Arc::downgrade(repo), root, points });
    }

    /// Linux signals a change of its mount table; elsewhere nothing is
    /// followed, as where the table cannot be watched (doc "Platform").
    #[cfg(not(target_os = "linux"))]
    fn start() -> Option<Mutex<Vec<Followed>>> {
        None
    }

    #[cfg(target_os = "linux")]
    fn start() -> Option<Mutex<Vec<Followed>>> {
        let mut watch = match metafolder_watchd::fanotify::MountWatch::open() {
            Ok(watch) => watch,
            Err(err) => {
                crate::diagnostics::warn(
                    "watcher",
                    format!("{err:#}: a drive plugged in is watched from the next placement on"),
                );
                return None;
            }
        };
        std::thread::spawn(move || loop {
            if let Err(err) = watch.wait() {
                crate::diagnostics::warn("watcher", format!("{err:#}: mounts no longer followed"));
                return;
            }
            if let Some(Some(followed)) = FOLLOWED.get() {
                changed(&mut followed.lock_recover());
            }
        });
        Some(Mutex::new(Vec::new()))
    }

    /// The table changed: each repository whose mount points did is told
    /// which, on a thread of its own — it waits for the repository's lock.
    #[cfg(target_os = "linux")]
    fn changed(followed: &mut Vec<Followed>) {
        table::invalidate();
        let table = table::current();
        followed.retain(|f| f.repo.strong_count() > 0);
        for f in followed.iter_mut() {
            let now = table.points_under(&f.root);
            if now == f.points {
                continue;
            }
            let mut moved: Vec<PathBuf> = now
                .iter()
                .filter(|p| !f.points.contains(p))
                .chain(f.points.iter().filter(|p| !now.contains(p)))
                .map(|(p, _)| p.clone())
                .collect();
            moved.sort();
            moved.dedup();
            f.points = now;
            let repo = f.repo.clone();
            std::thread::spawn(move || {
                if let Some(repo) = repo.upgrade() {
                    repo.mounts_changed(&moved);
                }
            });
        }
    }
}

// ── Volume identity ─────────────────────────────────────────────────────────

/// Best-effort identity of the volume mounted at `abs`, `None` when nothing
/// identifiable could be read (the caller falls back to `mounted`).
#[cfg(target_os = "linux")]
fn identity(abs: &Path) -> Option<String> {
    let table = table::current();
    let canonical = abs.canonicalize().unwrap_or_else(|_| abs.to_path_buf());
    let entry = table.entry(&canonical)?;
    if let Some(uuid) = by_dev("/dev/disk/by-uuid", entry.major, entry.minor) {
        return Some(format!("uuid:{uuid}"));
    }
    if let Some(label) = by_dev("/dev/disk/by-label", entry.major, entry.minor) {
        return Some(format!("label:{label}"));
    }
    Some(format!("device:{}", entry.source))
}

/// On Windows, the serial number of the volume mounted at `abs`: written in
/// the filesystem when it is formatted, so the same drive plugged into
/// another machine is still recognised (doc "mfr_mount").
#[cfg(windows)]
fn identity(abs: &Path) -> Option<String> {
    // Followed: the root of the volume mounted there, not the folder holding it.
    let id = metafolder_core::file_identity::of(abs, true)?;
    Some(format!("serial:{:x}", id.volume))
}

/// No mount table without a `libc` dependency; the identity degrades to the
/// bare `mounted` marker (doc "mfr_mount").
#[cfg(not(any(target_os = "linux", windows)))]
fn identity(_abs: &Path) -> Option<String> {
    None
}

/// The name under `dir` (`/dev/disk/by-uuid`, `/dev/disk/by-label`) whose block
/// device is `major:minor`. Matching on the resolved `rdev` rather than on the
/// symlink target makes it immune to `/dev/mapper` indirections and multi-hop
/// symlinks.
#[cfg(target_os = "linux")]
fn by_dev(dir: &str, major: u64, minor: u64) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        // `metadata` follows the symlink to the block device node itself.
        let Ok(md) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if major_minor(md.rdev()) == (major, minor) {
            return entry.file_name().to_str().map(str::to_owned);
        }
    }
    None
}

/// One `/proc/self/mountinfo` line, reduced to what identifies the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MountInfoEntry {
    major: u64,
    minor: u64,
    /// Where in its filesystem the mount starts (`/` for the whole of it, a
    /// directory of it for a bind).
    root: PathBuf,
    /// Its line in the table: mounts are listed in the order they were made.
    order: usize,
    /// The filesystem type: `ext4`, `nfs4`, `fuse.sshfs`, …
    fstype: String,
    /// The mount source: `/dev/sdb1`, `user@host:/export`, `tmpfs`, …
    source: String,
}

/// Parses `/proc/self/mountinfo`: `id parent major:minor root mountpoint
/// options [optional fields] - fstype source superoptions`. Later lines win, so
/// a directory mounted over twice reports the volume actually visible.
fn parse_mountinfo(bytes: &[u8]) -> HashMap<PathBuf, MountInfoEntry> {
    #[cfg(unix)]
    let path = |field: &[u8]| {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(unescape(field)))
    };
    // Only Linux has the table: elsewhere it is only parsed in tests.
    #[cfg(not(unix))]
    let path = |field: &[u8]| PathBuf::from(String::from_utf8_lossy(&unescape(field)).into_owned());
    let mut out = HashMap::new();
    for (order, line) in bytes.split(|b| *b == b'\n').enumerate() {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        if fields.len() < 7 {
            continue;
        }
        let Some((major, minor)) =
            std::str::from_utf8(fields[2]).ok().and_then(|f| f.split_once(':'))
        else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major.parse(), minor.parse()) else {
            continue;
        };
        // The variable-length optional fields end at a lone `-`; the mount
        // source is the second field after it.
        let Some(sep) = fields.iter().position(|f| *f == b"-") else {
            continue;
        };
        let (Some(fstype), Some(source)) = (fields.get(sep + 1), fields.get(sep + 2)) else {
            continue;
        };
        out.insert(
            path(fields[4]),
            MountInfoEntry {
                major,
                minor,
                root: path(fields[3]),
                order,
                fstype: String::from_utf8_lossy(fstype).into_owned(),
                source: String::from_utf8_lossy(&unescape(source)).into_owned(),
            },
        );
    }
    out
}

/// Unescapes the octal sequences the kernel writes in mountinfo paths
/// (`\040` space, `\011` tab, `\012` newline, `\134` backslash).
fn unescape(bytes: &[u8]) -> Vec<u8> {
    // Bytes, not chars: a path may hold any byte but NUL, UTF-8 or not, and
    // rebuilding it char by char would mangle it.
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 4])
                .ok()
                .and_then(|oct| u8::from_str_radix(oct, 8).ok())
            {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Splits a Linux `dev_t` into `(major, minor)` (the glibc encoding, which
/// spreads both numbers over non-contiguous bit ranges).
fn major_minor(rdev: u64) -> (u64, u64) {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    (major, minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
25 30 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:5 - proc proc rw
36 25 8:17 / /media/my\\040disk rw,relatime - ext4 /dev/sdb1 rw
40 36 0:33 /sub /media/bind rw shared:9 master:2 - tmpfs tmpfs rw,size=1k
";

    /// The kernel writes a mount point's bytes as they are, escaping only
    /// space, tab, newline and backslash: a name that is not UTF-8 is a line
    /// of the table like any other. Read as text, it made the whole table
    /// unreadable — every repository then fell back to the device-id probe,
    /// and the refusal of a network filesystem was off; decoded lossily, the
    /// mount point matched no path.
    #[test]
    #[cfg(unix)]
    fn a_mount_point_that_is_not_utf8_is_read_as_its_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let table = MountTable::from_bytes(
            b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
2 1 8:17 / /media/caf\xe9 rw - ext4 /dev/sdb1 rw\n\
3 1 0:40 / /mnt/nas rw - nfs4 nas:/export rw\n",
        );
        let latin1 = Path::new(std::ffi::OsStr::from_bytes(b"/media/caf\xe9"));
        assert!(table.contains(latin1), "the mount point, exactly");
        assert_eq!(table.filesystem_of(Path::new("/mnt/nas/x")), Some("nfs4"), "and the rest");
    }

    #[test]
    fn a_path_is_on_the_filesystem_of_its_nearest_mount_point() {
        let table = MountTable::from_text(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 0:40 / /mnt/nas rw - nfs4 nas:/export rw
3 1 0:41 / /mnt/remote rw - fuse.sshfs me@host:/ rw
4 3 8:2 / /mnt/remote/local rw - ext4 /dev/sdb1 rw
5 1 0:42 / /mnt/ntfs rw - fuse.ntfs-3g /dev/sdc1 rw
",
        );
        let fs = |p: &str| table.filesystem_of(Path::new(p)).map(str::to_string);
        assert_eq!(fs("/home/me/music").as_deref(), Some("ext4"));
        assert_eq!(fs("/mnt/nas").as_deref(), Some("nfs4"));
        assert_eq!(fs("/mnt/nas/music/.metafolder").as_deref(), Some("nfs4"));
        assert_eq!(fs("/mnt/remote/x").as_deref(), Some("fuse.sshfs"));
        assert_eq!(fs("/mnt/remote/local/x").as_deref(), Some("ext4"), "the nearest one");
        assert_eq!(fs("/mnt/nasty").as_deref(), Some("ext4"), "a component, not a prefix");
        assert!(is_network_filesystem("nfs4"));
        assert!(is_network_filesystem("fuse.sshfs"));
        assert!(is_network_filesystem("cifs"));
        assert!(!is_network_filesystem("ext4"));
        assert!(!is_network_filesystem("fuse.ntfs-3g"), "a local drive through FUSE");
    }

    #[test]
    fn mountinfo_parses_devices_sources_and_escaped_paths() {
        let mounts = parse_mountinfo(SAMPLE.as_bytes());
        assert_eq!(mounts.len(), 3);

        let disk = mounts.get(Path::new("/media/my disk")).expect("escaped mount point");
        assert_eq!((disk.major, disk.minor), (8, 17));
        assert_eq!(disk.source, "/dev/sdb1");

        let proc = mounts.get(Path::new("/proc")).expect("/proc");
        assert_eq!((proc.major, proc.minor), (0, 22));
        assert_eq!(proc.source, "proc");

        // Optional fields (`shared:9 master:2`) before the `-` separator must
        // not shift the fstype/source columns.
        assert_eq!(mounts.get(Path::new("/media/bind")).unwrap().source, "tmpfs");
    }

    #[test]
    fn the_table_reports_a_bind_mount_the_device_id_cannot_see() {
        // A bind mount of a directory from the *same* filesystem shares its
        // superblock, so its device id equals its parent's and the `st_dev`
        // comparison calls it "not a mount point" — while `umount` still makes
        // its whole content vanish. The kernel's own table is what closes that
        // hole (verified against a real `mount --bind` in a user namespace).
        let table = MountTable::from_text(
            "1 0 8:1 / /home rw - ext4 /dev/sda1 rw\n\
             2 1 8:1 /photos /home/user/repo/photos rw - ext4 /dev/sda1 rw\n",
        );
        assert!(table.contains(Path::new("/home/user/repo/photos")));
        assert!(table.contains(Path::new("/home")));
        assert!(!table.contains(Path::new("/home/user/repo")));
        assert!(!table.contains(Path::new("/home/user/repo/photos/2024")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_live_table_lists_the_filesystem_root() {
        // Whatever the machine, `/` is mounted — so an empty snapshot means the
        // table could not be read, and the caller must fall back to `st_dev`.
        assert!(table::current().contains(Path::new("/")));
    }

    #[test]
    fn a_filesystem_already_reached_in_the_repository_is_a_second_mount() {
        // `/media/usb` holds a drive (8:17) kept outside the repository; bound
        // at `photos`, then `copy`: `copy` is the second mount of it under the
        // root — and `copy/x`, mounted beneath it, is not reached either. A
        // subdirectory of the root's own filesystem bound into it is reached
        // already through the root; a bind of the drive's subdirectory, through
        // `photos`. Another drive is a drive of its own.
        let table = MountTable::from_text(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 8:17 / /media/usb rw - ext4 /dev/sdb1 rw
3 1 8:17 / /home/me/repo/photos rw - ext4 /dev/sdb1 rw
4 1 8:17 / /home/me/repo/copy rw - ext4 /dev/sdb1 rw
5 4 0:50 / /home/me/repo/copy/x rw - tmpfs tmpfs rw
6 1 8:1 /home/me/repo/docs /home/me/repo/docs-again rw - ext4 /dev/sda1 rw
7 1 8:1 /home/me/elsewhere /home/me/repo/elsewhere rw - ext4 /dev/sda1 rw
8 1 8:17 /2024 /home/me/repo/year rw - ext4 /dev/sdb1 rw
9 1 8:33 / /home/me/repo/other rw - ext4 /dev/sdc1 rw
",
        );
        let at = |p: &str| PathBuf::from(p);
        assert_eq!(
            table.second_mounts_under(Path::new("/home/me/repo")),
            [at("/home/me/repo/copy"), at("/home/me/repo/docs-again"), at("/home/me/repo/year"),]
        );
        assert_eq!(
            table.second_mounts_under(Path::new("/media/usb")),
            Vec::<PathBuf>::new(),
            "nothing of the drive's own is mounted under it"
        );
    }

    #[test]
    fn mountinfo_last_line_wins_for_an_overmounted_directory() {
        let text = "1 0 8:1 / /mnt rw - ext4 /dev/sda1 rw\n2 0 8:2 / /mnt rw - ext4 /dev/sda2 rw\n";
        assert_eq!(
            parse_mountinfo(text.as_bytes()).get(Path::new("/mnt")).unwrap().source,
            "/dev/sda2"
        );
    }

    #[test]
    fn dev_t_splits_into_major_and_minor() {
        assert_eq!(major_minor(0x811), (8, 17)); // /dev/sdb1
        assert_eq!(major_minor(0x10305), (259, 5)); // nvme: major > 0xfff
        assert_eq!(major_minor(0), (0, 0));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-mount-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_ordinary_directory_is_not_a_mount_point() {
        let dir = temp_dir("plain");
        assert!(!is_mount_point(&dir));
        assert_eq!(probe(&dir), None);
        // A file is never one either, nor is a path that does not exist.
        let file = dir.join("f");
        std::fs::write(&file, b"x").unwrap();
        assert!(!is_mount_point(&file));
        assert!(!is_mount_point(&dir.join("nope")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_is_a_mount_point_with_an_identity() {
        let proc = Path::new("/proc");
        if !proc.exists() {
            return; // No /proc (unusual container): nothing to assert.
        }
        assert!(is_mount_point(proc));
        let id = probe(proc).expect("a mounted filesystem always has an identity");
        assert!(
            id == "mounted"
                || id.starts_with("uuid:")
                || id.starts_with("label:")
                || id.starts_with("device:"),
            "unexpected identity form: {id}"
        );
    }

    #[test]
    fn offline_mounts_cover_the_point_itself_and_its_subtree() {
        let off =
            OfflineMounts { paths: vec!["/media/photos".into()], second: vec!["/copy".into()] };
        assert!(off.contains("/media/photos"));
        assert!(off.contains("/media/photos/2024/a.jpg"));
        assert!(!off.contains("/media/photos-backup/a.jpg"));
        assert!(!off.contains("/media"));
        assert!(!off.contains(""));
        assert!(off.contains("/copy/x"), "a second mount is never entered either");
        assert!(!off.contains("/copy-2"));
        assert_eq!(off.paths(), ["/media/photos"], "offline ones alone");
    }
}
