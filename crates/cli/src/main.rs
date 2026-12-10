//! `mf` binary: argument parsing (clap) and dispatch to
//! [`metafolder_cli::commands`]. Exit codes (doc "Output and exit codes"): 0 success,
//! 1 operation failed, 2 usage error (clap also exits 2 on bad arguments).
//!
//! The command tree mirrors the data model (doc "The verb pattern"): a verb
//! quartet (`get`/`set`/`add`/`delete`) at the metarecord, field-name and
//! field-id levels, plus the `repo`/`task`/`log` management groups. Repository
//! and daemon are selected once by the global `-n`/`-u`/`-p` flags.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use metafolder_cli::commands::{self, Ctx};
use metafolder_cli::gui::{self, GuiCtx};
use metafolder_cli::log;
use metafolder_cli::sync;

#[derive(Parser)]
#[command(name = "mf", about = "metafolder CLI — thin client over the daemon HTTP API")]
struct Cli {
    /// Target repository by (unique) name
    #[arg(short = 'n', long = "name", env = "METAFOLDER_REPO_NAME")]
    repo_name: Option<String>,

    /// Target repository by UUID
    #[arg(short = 'u', long = "uuid", env = "METAFOLDER_REPO")]
    repo_uuid: Option<String>,

    /// Daemon port on 127.0.0.1 (default: `daemon-port` from the config)
    #[arg(short = 'p', long = "port", env = "METAFOLDER_DAEMON_PORT")]
    port: Option<u16>,

    /// Read this config file instead of yours — for scripts
    #[arg(long = "config", value_name = "FILE")]
    config: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Repository management (default: list)
    Repo {
        #[command(subcommand)]
        command: Option<RepoCommand>,
    },
    /// Background tasks (default: list)
    Task {
        #[command(subcommand)]
        command: Option<TaskCommand>,
    },
    /// Log contexts: name the work under way, so what is written in it is one context
    Context {
        #[command(subcommand)]
        command: ContextCommand,
    },
    /// The history of operations, by log context (default: list)
    Log {
        #[command(subcommand)]
        command: Option<LogCommand>,
    },
    /// Slow-operation log: what took seconds, and where the time went
    #[command(args_conflicts_with_subcommands = true)]
    Slow {
        /// `mf slow` alone is `mf slow list`, options included
        #[command(flatten)]
        list: SlowListArgs,
        #[command(subcommand)]
        command: Option<SlowCommand>,
    },
    /// Trash-bin: safely trash a file, or restore/prune (default: list)
    Trash {
        /// Move a tracked file into the trash (errors if it has no metarecord)
        #[arg(short = 'f', long = "file", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Trash even when something outside still references its metarecords
        #[arg(long)]
        force: bool,
        #[command(subcommand)]
        command: Option<TrashCommand>,
    },
    /// Orphans: list metarecords whose file is gone, or clear them (default: list)
    ///
    /// An orphan is a tracked metarecord whose `mfr_path` still resolves to a
    /// path, but whose file no longer exists on disk (deleted while unwatched,
    /// or left stale by reconcile). Detection needs a disk scan, so this is a
    /// distinct command rather than a query. `clear` orphans them properly
    /// (freezing `mfr_path_old`, setting `mfr_path` to Nothing).
    Orphan {
        #[command(subcommand)]
        command: Option<OrphanCommand>,
    },
    /// Duplicates: list the groups of byte-identical files, or scan for them
    ///
    /// The scan writes its conclusion — one `duplicate_group` metarecord per
    /// set, referenced by its members through `mfr_duplicate_group` — so the
    /// listing is an ordinary query and "what else is identical to this file"
    /// is `same(mfr_duplicate_group, <uuid>)`. `keep` and `trash` send copies to
    /// the trash by a query, never a group's last one.
    Duplicate {
        #[command(subcommand)]
        command: Option<DuplicateCommand>,
    },
    /// Compute the content hashes of the files a query selects
    ///
    /// The partial and full hash of each file, with the `stat` stamp they were
    /// taken under; a stored hash whose stamp still matches is reused. Files
    /// marked `mf_hash` keep theirs fresh on their own; this computes them for
    /// any set, now.
    Hash {
        /// DSL query selecting the metarecords whose files to hash
        query: String,
        /// Treat the query as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified")]
        simplified: bool,
        /// Ignore every stored hash and recompute
        #[arg(long = "rehash")]
        rehash: bool,
        /// Print the raw JSON summary
        #[arg(long = "json")]
        json: bool,
        /// Print the task id and return instead of waiting
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// Milliseconds between task polls
        #[arg(long = "poll-interval", value_name = "MS")]
        poll_interval: Option<u64>,
    },
    /// Mount points: list the repository's removable volumes, or forget one
    ///
    /// A directory that is a mount point is marked with `mfr_mount` by the
    /// daemon. While nothing is mounted there its subtree is *frozen* — not
    /// walked, not orphaned, not watched — so the metadata of an unplugged
    /// drive survives untouched. `forget` un-declares a directory that is not
    /// a mount point any more.
    Mount {
        #[command(subcommand)]
        command: Option<MountCommand>,
    },
    /// Watcher ingestion: show, pause or resume the recording of filesystem
    /// events, and check whether a path is watched
    ///
    /// A flush can be long — a directory of a hundred thousand files arrives as
    /// one batch — and while it runs the repository answers nothing else.
    /// `pause` stops the flush in progress and keeps the executor from starting
    /// another; the events stay buffered, and `resume` applies them. `check`
    /// answers a different question: would a change at this file be recorded?
    Watch {
        #[command(subcommand)]
        command: Option<WatchCommand>,
    },
    /// Metarecord operations: `mf metarecord [selector] <verb>`
    ///
    /// The selector picks the target metarecord(s) and precedes the verb:
    /// `-q "<DSL query>"` (add `-s` for the simplified language), `-i <uuid>`
    /// for a single metarecord, or none to mean all. Examples:
    ///   mf metarecord get                         # every uuid
    ///   mf metarecord -i <uuid> get               # one metarecord, full JSON
    ///   mf metarecord -q 'rating > 3' get         # matching uuids
    ///   mf metarecord -q 'mfr_path ->* "/docs"' field set reviewed:bool=true
    #[command(verbatim_doc_comment)]
    Metarecord {
        /// DSL query selector (use -s to write it in the simplified language)
        #[arg(short = 'q', long = "query")]
        query: Option<String>,
        /// Single-metarecord selector by UUID
        #[arg(short = 'i', long = "id", conflicts_with = "query")]
        id: Option<String>,
        /// Exact-match selector: name[:type]=value (repeatable, AND-ed; safe —
        /// no DSL interpolation). Mutually exclusive with -q/-i.
        #[arg(long = "eq", conflicts_with_all = ["query", "id"])]
        eq: Vec<String>,
        /// Treat -q as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified", requires = "query")]
        simplified: bool,
        #[command(subcommand)]
        verb: Option<MetarecordVerb>,
    },
    /// Move the records a query selects, and their files, to another
    /// repository loaded in the same daemon
    ///
    /// Each record keeps its uuid and its fields; references are translated to
    /// the target's records by their paths. Everything is checked before
    /// anything is touched, then each item moves whole: its records are on one
    /// side or the other, never both. Undo a move by moving back.
    Move {
        /// The target repository, by name or uuid
        #[arg(long = "to", value_name = "REPO")]
        to: String,
        /// Land every matched item in this directory of the target, under its
        /// own name (default: keep the paths relative to the root)
        #[arg(long = "path", value_name = "DIR")]
        path: Option<String>,
        /// Move even when a record staying behind references a moved one
        #[arg(long)]
        force: bool,
        /// Delete the moved records' sync links with other repositories
        #[arg(long)]
        unlink: bool,
        /// Treat the query as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified")]
        simplified: bool,
        /// DSL query selecting what moves
        query: String,
    },
    /// Field operations: list the repo's field names
    Field {
        #[command(subcommand)]
        command: Option<FieldCommand>,
    },
    /// Convert a field's value type repository-wide, to any value type
    Retype {
        /// Field name
        name: String,
        /// Target type: string, int, float, bool, datetime, ref, tree_ref, externalref or refbase
        to: String,
    },
    /// Reconcile the database with the filesystem
    Reconcile {
        /// Single-metarecord reconcile, scoped to this metarecord's subtree
        #[arg(long)]
        metarecord: Option<String>,
        /// Enable the similarity phase with this minimum score, range [0, 1]
        #[arg(long)]
        threshold: Option<f64>,
        /// Do not compute mfr_mime for files that lack it
        #[arg(long = "no-mime")]
        no_mime: bool,
        /// Do not extract embedded mfr_meta_* fields for files not yet analysed
        #[arg(long = "no-metadata")]
        no_metadata: bool,
        /// Do not refresh mfr_* stat fields of in-place (unmoved) files
        #[arg(long = "no-refresh")]
        no_refresh: bool,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
        /// Start the (full) reconcile and print its task id without waiting
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// Poll interval in ms while waiting (default: reconcile-poll-interval-ms from config, else 200)
        #[arg(long = "poll-interval")]
        poll_interval: Option<u64>,
    },
    /// Print the UUID of the metarecord standing for each path (the inverse
    /// of `mf path`); exit 1 if one has none
    Uuid {
        /// Filesystem paths (an existing path is canonicalised and made
        /// repo-root-relative; a leading-slash path gone from disk is taken as
        /// repo-root-relative — an orphan's stale path)
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Print the filesystem path of a metarecord (walks the mfr_path chain)
    Path {
        uuid: String,
        /// Print the path relative to the repository root
        #[arg(long)]
        relative: bool,
    },
    /// Number a folder's direct children for sorting: assigns
    /// `order_file` / `order_dir` (files and dirs are numbered
    /// independently; an existing position is never overwritten), then marks the
    /// folder itself `order_numbered = true`. Orders by an ordering metadata,
    /// then a shared name pattern, then creation date.
    Order {
        /// The folder whose direct children to number
        path: PathBuf,
        /// Metadata field giving an explicit order
        #[arg(long, default_value = "mfr_meta_track")]
        meta: String,
        /// Largest gap between shared-pattern name numbers still treated as an
        /// order (a larger gap ⇒ the number is an id/hash, ignored)
        #[arg(long = "max-gap", default_value_t = metafolder_cli::order::DEFAULT_MAX_GAP)]
        max_gap: i64,
        /// Print the planned positions without writing them
        #[arg(long)]
        dry_run: bool,
    },
    /// Hierarchical tags: add/deny/mixed/remove a tag on the selected
    /// metarecord(s), or list the vocabulary. Encapsulates the subsumption and
    /// partition rules (drop ancestors on add, and the siblings under a
    /// partition; descendants on deny; whatever the new answer contradicts). The field-name convention is configurable via the `[tag]` config table.
    Tag {
        /// DSL query selector (use -s for the simplified language)
        #[arg(short = 'q', long = "query")]
        query: Option<String>,
        /// Single-metarecord selector by UUID
        #[arg(short = 'i', long = "id", conflicts_with = "query")]
        id: Option<String>,
        /// Exact-match selector: name[:type]=value (repeatable, AND-ed)
        #[arg(long = "eq", conflicts_with_all = ["query", "id"])]
        eq: Vec<String>,
        /// Treat -q as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified", requires = "query")]
        simplified: bool,
        #[command(subcommand)]
        verb: TagVerb,
    },
    /// Named mf_ignore presets: apply/replace/remove them on a directory
    /// (default: list). The target directory is chosen with -d <path>
    /// (default: the repository root).
    Ignore {
        #[command(subcommand)]
        command: Option<IgnoreCommand>,
    },
    /// User schema commands
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Your scripts, in ~/.config/metafolder/scripts/, and the templates to
    /// start one from (default: list)
    Script {
        #[command(subcommand)]
        command: Option<ScriptCommand>,
    },
    /// Media files: re-encode a video (needs no daemon)
    Media {
        #[command(subcommand)]
        command: MediaCommand,
    },
    /// Drive the GUI through its scripting HTTP API
    Gui {
        /// GUI base URL (default: gui-port from the GUI config.toml)
        #[arg(long, env = "METAFOLDER_GUI_URL")]
        gui_url: Option<String>,
        #[command(subcommand)]
        command: GuiCommand,
    },
    /// Cross-repo synchronisation. Repos are named positionally;
    /// their order does not matter (roles are canonical).
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
}

#[derive(Subcommand)]
enum MediaCommand {
    /// Re-encode a video by ffmpeg, confined like every decoder of your files:
    /// by the graphics card when it can, else by the processor. The sound and
    /// the subtitles are copied as they are. With `-i`/`-q`, the videos of the
    /// repository, each put beside its original with a copy of its fields
    Reencode {
        /// The video to re-encode; it is left as it is
        #[arg(required_unless_present_any = ["uuid", "query"], requires = "out")]
        file: Option<PathBuf>,
        /// The file to make; it must not exist. Its extension names the
        /// container (.mkv takes any sound)
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// Re-encode these videos of the repository, even when already re-encoded
        #[arg(short = 'i', long = "uuid", value_name = "UUID", conflicts_with_all = ["file", "out", "query"])]
        uuid: Vec<String>,
        /// Re-encode the videos this query selects, but those already
        /// re-encoded and the re-encodings
        #[arg(short = 'q', long, value_name = "QUERY", conflicts_with_all = ["file", "out"])]
        query: Option<String>,
        /// The codec of the new video
        #[arg(long, value_enum, default_value = "hevc")]
        codec: ReencodeCodec,
        /// The new height in pixels, the width following (default: kept)
        #[arg(long)]
        height: Option<u32>,
        /// Never try the graphics card
        #[arg(long)]
        processor: bool,
        /// Print `progress <seconds done>/<seconds in all>` lines on stdout
        #[arg(long)]
        progress: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ReencodeCodec {
    Hevc,
    H264,
    Vp9,
}

#[derive(Subcommand)]
enum ScriptCommand {
    /// Print the scripts directory, the scripts the GUI offers, and the templates
    List,
    /// Copy a template into the scripts directory, to adapt it (asks which one
    /// when none is named, on a terminal)
    New {
        /// The template, with or without `.sh` (`mf script` lists them)
        template: Option<String>,
        /// The new script's name (default: the template's)
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum RepoCommand {
    /// List the loaded repositories (pretty-printed JSON), and those whose root
    /// went away, marked `"lost": true`
    List {
        /// Also list daemon-internal system repos (e.g. sync plan repos)
        #[arg(long)]
        all: bool,
    },
    /// Initialise a new repository and print its UUID
    ///
    /// Installs its configuration (.metafolder/config/) from the repository
    /// defaults first (doc "Repository configuration"), then applies the
    /// `default` ignore preset to the new root (doc "Ignore presets");
    /// use --ignore to pick a different preset set, or
    /// --no-ignore to leave the root's mf_ignore empty.
    Init {
        root: PathBuf,
        /// External database location (instead of <root>/.metafolder)
        #[arg(long)]
        metafolder: Option<PathBuf>,
        /// Name of the repository (default: the root directory's name)
        #[arg(long)]
        name: Option<String>,
        /// Ignore presets to apply to the new root (comma/space separated;
        /// default: "default")
        #[arg(long = "ignore", value_name = "PRESETS", conflicts_with = "no_ignore")]
        ignore: Vec<String>,
        /// Leave the new root's mf_ignore set empty
        #[arg(long = "no-ignore")]
        no_ignore: bool,
    },
    /// Merge the repository defaults into one repository's configuration
    ///
    /// Applies ~/.config/metafolder/daemon/repo-default/ to the repository's
    /// .metafolder/config/, a git repository (doc "Repository
    /// configuration"): later defaults merge into the repository's own edits.
    /// The first run creates it, moving a schema.json or metadata-map.toml
    /// left directly in .metafolder/ into it. A conflict leaves config/
    /// untouched and lists the files (exit 1). Works on the files alone: no
    /// daemon is needed, and a loaded repository reads the merged files at its
    /// next load (`mf schema reload` for the schema alone).
    UpdateConfig {
        /// The repository's .metafolder directory, or the root holding it
        path: PathBuf,
    },
    /// Merge another repository's configuration into this one's
    ///
    /// Merges the 'main' branch of FROM's .metafolder/config/ into PATH's, as
    /// update-config does the defaults (doc "Repository configuration"): what
    /// FROM changed joins PATH's own edits — to bring two schemas in line
    /// before a sync. FROM is only read, and must have its edits committed. A
    /// conflict leaves PATH's config/ untouched, keeps what was fetched on its
    /// branch 'pulled' and lists the files (exit 1). Works on the files alone:
    /// a loaded repository reads the result at `mf schema reload` (the schema)
    /// or its next load.
    PullConfig {
        /// The repository to merge into: its .metafolder directory, or its root
        path: PathBuf,
        /// The repository to merge from: its .metafolder directory, or its root
        from: PathBuf,
    },
    /// Load an existing repository, wait for its warmup and print its UUID
    ///
    /// By its root, its --metafolder, or — with no path — by the name given
    /// with -n, among the repositories the daemon's configuration knows
    /// (`[[known]]`, `[[load]]`; `mf repo known` lists them).
    Load {
        root: Option<PathBuf>,
        /// Load from an external .metafolder directory
        #[arg(long)]
        metafolder: Option<PathBuf>,
        /// Print the UUID immediately, without waiting for the warmup
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// Copy the store into memory and read it there, so that no read
        /// waits on the disk (every write still goes to the disk first)
        #[arg(long = "in-memory")]
        in_memory: bool,
    },
    /// List the repositories the daemon's configuration knows by name, loaded
    /// or not (pretty-printed JSON)
    Known,
    /// Unload the selected repository (stops its watcher, releases its DB lock)
    Unload,
    /// Hold the selected repository in memory, or let go of it
    ///
    /// Without unloading it, as the GUI's `repos:toggle-memory`: a repository
    /// read on disk is copied into memory, one held in memory is read on disk
    /// again. Prints "held in memory" or "read on disk". Refused when the
    /// store does not fit in the room left.
    ToggleMemory,
    /// Print the selected repository's root (an absolute path)
    Root,
    /// Rename the selected repository and print its UUID
    Rename {
        /// The new name, unique among the loaded repositories
        name: String,
    },
    /// Check that the selected repository's indexes agree with its data
    ///
    /// Prints "ok", or one problem per line and exits 1. An index problem is
    /// repaired by `mf repo reindex`; a metarecord holding several positions
    /// in one forest, by setting that field to one value. Changes nothing.
    Check,
    /// Rebuild the selected repository's indexes from its data
    ///
    /// The repair for the index problems `mf repo check` reports; nothing can
    /// be lost by it. The repository waits for it to finish.
    Reindex,
    /// Fold now what writes to many records left pending
    ///
    /// The daemon folds it by itself after thirty seconds without activity;
    /// this does it at once, one list at a time, and prints how many lists it
    /// folded (0 when nothing was pending). `mf repo wear` says what is pending.
    Fold,
    /// Rewrite the selected repository's store without its free pages
    ///
    /// A large import or deletion leaves freed pages in the store's file,
    /// which LMDB reuses but never gives back. This rewrites the file without
    /// them (a copy, checked, then swapped in) and prints its size before and
    /// after. The repository waits for it to finish; refused while it is
    /// held in memory.
    Compact,
    /// Say how worn the selected repository's store is
    ///
    /// What writes to many records left pending a fold, and the ids no
    /// metarecord holds (a reindex gathers them again). Changes nothing, and
    /// is not the user's activity: it does not hold the idle fold back.
    Wear {
        /// Print the daemon's answer as JSON
        #[arg(long)]
        json: bool,
    },
    /// Measure the mass-write thresholds of the selected repository's disk
    ///
    /// On a throwaway store beside the repository's, removed afterwards, each
    /// kind of write (add, remove, set, delete) to N records is timed one
    /// record at a time and in bulk, cold, for N = 4, 8, 16, 32… then bisected
    /// back under 400 ms: a kind's threshold is the most records written one
    /// at a time before going in bulk is past 250 ms one at a time and three
    /// times quicker (doc
    /// "Calibrating the mass-write thresholds"). Takes minutes on a hard disk;
    /// the repository stays usable meanwhile.
    CalibrateThreshold {
        /// Records of the throwaway store (200 at least)
        #[arg(long, default_value_t = 100_000)]
        records: u64,
        /// Write the thresholds found into the repository's config.json, in
        /// force at once
        #[arg(long)]
        write: bool,
        /// Print the daemon's answer as JSON
        #[arg(long)]
        json: bool,
        /// Poll interval in ms while waiting
        #[arg(long = "poll-interval", value_name = "MS")]
        poll_interval: Option<u64>,
    },
    /// Take a backup of the selected repository and print where it went
    ///
    /// A consistent copy of its store (taken while the daemon runs) with its
    /// config.json and its configuration's schema and metadata map, verified before it is kept. By default
    /// under .metafolder/internal/backups/; `mf repo restore` puts it back.
    Backup {
        /// A new directory to write the backup to (on another disk, say)
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Put a backup of a repository back (the most recent one by default)
    ///
    /// The backup is checked first; the current store is set aside under
    /// .metafolder/internal/pre-restore-*. Everything written since the
    /// backup is lost: run `mf reconcile` afterwards to catch up with the
    /// files. The repository is the selected one, or — when its store no
    /// longer loads — one named by --path/--metafolder; either way it is
    /// loaded afterwards.
    Restore {
        /// The backup directory (default: the most recent one under
        /// .metafolder/internal/backups/)
        #[arg(long)]
        from: Option<PathBuf>,
        /// The repository's root, instead of a selected repository
        #[arg(long, conflicts_with = "metafolder")]
        path: Option<PathBuf>,
        /// The repository's external .metafolder directory, instead of a
        /// selected repository
        #[arg(long)]
        metafolder: Option<PathBuf>,
    },
    /// Borrow a repository of another machine, through a mount of its files
    ///
    /// Its .metafolder is copied to --to, a new local directory, and the copy
    /// loaded: sync it with your repositories as with any other. The remote is
    /// marked borrowed meanwhile, and its own daemon refuses to load it; one
    /// that has it loaded refuses the borrow. `mf repo give-back` sends the
    /// copy home. Prints the repository's uuid.
    Borrow {
        /// The remote repository's root, as mounted here (sshfs, NFS…)
        root: PathBuf,
        /// A new local directory to hold the copy's .metafolder
        #[arg(long)]
        to: PathBuf,
        /// The remote's .metafolder, when it is not inside its root
        #[arg(long)]
        metafolder: Option<PathBuf>,
        /// The copy's name here (default: the remote's), for a name already
        /// loaded
        #[arg(long)]
        name: Option<String>,
        /// Borrow past a holder file a crash of the remote daemon left
        #[arg(long)]
        force: bool,
    },
    /// Send the selected borrowed copy home, and delete it
    ///
    /// Its store is checked, then copied back over the remote's (the remote
    /// keeps its config.json, configuration and backups), and the mark is
    /// lifted. Refused when the remote is no longer marked as lent to this
    /// copy. Prints the remote's .metafolder.
    GiveBack,
}

/// Shared arguments for the `add`/`remove`/`set` ignore verbs.
#[derive(clap::Args)]
struct IgnoreArgs {
    /// Preset names (comma- or space-separated), e.g. `rust-build,node`.
    /// May be empty for `set` (which then clears the target's mf_ignore).
    #[arg(value_name = "PRESETS")]
    presets: Vec<String>,
    /// Target directory (default: the repository root)
    #[arg(short = 'd', long = "dir", value_name = "PATH")]
    dir: Option<PathBuf>,
}

#[derive(Subcommand)]
enum IgnoreCommand {
    /// Append the presets' patterns to the target's mf_ignore set
    Add(IgnoreArgs),
    /// Remove the presets' patterns from the target's mf_ignore set
    Remove(IgnoreArgs),
    /// Replace the target's whole mf_ignore set with the presets' patterns
    /// (with no preset, clears the set)
    Set(IgnoreArgs),
    /// List the available presets (with -d, also the target's active patterns)
    List {
        /// Target directory whose active patterns to also print
        #[arg(short = 'd', long = "dir", value_name = "PATH")]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// List background tasks
    List {
        /// List tasks across all loaded repositories (no repo selector needed)
        #[arg(long)]
        all: bool,
        /// Print the raw JSON array
        #[arg(long)]
        json: bool,
    },
    /// Show a single background task by id (or stop it with --stop)
    Show {
        id: String,
        /// Request cancellation of the task instead of showing it (doc "Cancelling a task").
        #[arg(long, alias = "cancel")]
        stop: bool,
        /// Print the raw JSON object
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ContextCommand {
    /// Create a log context inside the current one and print it, to export as METAFOLDER_LOG_CONTEXT
    New { name: String, description: Option<String> },
    /// Print the context the current one is in, as `new` prints it; 0 at the root
    Parent,
    /// Show a log context (default: the current one) and the contexts it is nested in
    Show { context: Option<String> },
}

#[derive(Subcommand)]
enum LogCommand {
    /// Display the history, by log context
    List {
        /// Expand each log context to show its individual operations
        #[arg(long)]
        ops: bool,
        /// Only operations that affected this metarecord
        #[arg(long)]
        metarecord: Option<String>,
        /// Show at most N log contexts (or operations with --ops); default 20
        #[arg(long = "limit")]
        limit: Option<usize>,
        /// Only operations written at or after T (ISO-8601, or @<unix-ms>)
        #[arg(long)]
        since: Option<String>,
        /// Only operations written at or before T (ISO-8601, or @<unix-ms>)
        #[arg(long)]
        until: Option<String>,
        /// Remove the default limit of 20
        #[arg(long)]
        all: bool,
    },
    /// List the log contexts with their counts and what undid them, newest first, reading no operation
    Contexts {
        /// Only the log contexts nested in this one (default: the units of work)
        #[arg(long = "in")]
        parent: Option<i64>,
        /// Show at most N log contexts; default 20
        #[arg(long = "limit")]
        limit: Option<usize>,
        /// Remove the default limit of 20
        #[arg(long)]
        all: bool,
    },
    /// Print the id of the newest operation
    Head,
    /// Show full details of one log context (a log context id, or HEAD for the newest operation's)
    Show {
        target: String,
        /// Print the raw JSON response body
        #[arg(long)]
        raw: bool,
    },
    /// Undo a log context of your newest change still standing (none named: list them)
    Undo {
        /// [plan] [LOG_CONTEXT]: "plan" previews; without a log context, the candidates are listed
        #[arg(num_args = 0..=2)]
        args: Vec<String>,
        /// Leave out the operations needing a filesystem action
        #[arg(long = "metadata-only")]
        metadata_only: bool,
        /// Policy when the file is present: apply|skip|abort|ask (default apply)
        #[arg(long = "on-move-available")]
        on_move_available: Option<String>,
        /// Policy when the file is missing: apply|skip|abort|ask (default ask)
        #[arg(long = "on-move-unavailable")]
        on_move_unavailable: Option<String>,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Suppress informational output
        #[arg(long)]
        silent: bool,
    },
    /// Take back the undos of a log context of the newest undo still standing (none named: list them)
    Redo {
        /// [plan] [LOG_CONTEXT]: "plan" previews; without a log context, the candidates are listed
        #[arg(num_args = 0..=2)]
        args: Vec<String>,
        /// Leave out the operations needing a filesystem action
        #[arg(long = "metadata-only")]
        metadata_only: bool,
        /// Policy when the file is present: apply|skip|abort|ask (default apply)
        #[arg(long = "on-move-available")]
        on_move_available: Option<String>,
        /// Policy when the file is missing: apply|skip|abort|ask (default ask)
        #[arg(long = "on-move-unavailable")]
        on_move_unavailable: Option<String>,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Suppress informational output
        #[arg(long)]
        silent: bool,
    },
    /// Undo a log context — what was written inside it — or an operation, by writing its inverse
    Revert {
        /// "plan" to preview, optionally a log context id; or a log context id.
        #[arg(num_args = 0..=2)]
        args: Vec<String>,
        /// Revert this operation only (repeatable)
        #[arg(long = "op")]
        op: Vec<i64>,
        /// Leave out the operations needing a filesystem action
        #[arg(long = "metadata-only")]
        metadata_only: bool,
        /// Policy when the file is present: apply|skip|abort|ask (default apply)
        #[arg(long = "on-move-available")]
        on_move_available: Option<String>,
        /// Policy when the file is missing: apply|skip|abort|ask (default ask)
        #[arg(long = "on-move-unavailable")]
        on_move_unavailable: Option<String>,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Suppress informational output
        #[arg(long)]
        silent: bool,
    },
    /// Go back to a time: revert your changes since then (not the watcher's)
    Rollback {
        /// [plan] TIME: a duration ago (30m, 2h, 1d), ISO-8601 in UTC, or @<unix-ms>
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
        /// Leave out the operations needing a filesystem action
        #[arg(long = "metadata-only")]
        metadata_only: bool,
        /// Policy when the file is present: apply|skip|abort|ask (default apply)
        #[arg(long = "on-move-available")]
        on_move_available: Option<String>,
        /// Policy when the file is missing: apply|skip|abort|ask (default ask)
        #[arg(long = "on-move-unavailable")]
        on_move_unavailable: Option<String>,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Suppress informational output
        #[arg(long)]
        silent: bool,
    },
    /// Permanently remove operations from the history (irreversible)
    Prune {
        #[command(subcommand)]
        command: PruneCommand,
    },
}

#[derive(Subcommand)]
enum TagVerb {
    /// The record(s) have the tag (drops more general ancestor tags, and the
    /// negatives and mixed marks on the tag or its ancestors)
    Add { path: String },
    /// The record(s) do NOT have the tag (drops more specific descendant
    /// negatives, and the positives and mixed marks on the tag or its descendants)
    Deny { path: String },
    /// Mark the folder(s) mixed w.r.t. the tag (drops the positives on the tag
    /// or its descendants, and the negatives on the tag or its ancestors)
    Mixed { path: String },
    /// Drop the tag from the record(s) (undo of add)
    Remove { path: String },
    /// List the tag vocabulary as TSV: path<TAB>uuid<TAB>always<TAB>partition<TAB>sparse
    List,
}

#[derive(Subcommand)]
enum MetarecordVerb {
    /// Read: -i <uuid> → full JSON; -q/none → UUIDs (--select for fields)
    Get {
        /// Print full metadata restricted to these fields, or '*' for all
        #[arg(long)]
        select: Option<String>,
        /// Sort key field[:asc|desc]; repeatable (query selectors only)
        #[arg(long = "sort")]
        sort: Vec<String>,
        /// Stop after N metarecords; when more match, print `next-cursor
        /// <token>` on stderr
        #[arg(long)]
        limit: Option<usize>,
        /// Resume after a previous read's `next-cursor` token, to read a scope
        /// by batches with --limit. Valid only for the same query and --sort.
        /// Query selectors only (-q, or none)
        #[arg(long)]
        cursor: Option<String>,
        /// Print how many metarecords the selector matches, instead of them.
        /// One round-trip, exact, and O(1) on the index — the count a walk
        /// needs per question. Query selectors only (-q, or none).
        #[arg(long, conflicts_with_all = ["select", "values", "sort", "limit", "cursor", "tsv", "resolve_tree"])]
        count: bool,
        /// Print the selected field's raw values, one per line
        #[arg(long, requires = "select")]
        values: bool,
        /// Print one tab-separated row per metarecord (first value of each
        /// --select field). Requires --select with a field list — except with
        /// --resolve-tree, where it prints `uuid<TAB>path` instead of bare
        /// paths. The requirement is checked in the command (clap cannot make
        /// it conditional), so it is still a usage error.
        #[arg(long, conflicts_with = "values")]
        tsv: bool,
        /// Resolve this tree_ref field of each selected metarecord to its
        /// root-relative path(s), one per line (the bulk form of `mf path`).
        /// Needs a selector (-q or -i).
        #[arg(long = "resolve-tree", conflicts_with_all = ["select", "values", "sort", "cursor"])]
        resolve_tree: Option<String>,
    },
    /// Create a metarecord with the given fields and print its UUID (no selector)
    Add {
        /// Field spec name:type[=value]; repeatable
        #[arg(required_unless_present = "path")]
        specs: Vec<String>,
        /// Required to write mfr_* fields
        #[arg(long, short = 'f')]
        force: bool,
        /// The metarecord of this existing file or directory: its mfr_* fields
        /// are read from disk, and it gets mf_watch = false (recorded, not
        /// followed) unless a spec sets mf_watch. Refused if the path already
        /// has one (`mf uuid` finds it)
        #[arg(long, value_name = "PATH")]
        path: Option<PathBuf>,
        /// With --path: also create the metarecords of the parent directories
        /// that have none (refused otherwise, listing them)
        #[arg(long, requires = "path")]
        parents: bool,
    },
    /// Replace the ENTIRE field set of the selected metarecord (needs -i, force)
    Set {
        /// Field spec name:type[=value]; repeatable
        #[arg(required = true)]
        specs: Vec<String>,
        /// Mandatory: confirms the full-record overwrite
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Put a file in place with a copy of the selected metarecord's fields
    /// (needs -i): every field but the mfr_* ones, which the new file gets
    /// from itself. Prints the new metarecord's UUID
    Copy {
        /// The file to put in place, made outside the repository; it is moved
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
        /// Where it lands in the repository; its directory must have a
        /// metarecord, and nothing may be there yet
        #[arg(long, value_name = "PATH")]
        to: PathBuf,
    },
    /// Delete the selected metarecords (metadata and all fields)
    Delete {
        /// Skip the confirmation prompt for query selectors
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Field operations scoped to the selected metarecord(s)
    Field {
        #[command(subcommand)]
        verb: FieldVerb,
    },
}

#[derive(Subcommand)]
enum FieldVerb {
    /// Print the field's value(s)
    Get {
        name: String,
        /// Treat each value as a Ref and print the referenced records' <field>
        /// instead (one round-trip). Requires -i.
        #[arg(long)]
        resolve: Option<String>,
    },
    /// Replace all rows of the field with the given value(s)
    Set {
        /// Field spec name:type[=value]; repeatable (multi-map set)
        #[arg(required = true)]
        specs: Vec<String>,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Append one row (inverse of delete)
    Add {
        /// Field spec name:type[=value]
        spec: String,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Remove the row(s) equal to the spec (inverse of add)
    Remove {
        /// Field spec name:type[=value]
        spec: String,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Remove the field entirely (every row → unknown)
    Unset {
        name: String,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Replace one value of the field by another, the other values staying
    Replace {
        /// Field spec name:type[=value] — the value to replace
        spec: String,
        /// The new value alone, read as the type of the value replaced
        #[arg(required_unless_present = "nothing", conflicts_with = "nothing")]
        value: Option<String>,
        /// The new value is an absence (name:nothing)
        #[arg(long)]
        nothing: bool,
        /// The type of the new value, when the one replaced is `nothing`
        #[arg(long = "type")]
        value_type: Option<String>,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Rename the field: every value moves
    Rename {
        name: String,
        to: String,
        #[arg(long, short = 'f')]
        force: bool,
    },
}

#[derive(Subcommand)]
enum FieldCommand {
    /// List the distinct field names of the repository (with their value type)
    List {
        /// Restrict to one value type (e.g. tree_ref, ref, string, int)
        #[arg(long = "type")]
        type_filter: Option<String>,
    },
}

#[derive(clap::Args)]
struct SlowListArgs {
    /// How many entries to show (newest first)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Only entries from the last duration (e.g. 30m, 12h, 7d)
    #[arg(short = 'd', long = "since")]
    since: Option<String>,
    /// Only entries whose operation contains this substring
    #[arg(long = "op")]
    op: Option<String>,
    /// Only entries that took at least this long (e.g. 30s, 2m, 1h)
    #[arg(long = "min")]
    min: Option<String>,
    /// Print the raw entries, one JSON object per line
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum SlowCommand {
    /// List the slow operations, newest first — the default
    List(SlowListArgs),
    /// Run a query again and show where its time goes, now: the newest logged
    /// query, the one with that id, or one typed with -q. Not itself logged
    Replay {
        /// The logged query to replay, by the id `mf slow` shows (or a prefix
        /// of it); default the newest one
        #[arg(conflicts_with = "query")]
        id: Option<String>,
        /// A query to profile instead of a logged one (DSL)
        #[arg(short = 'q', long = "query")]
        query: Option<String>,
        /// -q is simplified-language text
        #[arg(short = 's', long, requires = "query")]
        simplified: bool,
        /// Print the entry as one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Show one entry whole, by the id `mf slow` shows (or a prefix of it):
    /// its query laid out in full, nothing cut
    Show {
        id: String,
        /// Print the entry as one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Empty the log (the clean slate a reproduction starts from)
    Clear {
        /// Do not ask for confirmation
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum TrashCommand {
    /// List the trashed files (id, size, age, reason, original path)
    List,
    /// Restore a trashed file to its original path
    Restore {
        /// The trash entry id (from `mf trash list`)
        id: String,
    },
    /// Permanently delete trashed files (by size, age, or all)
    Prune {
        /// Delete oldest-first until the total is under this size (e.g. 100mb, 1g)
        #[arg(short = 's', long = "size")]
        size: Option<String>,
        /// Delete entries older than this duration (e.g. 1y, 30d, 12h)
        #[arg(short = 'd', long = "older-than")]
        older_than: Option<String>,
        /// Empty the trash
        #[arg(long)]
        all: bool,
        /// Show what would be removed without deleting anything
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum DuplicateCommand {
    /// List the duplicate groups, worst reclaimable space first — the default
    List {
        /// Also print each group's members, `+` marking a hard link
        #[arg(short = 'v', long = "verbose")]
        verbose: bool,
        /// Sort key, `field[:asc|desc]` (default: mfr_duplicate_reclaimable:desc)
        #[arg(long = "sort")]
        sort: Option<String>,
        /// Show at most this many groups
        #[arg(long = "limit")]
        limit: Option<usize>,
    },
    /// Scan for byte-identical files and record the groups
    Scan {
        /// Skip files smaller than this human size (default 1: excludes empty files)
        #[arg(long = "min-size")]
        min_size: Option<String>,
        /// Ignore every stored hash and recompute
        #[arg(long = "rehash")]
        rehash: bool,
        /// Restrict the scan to this metarecord's subtree
        #[arg(long = "metarecord", value_name = "UUID")]
        metarecord: Option<String>,
        /// Print the raw JSON summary
        #[arg(long = "json")]
        json: bool,
        /// Print the task id and return instead of waiting
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// Milliseconds between task polls
        #[arg(long = "poll-interval", value_name = "MS")]
        poll_interval: Option<u64>,
    },
    /// Keep the copies a query matches: trash their twins outside it
    ///
    /// In every group with a copy matching the query, the copies that do not
    /// match go to the trash; a group with no matching copy is left alone, so
    /// no group loses its last copy. Lists the copies and asks first.
    Keep {
        /// DSL query selecting the copies to keep (e.g. `mfr_path ->* "/photos"`)
        query: String,
        /// Treat the query as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified")]
        simplified: bool,
        /// List the copies that would be trashed, and stop
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Trash the copies a query matches, where a twin exists outside it
    ///
    /// In every group with a copy outside the query, the copies matching it go
    /// to the trash; a group wholly inside the query is left alone, so no group
    /// loses its last copy. Lists the copies and asks first.
    Trash {
        /// DSL query selecting the copies to trash (e.g. `mfr_path ->* "/old"`)
        query: String,
        /// Treat the query as simplified-language text and expand it first
        #[arg(short = 's', long = "simplified")]
        simplified: bool,
        /// List the copies that would be trashed, and stop
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Delete every duplicate group and every link to one (the hashes are kept)
    Clear {
        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum OrphanCommand {
    /// List orphaned metarecords (uuid, stale path) — the default
    List,
    /// Mark every orphaned metarecord with `orphan = true` (and unmark the rest)
    Detect,
    /// Orphan the scanned records: freeze mfr_path_old, set mfr_path = Nothing
    Clear {
        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Re-home orphans onto files that carry their content (hashes candidates)
    Relink {
        /// Print raw JSON instead of the summary
        #[arg(long)]
        json: bool,
        /// Print the task id and return instead of waiting
        #[arg(long = "no-wait")]
        no_wait: bool,
        /// Milliseconds between task polls
        #[arg(long = "poll-interval", value_name = "MS")]
        poll_interval: Option<u64>,
    },
}

#[derive(Subcommand)]
enum MountCommand {
    /// List the declared mount points and their state — the default
    List {
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Un-declare a mount point (force-unsets `mfr_mount` on that metarecord)
    Forget {
        /// The mount point's metarecord uuid
        uuid: String,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ExceededCommand {
    /// List the subtrees left unwatched for want of budget — the default
    List,
    /// Stop watching a subtree, returning its watches to the budget
    Set {
        /// Repo-root-relative directory, leading slash
        path: String,
    },
    /// Watch a subtree again (fails if the budget has no room)
    Clear {
        /// Repo-root-relative directory, leading slash
        path: String,
    },
}

#[derive(Subcommand)]
enum WatchCommand {
    /// Show whether ingestion is running or paused — the default
    Status {
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Report whether the watcher records a change at each path
    Check {
        /// Absolute filesystem paths (an existing path is canonicalised and
        /// made repo-root-relative; a leading-slash path that is gone from
        /// disk is taken as repo-root-relative — an orphan's stale path)
        paths: Vec<String>,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Stop the flush in progress and pause ingestion (nothing is lost)
    Pause {
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Resume ingestion and apply what was buffered meanwhile
    Resume {
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Let the events of held paths be applied — what a sync run that died
    /// while replacing a file left held
    Release {
        /// The held paths (absolute filesystem paths, or repo-root-relative with
        /// a leading slash); every held path when none is given
        paths: Vec<String>,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// How many watcher events arrived under a directory since the load, how
    /// many operations they wrote, and under which of its children — walk down
    /// from / to find the noise
    Activity {
        /// Directory (absolute filesystem path, or repo-root-relative with a
        /// leading slash); the repository root when omitted
        path: Option<String>,
        /// How many children to list
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Rank the children by the operations written to the log for them,
        /// instead of by the events received
        #[arg(long, conflicts_with = "reset")]
        by_operations: bool,
        /// Forget every count and start again
        #[arg(long, conflicts_with = "path")]
        reset: bool,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Subtrees left unwatched for want of inotify watches (the budget)
    Exceeded {
        #[command(subcommand)]
        command: Option<ExceededCommand>,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum SyncCommand {
    /// Compute a sync plan (into a freshly recreated plan repo)
    Plan {
        repo_a: String,
        repo_b: String,
        /// Path to the TOML intents file (scope + policies)
        #[arg(long)]
        intents: PathBuf,
        /// Repo (of the pair) to host the plan + sync database (default: canonical A)
        #[arg(long)]
        host: Option<String>,
        /// Override every conflict rule: ask | skip | prefer:<repo>
        #[arg(long = "on-conflict")]
        on_conflict: Option<String>,
    },
    /// Execute the current plan (mutating the two repos), then prune succeeded ops
    Run {
        repo_a: String,
        repo_b: String,
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// Render the current plan with live red/green status (default: summary + reds)
    Show {
        repo_a: String,
        repo_b: String,
        /// Only the conflict operations
        #[arg(long)]
        conflicts: bool,
        /// Only the file operations (copy/move/chmod/delete)
        #[arg(long)]
        files: bool,
        /// Only the per-kind counts
        #[arg(long)]
        summary: bool,
    },
    /// Print the per-link change/conflict states of a repo pair
    Status {
        /// The two repositories (name or UUID; order does not matter)
        repo_a: String,
        repo_b: String,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Manually link a record of repo_a to a record of repo_b
    Link {
        repo_a: String,
        repo_b: String,
        /// Record UUID in repo_a
        uuid_a: String,
        /// Record UUID in repo_b
        uuid_b: String,
        /// Repo (of the pair) to host the sync database when created first
        #[arg(long)]
        host: Option<String>,
    },
    /// Remove a link (optionally deleting one endpoint record first)
    Unlink {
        repo_a: String,
        repo_b: String,
        /// The link UUID (from `mf sync status`)
        link: String,
        /// Also delete the endpoint record in `a` (repo_a) or `b` (repo_b)
        #[arg(long = "with-endpoint", value_parser = ["a", "b"])]
        with_endpoint: Option<String>,
    },
}

#[derive(Subcommand)]
enum GuiCommand {
    /// Print the GUI state (pretty-printed JSON)
    Status,
    /// Print the active repository of the focused workspace
    Repo,
    /// Print the query the metarecord list shows (finder included); an empty
    /// line = every metarecord; exit 1 when the list has not run
    Query {
        /// Workspace id (default: the focused workspace)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Print the checked metarecords' UUIDs, one per line (nothing checked =
    /// no output)
    Selected {
        /// Workspace id (default: the focused workspace)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Print a workspace's message log, oldest first
    Messages {
        /// Workspace id (default: the focused workspace)
        #[arg(long)]
        workspace: Option<String>,
        /// Only the newest N entries
        #[arg(long)]
        last: Option<usize>,
    },
    /// Print the last status-bar message posted, as `<kind>TAB<text>` (nothing
    /// when none was)
    StatusBar {
        /// Workspace id (default: the focused workspace)
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Workspace (tab) management
    Workspace {
        #[command(subcommand)]
        command: GuiWorkspaceCommand,
    },
    /// Print or assign the slot layout ('-' = hidden slot)
    Layout {
        /// Slot name (left or right)
        slot: Option<String>,
        /// Workspace id to assign, or '-' to hide the slot
        value: Option<String>,
    },
    /// Print or set the panel type shown in a slot
    View {
        /// Slot name (left or right)
        slot: String,
        /// Panel type to set (omit to print the current one)
        panel_type: Option<String>,
        /// File path (viewer panel type)
        #[arg(long)]
        path: Option<String>,
    },
    /// Post a message to a workspace's status bar
    Message {
        text: String,
        /// Target workspace id (default: the focused workspace)
        #[arg(long)]
        workspace: Option<String>,
        /// Auto-clear delay; persistent when omitted
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Report progress for the running script (updates its task-bar entry)
    Progress {
        /// Items processed so far (drives a determinate bar with --total)
        #[arg(long)]
        done: Option<u64>,
        /// Total items to process
        #[arg(long)]
        total: Option<u64>,
        /// Short label for the current step (e.g. the file being processed)
        #[arg(long)]
        phase: Option<String>,
        /// Run id (default: the METAFOLDER_GUI_TASK the GUI injected)
        #[arg(long)]
        task: Option<String>,
    },
    /// Say how the GUI would play a media file: `slow<TAB>why` when its
    /// decoder is too slow for it, `missing<TAB>decoder` per decoder it lacks,
    /// nothing when it plays
    MediaProbe {
        /// The file
        path: PathBuf,
    },
    /// Print the recorded bench measures (JSON), or clear the buffer
    Bench {
        /// Empty the bench buffer instead of printing it
        #[arg(long)]
        clear: bool,
    },
    /// Run a command invocation through the GUI (same as the command input)
    Command {
        /// The command invocation, e.g. `panel:open here viewer`
        #[arg(required = true, trailing_var_arg = true)]
        invocation: Vec<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Answer every confirmation the command asks while it runs (yes or
        /// no), and print the questions; without it they are the user's
        #[arg(long, value_parser = ["yes", "no"])]
        confirm: Option<String>,
    },
    /// Wait for one of the given keys and print it
    Input {
        /// Keys to bind for the duration of the wait (e.g. y n q). The GUI
        /// keeps `escape`, `tab` and `:` for the user and refuses a wait
        /// asking for one of them
        #[arg(required = true)]
        keys: Vec<String>,
        /// Question shown in the GUI's dedicated input bar while waiting
        /// (kept separate from status/error messages)
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Prompt the user in the command input and print the answer
    Prompt {
        text: String,
        /// Autocomplete value offered during the prompt; repeatable
        #[arg(long = "completion")]
        completions: Vec<String>,
        /// Read more completions from stdin (one per line, empty line ends)
        #[arg(long)]
        completions_stdin: bool,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
}

#[derive(Subcommand)]
enum GuiWorkspaceCommand {
    /// Create a workspace and print its id
    New {
        /// Active repository UUID (default: the daemon's first repo)
        #[arg(long)]
        repo: Option<String>,
        /// Panel type the left slot shows when the workspace is first put
        /// there (default: the workspace's default panel)
        #[arg(long)]
        left: Option<String>,
        /// Panel type the right slot shows when the workspace is first put
        /// there
        #[arg(long)]
        right: Option<String>,
    },
    /// Close a workspace
    Rm { id: String },
}

/// A prune target: a log context id, --id, or --timestamp.
#[derive(clap::Args)]
struct TargetOpts {
    /// A log context id: the log context is kept whole, its children included
    target: Option<i64>,
    /// Target operation by id
    #[arg(long)]
    id: Option<i64>,
    /// Most recent operation written at or before T (ISO-8601, or @<unix-ms>)
    #[arg(long)]
    timestamp: Option<String>,
}

impl TargetOpts {
    fn into_args(self) -> metafolder_cli::log::TargetArgs {
        metafolder_cli::log::TargetArgs {
            log_context: self.target,
            id: self.id,
            timestamp: self.timestamp,
        }
    }
    fn is_empty(&self) -> bool {
        self.target.is_none() && self.id.is_none() && self.timestamp.is_none()
    }
}

#[derive(Subcommand)]
enum PruneCommand {
    /// Delete every operation older than <target> (kept)
    Before {
        #[command(flatten)]
        target: TargetOpts,
        /// Skip the confirmation prompt
        #[arg(long)]
        force: bool,
        /// Suppress informational output
        #[arg(long)]
        silent: bool,
    },
}

#[derive(Subcommand)]
enum SchemaCommand {
    /// Check metarecords against the schema and list the violations
    Check {
        /// Restrict the check to metarecords matching this predicate
        predicate: Option<String>,
        /// Print the raw JSON response body
        #[arg(long)]
        json: bool,
    },
    /// Re-read the schema file
    Reload,
    /// Print the loaded schema (pretty-printed JSON)
    Show,
}

fn main() {
    let cli = Cli::parse();
    // Load the config first; a missing or malformed file aborts before any
    // daemon round-trip. Precedence: an explicit flag/env wins over config.
    let config = match metafolder_cli::config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    let port = cli.port.unwrap_or(config.settings.daemon_port);
    // The default [repo] applies as a whole and only when the user named
    // neither -n nor -u (nor their env vars); an explicit selector of either
    // kind fully overrides it (so the config never fills the *other* field and
    // trips the "-n and -u are mutually exclusive" check).
    let (repo_name, repo_uuid) = match (cli.repo_name, cli.repo_uuid) {
        (None, None) => (config.repo.name.clone(), config.repo.uuid.clone()),
        explicit => explicit,
    };
    let command = match command_context() {
        Ok(command) => command,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    let mut client = metafolder_cli::client::Client::new(&format!("http://127.0.0.1:{port}"))
        .in_command(command);
    if std::env::var(metafolder_core::context::ACTIVITY_ENV)
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
    {
        client = client.not_activity();
    }
    // Reading the wear is how one waits for the idle fold: it must not be the
    // activity that holds it back.
    if matches!(&cli.command, Command::Repo { command: Some(RepoCommand::Wear { .. }) }) {
        client = client.not_activity();
    }
    let ctx = Ctx::with_client(client, repo_name, repo_uuid, &config);
    let result = dispatch(&ctx, cli.command);
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("error: {}", error.message());
            std::process::exit(error.exit_code());
        }
    }
}

/// This command's log context (doc "Log contexts"): named after its command
/// line and described by its query, inside the context `METAFOLDER_LOG_CONTEXT`
/// passes on — created at its first write.
fn command_context() -> Result<metafolder_cli::client::Command, String> {
    use metafolder_core::context::{self, Context};
    let args: Vec<String> = std::env::args().skip(1).collect();
    let context = match std::env::var(context::LOG_CONTEXT_ENV) {
        Ok(value) if !value.trim().is_empty() && value.trim() != "0" => {
            Some(Context::parse(&value).ok_or_else(|| {
                format!(
                    "{}='{value}' is not a context (<repo uuid>:<log context id>, as `mf context new` \
                     prints it)",
                    context::LOG_CONTEXT_ENV
                )
            })?)
        }
        _ => None,
    };
    Ok(metafolder_cli::client::Command::new(
        metafolder_cli::log_context::command_line(&args),
        metafolder_cli::log_context::query_of(&args).map(|q| format!("query: {q}")),
        context,
    ))
}

type CmdResult = Result<i32, metafolder_cli::client::CliError>;

fn dispatch_script(command: ScriptCommand) -> CmdResult {
    use metafolder_cli::script;
    use std::io::IsTerminal;
    let dir = metafolder_core::config::scripts_dir().ok_or_else(|| {
        metafolder_cli::client::CliError::Op("no configuration directory ($HOME unset)".into())
    })?;
    let mut out = std::io::stdout().lock();
    match command {
        ScriptCommand::List => script::list(&dir, &mut out),
        ScriptCommand::New { template, name } => {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            let answer: Option<&mut dyn std::io::BufRead> =
                if stdin.is_terminal() { Some(&mut lock) } else { None };
            script::new(&dir, template.as_deref(), name.as_deref(), answer, &mut out)
        }
    }
}

fn dispatch(ctx: &Ctx, command: Command) -> CmdResult {
    match command {
        Command::Repo { command } => match command.unwrap_or(RepoCommand::List { all: false }) {
            RepoCommand::List { all } => commands::repos(ctx, all),
            RepoCommand::Init { root, metafolder, name, ignore, no_ignore } => commands::init(
                ctx,
                &root,
                metafolder.as_deref(),
                name.as_deref(),
                ignore,
                no_ignore,
            ),
            RepoCommand::UpdateConfig { path } => commands::update_repo_config(&path),
            RepoCommand::PullConfig { path, from } => commands::pull_repo_config(&path, &from),
            RepoCommand::Rename { name } => commands::rename_repo(ctx, &name),
            RepoCommand::Load { root, metafolder, no_wait, in_memory } => {
                commands::load(ctx, root.as_deref(), metafolder.as_deref(), no_wait, in_memory)
            }
            RepoCommand::Known => commands::known_repos(ctx),
            RepoCommand::Unload => commands::unload(ctx),
            RepoCommand::ToggleMemory => commands::toggle_repo_memory(ctx),
            RepoCommand::Root => commands::print_repo_root(ctx),
            RepoCommand::Check => commands::check_repo(ctx),
            RepoCommand::Reindex => commands::reindex_repo(ctx),
            RepoCommand::Fold => commands::fold_repo(ctx),
            RepoCommand::Compact => commands::compact_repo(ctx),
            RepoCommand::Wear { json } => commands::repo_wear(ctx, json),
            RepoCommand::Backup { to } => commands::backup_repo(ctx, to.as_deref()),
            RepoCommand::CalibrateThreshold { records, write, json, poll_interval } => {
                commands::calibrate_threshold(
                    ctx,
                    records,
                    write,
                    json,
                    poll_interval.unwrap_or(ctx.reconcile_poll_interval_ms),
                )
            }
            RepoCommand::Borrow { root, to, metafolder, name, force } => commands::borrow_repo(
                ctx,
                &root,
                &to,
                metafolder.as_deref(),
                name.as_deref(),
                force,
            ),
            RepoCommand::GiveBack => commands::give_back_repo(ctx),
            RepoCommand::Restore { from, path, metafolder } => {
                commands::restore_repo(ctx, from.as_deref(), path.as_deref(), metafolder.as_deref())
            }
        },
        Command::Task { command } => {
            match command.unwrap_or(TaskCommand::List { all: false, json: false }) {
                TaskCommand::List { all, json } => commands::tasks(ctx, all, json),
                TaskCommand::Show { id, stop, json } => commands::task(ctx, &id, stop, json),
            }
        }
        Command::Context { command } => match command {
            ContextCommand::New { name, description } => {
                metafolder_cli::log_context::begin(ctx, &name, description.as_deref())
            }
            ContextCommand::Parent => metafolder_cli::log_context::parent(ctx),
            ContextCommand::Show { context } => {
                metafolder_cli::log_context::show(ctx, context.as_deref())
            }
        },
        Command::Log { command } => dispatch_log(ctx, command),
        Command::Slow { list, command } => dispatch_slow(ctx, list, command),
        Command::Trash { file, force, command } => dispatch_trash(ctx, file, force, command),
        Command::Watch { command } => {
            match command.unwrap_or(WatchCommand::Status { json: false }) {
                WatchCommand::Status { json } => commands::watch_status(ctx, json),
                WatchCommand::Check { paths, json } => commands::watch_check(ctx, &paths, json),
                WatchCommand::Pause { json } => commands::watch_pause(ctx, json),
                WatchCommand::Resume { json } => commands::watch_resume(ctx, json),
                WatchCommand::Release { paths, json } => commands::watch_release(ctx, &paths, json),
                WatchCommand::Activity { path, limit, by_operations, reset, json } => {
                    commands::watch_activity(
                        ctx,
                        path.as_deref(),
                        limit,
                        by_operations,
                        reset,
                        json,
                    )
                }
                WatchCommand::Exceeded { command, json } => {
                    match command.unwrap_or(ExceededCommand::List) {
                        ExceededCommand::List => commands::watch_exceeded_list(ctx, json),
                        ExceededCommand::Set { path } => {
                            commands::watch_exceeded_set(ctx, &path, true, json)
                        }
                        ExceededCommand::Clear { path } => {
                            commands::watch_exceeded_set(ctx, &path, false, json)
                        }
                    }
                }
            }
        }
        Command::Mount { command } => match command.unwrap_or(MountCommand::List { json: false }) {
            MountCommand::List { json } => commands::mount_list(ctx, json),
            MountCommand::Forget { uuid, yes } => commands::mount_forget(ctx, &uuid, yes),
        },
        Command::Duplicate { command } => dispatch_duplicate(ctx, command),
        Command::Hash { query, simplified, rehash, json, no_wait, poll_interval } => {
            commands::hash(
                ctx,
                &commands::HashArgs {
                    query: &query,
                    simplified,
                    rehash,
                    raw_json: json,
                    no_wait,
                    poll_interval_ms: poll_interval.unwrap_or(ctx.reconcile_poll_interval_ms),
                },
            )
        }
        Command::Orphan { command } => match command.unwrap_or(OrphanCommand::List) {
            OrphanCommand::List => commands::orphan_list(ctx),
            OrphanCommand::Detect => commands::orphan_detect(ctx),
            OrphanCommand::Clear { yes } => commands::orphan_clear(ctx, yes),
            OrphanCommand::Relink { json, no_wait, poll_interval } => {
                commands::orphan_relink(ctx, json, no_wait, poll_interval)
            }
        },
        Command::Metarecord { query, id, eq, simplified, verb } => {
            dispatch_metarecord(ctx, query, id, eq, simplified, verb)
        }
        Command::Move { to, path, force, unlink, simplified, query } => commands::move_records(
            ctx,
            &commands::MoveArgs {
                to: &to,
                path: path.as_deref(),
                force,
                unlink,
                query: &query,
                simplified,
            },
        ),
        Command::Field { command } => dispatch_field(ctx, command),
        Command::Retype { name, to } => commands::retype(ctx, &name, &to),
        Command::Reconcile {
            metarecord,
            threshold,
            no_mime,
            no_metadata,
            no_refresh,
            json,
            no_wait,
            poll_interval,
        } => commands::reconcile(
            ctx,
            metarecord.as_deref(),
            threshold,
            !no_mime,
            !no_metadata,
            !no_refresh,
            json,
            no_wait,
            poll_interval.unwrap_or(ctx.reconcile_poll_interval_ms),
        ),
        Command::Uuid { paths } => commands::uuid_of(ctx, &paths),
        Command::Path { uuid, relative } => commands::path(ctx, &uuid, relative),
        Command::Order { path, meta, max_gap, dry_run } => {
            commands::order(ctx, &path, &meta, max_gap, dry_run)
        }
        Command::Tag { query, id, eq, simplified, verb } => {
            dispatch_tag(ctx, query, id, eq, simplified, verb)
        }
        Command::Ignore { command } => dispatch_ignore(ctx, command),
        Command::Schema { command } => match command {
            SchemaCommand::Check { predicate, json } => {
                commands::schema_check(ctx, predicate.as_deref(), json)
            }
            SchemaCommand::Reload => commands::schema_reload(ctx),
            SchemaCommand::Show => commands::schema_show(ctx),
        },
        Command::Script { command } => dispatch_script(command.unwrap_or(ScriptCommand::List)),
        Command::Media { command } => match command {
            MediaCommand::Reencode {
                file,
                out,
                uuid,
                query,
                codec,
                height,
                processor,
                progress,
            } => {
                let codec = match codec {
                    ReencodeCodec::Hevc => metafolder_core::reencode::Codec::Hevc,
                    ReencodeCodec::H264 => metafolder_core::reencode::Codec::H264,
                    ReencodeCodec::Vp9 => metafolder_core::reencode::Codec::Vp9,
                };
                let target = metafolder_core::reencode::Target { codec, height };
                match (file, out) {
                    (Some(file), Some(out)) => {
                        commands::reencode(&file, &out, target, !processor, progress)
                    }
                    _ => commands::reencode_records(
                        ctx,
                        &uuid,
                        query.as_deref(),
                        target,
                        !processor,
                        progress,
                    ),
                }
            }
        },
        Command::Gui { gui_url, command } => dispatch_gui(gui_url, command),
        Command::Sync { command } => dispatch_sync(ctx, command),
    }
}

fn dispatch_sync(ctx: &Ctx, command: SyncCommand) -> CmdResult {
    match command {
        SyncCommand::Plan { repo_a, repo_b, intents, host, on_conflict } => sync::plan::run(
            ctx,
            &repo_a,
            &repo_b,
            &intents,
            host.as_deref(),
            on_conflict.as_deref(),
        ),
        SyncCommand::Run { repo_a, repo_b, yes } => sync::run::run(ctx, &repo_a, &repo_b, yes),
        SyncCommand::Show { repo_a, repo_b, conflicts, files, summary } => {
            sync::run::show(ctx, &repo_a, &repo_b, conflicts, files, summary)
        }
        SyncCommand::Status { repo_a, repo_b, json } => sync::status(ctx, &repo_a, &repo_b, json),
        SyncCommand::Link { repo_a, repo_b, uuid_a, uuid_b, host } => {
            sync::link(ctx, &repo_a, &repo_b, &uuid_a, &uuid_b, host.as_deref())
        }
        SyncCommand::Unlink { repo_a, repo_b, link, with_endpoint } => {
            sync::unlink(ctx, &repo_a, &repo_b, &link, with_endpoint.as_deref())
        }
    }
}

fn dispatch_tag(
    ctx: &Ctx,
    query: Option<String>,
    id: Option<String>,
    eq: Vec<String>,
    simplified: bool,
    verb: TagVerb,
) -> CmdResult {
    use metafolder_cli::client::CliError::Usage;
    use metafolder_core::tag::Answer;
    if let TagVerb::List = verb {
        return commands::tag_list(ctx);
    }
    let selector = commands::resolve_selector(query.as_deref(), id.as_deref(), &eq, simplified)?
        .ok_or_else(|| Usage("mf tag needs a selector: -i, -q or --eq".into()))?;
    match verb {
        TagVerb::Add { path } => commands::tag_answer(ctx, &selector, Answer::Add, &path),
        TagVerb::Deny { path } => commands::tag_answer(ctx, &selector, Answer::Deny, &path),
        TagVerb::Mixed { path } => commands::tag_answer(ctx, &selector, Answer::Mixed, &path),
        TagVerb::Remove { path } => commands::tag_answer(ctx, &selector, Answer::Remove, &path),
        TagVerb::List => unreachable!("handled above"),
    }
}

fn dispatch_metarecord(
    ctx: &Ctx,
    query: Option<String>,
    id: Option<String>,
    eq: Vec<String>,
    simplified: bool,
    verb: Option<MetarecordVerb>,
) -> CmdResult {
    use metafolder_cli::client::CliError::Usage;
    let by_id = id.is_some();
    // -q is expanded here when -s is set, so the rest sees a normal-DSL selector.
    let selector = commands::resolve_selector(query.as_deref(), id.as_deref(), &eq, simplified)?;
    let verb = verb.unwrap_or(MetarecordVerb::Get {
        select: None,
        sort: Vec::new(),
        limit: None,
        cursor: None,
        count: false,
        values: false,
        tsv: false,
        resolve_tree: None,
    });
    match verb {
        MetarecordVerb::Get { select, sort, limit, cursor, count, values, tsv, resolve_tree } => {
            commands::metarecord_get(
                ctx,
                selector.as_deref(),
                by_id,
                select.as_deref(),
                &sort,
                limit,
                cursor.as_deref(),
                count,
                values,
                tsv,
                resolve_tree.as_deref(),
            )
        }
        MetarecordVerb::Add { specs, force, path, parents } => {
            if selector.is_some() {
                return Err(Usage(
                    "mf metarecord add creates a new metarecord and takes no selector".into(),
                ));
            }
            commands::create(ctx, &specs, force, path.as_deref(), parents)
        }
        MetarecordVerb::Set { specs, force } => match selector {
            Some(uuid) if by_id => commands::metarecord_set(ctx, &uuid, &specs, force),
            _ => Err(Usage("mf metarecord set requires -i <uuid> (whole-record overwrite)".into())),
        },
        MetarecordVerb::Copy { file, to } => match selector {
            Some(uuid) if by_id => commands::copy_record(ctx, &uuid, &file, &to),
            _ => Err(Usage("mf metarecord copy requires -i <uuid>".into())),
        },
        MetarecordVerb::Delete { force } => {
            let sel =
                selector.ok_or_else(|| Usage("mf metarecord delete requires -q or -i".into()))?;
            commands::delete(ctx, &sel, force)
        }
        MetarecordVerb::Field { verb } => {
            let sel = selector
                .ok_or_else(|| Usage("a field operation requires a selector (-q or -i)".into()))?;
            match verb {
                FieldVerb::Get { name, resolve } => {
                    commands::field_get(ctx, &sel, by_id, &name, resolve.as_deref())
                }
                FieldVerb::Set { specs, force } => commands::field_set(ctx, &sel, &specs, force),
                FieldVerb::Add { spec, force } => commands::add(ctx, &sel, &spec, force),
                FieldVerb::Remove { spec, force } => commands::remove(ctx, &sel, &spec, force),
                FieldVerb::Unset { name, force } => commands::field_unset(ctx, &sel, &name, force),
                FieldVerb::Replace { spec, value, nothing, value_type, force } => {
                    let to = match (value, nothing) {
                        (Some(value), false) => Some(value),
                        _ => None,
                    };
                    commands::field_replace(
                        ctx,
                        &sel,
                        &spec,
                        to.as_deref(),
                        value_type.as_deref(),
                        force,
                    )
                }
                FieldVerb::Rename { name, to, force } => {
                    commands::field_rename(ctx, &sel, &name, &to, force)
                }
            }
        }
    }
}

fn dispatch_field(ctx: &Ctx, command: Option<FieldCommand>) -> CmdResult {
    match command {
        // `list` is the group's default (mf field ≡ mf field list).
        None => commands::field_list(ctx, None),
        Some(FieldCommand::List { type_filter }) => {
            commands::field_list(ctx, type_filter.as_deref())
        }
    }
}

fn dispatch_ignore(ctx: &Ctx, command: Option<IgnoreCommand>) -> CmdResult {
    use metafolder_core::ignore::Mode;
    match command.unwrap_or(IgnoreCommand::List { dir: None }) {
        IgnoreCommand::List { dir } => commands::ignore_list(ctx, dir.as_deref()),
        IgnoreCommand::Add(a) => {
            commands::ignore_apply(ctx, a.dir.as_deref(), &a.presets, Mode::Add)
        }
        IgnoreCommand::Remove(a) => {
            commands::ignore_apply(ctx, a.dir.as_deref(), &a.presets, Mode::Remove)
        }
        IgnoreCommand::Set(a) => {
            commands::ignore_apply(ctx, a.dir.as_deref(), &a.presets, Mode::Set)
        }
    }
}

/// The lone optional positional of `mf log undo` / `mf log redo`: the literal
/// `plan`, or nothing. They take no target — finding one is the whole job — so
/// anything else is a usage error rather than a silently ignored word.
/// `[plan] [LABEL]`: whether to preview, and the log context named.
fn undo_arguments(
    args: &[String],
) -> Result<(bool, Option<i64>), metafolder_cli::client::CliError> {
    let (plan, rest) = match args.split_first() {
        Some((first, rest)) if first == "plan" => (true, rest),
        _ => (false, args),
    };
    let log_context = match rest {
        [] => None,
        [log_context] => Some(log_context.parse::<i64>().map_err(|_| {
            metafolder_cli::client::CliError::Usage(format!(
                "'{log_context}' is not a log context id"
            ))
        })?),
        _ => {
            return Err(metafolder_cli::client::CliError::Usage(
                "give at most 'plan' and one log context id".into(),
            ))
        }
    };
    Ok((plan, log_context))
}

/// The two `move_file` policies, with the defaults of `mf log undo`, `redo` and `revert`.
fn move_policies(
    on_available: Option<String>,
    on_unavailable: Option<String>,
) -> Result<log::MovePolicies, metafolder_cli::client::CliError> {
    Ok(log::MovePolicies {
        on_available: on_available
            .as_deref()
            .map(log::parse_policy)
            .transpose()?
            .unwrap_or(log::Policy::Apply),
        on_unavailable: on_unavailable
            .as_deref()
            .map(log::parse_policy)
            .transpose()?
            .unwrap_or(log::Policy::Ask),
    })
}

fn dispatch_log(ctx: &Ctx, command: Option<LogCommand>) -> CmdResult {
    match command {
        None => log::log(ctx, &log::LogArgs::default()),
        Some(LogCommand::List { ops, metarecord, limit, since, until, all }) => {
            log::log(ctx, &log::LogArgs { ops, metarecord, limit, since, until, all })
        }
        Some(LogCommand::Contexts { parent, limit, all }) => {
            log::log_log_contexts(ctx, &log::LogContextsArgs { parent, limit, all })
        }
        Some(LogCommand::Head) => log::log_head(ctx),
        Some(LogCommand::Show { target, raw }) => log::log_show(ctx, &target, raw),
        Some(LogCommand::Undo {
            args,
            metadata_only,
            on_move_available,
            on_move_unavailable,
            force,
            silent,
        }) => {
            let (plan_only, log_context) = undo_arguments(&args)?;
            let policies = move_policies(on_move_available, on_move_unavailable)?;
            let opts = log::UndoOpts { metadata_only, force, silent };
            log::undo_run(ctx, false, plan_only, log_context, policies, opts)
        }
        Some(LogCommand::Redo {
            args,
            metadata_only,
            on_move_available,
            on_move_unavailable,
            force,
            silent,
        }) => {
            let (plan_only, log_context) = undo_arguments(&args)?;
            let policies = move_policies(on_move_available, on_move_unavailable)?;
            let opts = log::UndoOpts { metadata_only, force, silent };
            log::undo_run(ctx, true, plan_only, log_context, policies, opts)
        }
        Some(LogCommand::Revert {
            args,
            op,
            metadata_only,
            on_move_available,
            on_move_unavailable,
            force,
            silent,
        }) => {
            let (is_plan, log_context) = match args.split_first() {
                Some((first, rest)) if first == "plan" => (true, rest.first().cloned()),
                Some((first, _)) => (false, Some(first.clone())),
                None => (false, None),
            };
            let log_context_id = match log_context {
                Some(l) => Some(l.parse::<i64>().map_err(|_| {
                    metafolder_cli::client::CliError::Usage(format!(
                        "'{l}' is not a log context id; targets are a log context id, or --op <id>"
                    ))
                })?),
                None => None,
            };
            if log_context_id.is_some() && !op.is_empty() {
                return Err(metafolder_cli::client::CliError::Usage(
                    "give a log context id or --op, not both".into(),
                ));
            }
            let target = log::RevertTarget { log_context_id, op_ids: op, ..Default::default() };
            let policies = log::MovePolicies {
                on_available: on_move_available
                    .as_deref()
                    .map(log::parse_policy)
                    .transpose()?
                    .unwrap_or(log::Policy::Apply),
                on_unavailable: on_move_unavailable
                    .as_deref()
                    .map(log::parse_policy)
                    .transpose()?
                    .unwrap_or(log::Policy::Ask),
            };
            let opts =
                log::RevertOpts { metadata_only, force, confirm_moves: true, silent, policies };
            if is_plan {
                log::revert_plan(ctx, target)
            } else {
                log::revert_run(ctx, target, &opts)
            }
        }
        Some(LogCommand::Rollback {
            args,
            metadata_only,
            on_move_available,
            on_move_unavailable,
            force,
            silent,
        }) => {
            let (is_plan, time) = match args.as_slice() {
                [plan, time] if plan == "plan" => (true, time),
                [time] => (false, time),
                _ => {
                    return Err(metafolder_cli::client::CliError::Usage(
                        "usage: mf log rollback [plan] TIME".into(),
                    ))
                }
            };
            let since = log::parse_time_ago(time, metafolder_core::date::now_ms())?;
            let target = log::RevertTarget { since: Some(since), ..Default::default() };
            let policies = move_policies(on_move_available, on_move_unavailable)?;
            let opts =
                log::RevertOpts { metadata_only, force, confirm_moves: true, silent, policies };
            if is_plan {
                log::revert_plan(ctx, target)
            } else {
                log::revert_run(ctx, target, &opts)
            }
        }
        Some(LogCommand::Prune { command }) => match command {
            PruneCommand::Before { target, force, silent } => {
                if target.is_empty() {
                    Err(metafolder_cli::client::CliError::Usage(
                        "mf log prune before requires a target (<log context>, --id, or --timestamp)"
                            .into(),
                    ))
                } else {
                    log::prune(ctx, target.into_args(), force, silent)
                }
            }
        },
    }
}

fn dispatch_slow(ctx: &Ctx, list: SlowListArgs, command: Option<SlowCommand>) -> CmdResult {
    match command.unwrap_or(SlowCommand::List(list)) {
        SlowCommand::List(SlowListArgs { limit, since, op, min, json }) => {
            commands::slow_list(ctx, limit, since.as_deref(), op.as_deref(), min.as_deref(), json)
        }
        SlowCommand::Replay { id, query, simplified, json } => {
            commands::slow_replay(ctx, id.as_deref(), query.as_deref(), simplified, json)
        }
        SlowCommand::Show { id, json } => commands::slow_show(ctx, &id, json),
        SlowCommand::Clear { yes } => commands::slow_clear(ctx, yes),
    }
}

fn dispatch_trash(
    ctx: &Ctx,
    file: Option<PathBuf>,
    force: bool,
    command: Option<TrashCommand>,
) -> CmdResult {
    if let Some(path) = file {
        if command.is_some() {
            return Err(metafolder_cli::client::CliError::Usage(
                "mf trash -f <file> cannot be combined with a subcommand".into(),
            ));
        }
        return commands::trash_add(ctx, &path, force);
    }
    if force {
        return Err(metafolder_cli::client::CliError::Usage(
            "mf trash --force only applies to -f <file>".into(),
        ));
    }
    match command.unwrap_or(TrashCommand::List) {
        TrashCommand::List => commands::trash_list(ctx),
        TrashCommand::Restore { id } => commands::trash_restore(ctx, &id),
        TrashCommand::Prune { size, older_than, all, dry_run } => {
            let mode = commands::trash_prune_mode(size.as_deref(), older_than.as_deref(), all)?;
            commands::trash_prune(ctx, mode, dry_run)
        }
    }
}

fn dispatch_duplicate(ctx: &Ctx, command: Option<DuplicateCommand>) -> CmdResult {
    match command.unwrap_or(DuplicateCommand::List { verbose: false, sort: None, limit: None }) {
        DuplicateCommand::List { verbose, sort, limit } => {
            commands::duplicate_list(ctx, verbose, sort.as_deref(), limit)
        }
        DuplicateCommand::Scan { min_size, rehash, metarecord, json, no_wait, poll_interval } => {
            // The same human-size spelling `mf trash prune -s` accepts.
            let min_size = match min_size.as_deref() {
                Some(text) => metafolder_cli::trash::parse_size(text)?,
                None => 1,
            };
            commands::duplicate_scan(
                ctx,
                min_size,
                rehash,
                metarecord.as_deref(),
                json,
                no_wait,
                poll_interval.unwrap_or(ctx.reconcile_poll_interval_ms),
            )
        }
        DuplicateCommand::Clear { yes } => commands::duplicate_clear(ctx, yes),
        DuplicateCommand::Keep { query, simplified, dry_run, yes } => commands::duplicate_copies(
            ctx,
            &commands::CopiesArgs {
                mode: commands::CopiesToTrash::KeepMatching,
                query: &query,
                simplified,
                dry_run,
                yes,
            },
        ),
        DuplicateCommand::Trash { query, simplified, dry_run, yes } => commands::duplicate_copies(
            ctx,
            &commands::CopiesArgs {
                mode: commands::CopiesToTrash::TrashMatching,
                query: &query,
                simplified,
                dry_run,
                yes,
            },
        ),
    }
}

fn dispatch_gui(gui_url: Option<String>, command: GuiCommand) -> CmdResult {
    let url = gui::base_url(gui_url, gui::config_path().as_deref())?;
    let gui_ctx = GuiCtx::new(&url);
    match command {
        GuiCommand::Status => gui::status(&gui_ctx),
        GuiCommand::Repo => gui::repo(&gui_ctx),
        GuiCommand::Query { workspace } => gui::query(&gui_ctx, workspace.as_deref()),
        GuiCommand::Selected { workspace } => gui::selected(&gui_ctx, workspace.as_deref()),
        GuiCommand::Messages { workspace, last } => {
            gui::messages(&gui_ctx, workspace.as_deref(), last)
        }
        GuiCommand::StatusBar { workspace } => gui::status_bar(&gui_ctx, workspace.as_deref()),
        GuiCommand::Workspace { command } => match command {
            GuiWorkspaceCommand::New { repo, left, right } => {
                gui::workspace_new(&gui_ctx, repo.as_deref(), left.as_deref(), right.as_deref())
            }
            GuiWorkspaceCommand::Rm { id } => gui::workspace_rm(&gui_ctx, &id),
        },
        GuiCommand::Layout { slot, value } => {
            gui::layout(&gui_ctx, slot.as_deref(), value.as_deref())
        }
        GuiCommand::View { slot, panel_type, path } => {
            gui::view(&gui_ctx, &slot, panel_type.as_deref(), path.as_deref())
        }
        GuiCommand::Progress { done, total, phase, task } => {
            gui::progress(&gui_ctx, done, total, phase.as_deref(), task)
        }
        GuiCommand::Message { text, workspace, timeout_ms } => {
            gui::message(&gui_ctx, &text, workspace.as_deref(), timeout_ms)
        }
        GuiCommand::MediaProbe { path } => gui::media_probe(&gui_ctx, &path),
        GuiCommand::Bench { clear } => gui::bench(&gui_ctx, clear),
        GuiCommand::Command { invocation, timeout_ms, confirm } => {
            let confirm = confirm.map(|answer| answer == "yes");
            gui::command(&gui_ctx, &invocation.join(" "), timeout_ms, confirm)
        }
        GuiCommand::Input { keys, prompt, timeout_ms } => {
            gui::input(&gui_ctx, &keys, prompt.as_deref(), timeout_ms)
        }
        GuiCommand::Prompt { text, completions, completions_stdin, timeout_ms } => {
            gui::prompt(&gui_ctx, &text, &completions, completions_stdin, timeout_ms)
        }
    }
}

#[cfg(test)]
mod doc_gen {
    //! The `CLI command` catalog of the documentation wiki: one generated note
    //! per command of the clap tree (`metafolder_core::doc_gen`; rewritten by
    //! `scripts/dev/doc gen`, checked here otherwise).

    use super::Cli;
    use clap::CommandFactory;
    use metafolder_core::doc_gen::{generated_dir, slug, sync_generated, tid};
    use std::collections::BTreeMap;

    /// Every command below `cmd` (itself included), with its full name and
    /// its long help. clap's own `help` subcommands are not commands of `mf`.
    fn walk(cmd: &mut clap::Command, name: &str, out: &mut Vec<(String, String, String)>) {
        let about = cmd.get_about().map(|a| a.to_string()).unwrap_or_default();
        let help = cmd.render_long_help().to_string();
        out.push((name.to_string(), about, help));
        for sub in cmd.get_subcommands_mut() {
            if sub.get_name() == "help" {
                continue;
            }
            let full = format!("{name} {}", sub.get_name());
            walk(sub, &full, out);
        }
    }

    fn commands() -> Vec<(String, String, String)> {
        // The help must not depend on the machine: environment values of the
        // `env` fallbacks hidden, no wrapping to a terminal width.
        let mut root = Cli::command().bin_name("mf").mut_args(|a| a.hide_env_values(true));
        root.build();
        let mut out = Vec::new();
        walk(&mut root, "mf", &mut out);
        out
    }

    #[test]
    fn commands_are_named_in_full() {
        let names: Vec<String> = commands().into_iter().map(|c| c.0).collect();
        assert!(names.contains(&"mf trash restore".to_string()), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(" help")), "{names:?}");
    }

    #[test]
    fn the_wiki_catalog_matches_the_code() {
        let all = commands();
        let notes: BTreeMap<String, String> = all
            .iter()
            .map(|(name, about, help)| {
                let title = format!("$:/mf/gen/CLI command/{name}");
                let text = format!("!! Reference\n\n```\n{}\n```\n", help.trim_end());
                let fields = [
                    ("title", title.as_str()),
                    ("catalog", "CLI command"),
                    ("target", name.as_str()),
                    ("summary", about.as_str()),
                ];
                (format!("{}.tid", slug(name)), tid(&fields, &text))
            })
            .collect();
        assert_eq!(notes.len(), all.len(), "two commands share a file name");
        sync_generated(&generated_dir(env!("CARGO_MANIFEST_DIR"), "CLI command"), &notes).unwrap();
    }
}
