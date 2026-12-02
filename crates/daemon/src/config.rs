use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The store a repository's `config.json` says it is on
/// (doc "How the storage backend was built"). Only the key-value store is
/// read: SQLite is recognised to be refused with a clear message, never
/// opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Storage {
    /// SQLite (`internal/db.sqlite`), no longer read. A `config.json` without
    /// `storage` was written before the choice existed, so it is one.
    #[default]
    Sqlite,
    /// The key-value store (`internal/kv/`, LMDB).
    Kv,
}

const CONFIG_FILE: &str = "config.json";
pub const CURRENT_VERSION: u32 = 1;

/// Repository configuration, persisted as `.metafolder/config.json`
/// (doc "Repository layout on disk"). Lives outside the store so that the version
/// can be read before opening it (migrations bootstrap).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    pub repo_uuid: Uuid,
    pub name: String,
    /// Config schema version.
    pub version: u32,
    /// Absolute path of the watched root directory. Usually the parent of
    /// `.metafolder/`, but it can point elsewhere (external database).
    ///
    /// Absolute *here*: `config.json` may hold it relative to the directory
    /// containing `.metafolder/` (see `root_relative`), so that a repository
    /// moves with its files (doc "Moving a repository").
    pub root: PathBuf,
    /// The root as `config.json` writes it when that is a relative path —
    /// `.` for the standard form. `read` resolves it into `root`; `write` puts
    /// it back, so the file keeps what it said. Change the two together
    /// (`set_root`).
    #[serde(skip)]
    pub root_relative: Option<PathBuf>,
    /// Optional path of the user schema file, relative to `.metafolder/`
    /// (or absolute). When absent, `.metafolder/config/schema.json` is probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<PathBuf>,
    /// Creation timestamp (Unix seconds).
    pub created_at: u64,
    /// Entries of the watcher this repository's event log keeps,
    /// overriding the daemon's `[settings] log-retention-watcher-entries`. `0`
    /// keeps them all; absent defers to the daemon (doc "Automatic
    /// retention"). Per repository because the volumes are not comparable —
    /// a watched media tree writes operations all day, a hand-curated one
    /// barely any.
    #[serde(default, alias = "log_retention_watcher_ops", skip_serializing_if = "Option::is_none")]
    pub log_retention_watcher_entries: Option<u64>,
    /// Operations of every other origin kept, overriding the daemon's
    /// `[settings] log-retention-user-entries`.
    #[serde(default, alias = "log_retention_user_ops", skip_serializing_if = "Option::is_none")]
    pub log_retention_user_entries: Option<u64>,
    /// The most metarecords a write of each kind changes one record at a
    /// time, overriding the daemon's `[settings] mass-write-threshold-*`
    /// (doc "Mass writes in the store").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mass_write_threshold: Option<MassThresholdOverride>,
    /// A daemon-internal repository (e.g. a cross-repo sync plan repo,
    /// doc "The sync plan"): loaded and usable like any repo, but hidden from
    /// `GET /repos` unless `?all=true`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
    /// The store holding this repository's data: always the key-value store
    /// for one this version writes. Absent — every repository written before
    /// the choice existed — is SQLite, which is refused at load.
    #[serde(default)]
    pub storage: Storage,
    /// A borrowed copy of a repository of another machine (doc "Cross-machine
    /// sync"): where it came from, to give it back. Absent for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borrowed: Option<Borrowed>,
}

/// `config.json`'s `mass_write_threshold`: one number for every kind of
/// write, as written before November 2026, or one per kind, each left out
/// deferring to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MassThresholdOverride {
    All(u64),
    PerKind {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        set: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delete: Option<u64>,
    },
}

/// Where a borrowed copy came from (`config.json`'s `borrowed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Borrowed {
    /// The remote `.metafolder/`, through this machine's mount of it.
    pub metafolder: PathBuf,
}

impl RepoConfig {
    pub fn new(root: PathBuf, name: String) -> Self {
        let created_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self {
            repo_uuid: Uuid::new_v4(),
            name,
            version: CURRENT_VERSION,
            root,
            root_relative: None,
            schema: None,
            created_at,
            log_retention_watcher_entries: None,
            log_retention_user_entries: None,
            mass_write_threshold: None,
            system: false,
            storage: Storage::Kv,
            borrowed: None,
        }
    }

    pub fn read(metafolder_dir: &Path) -> anyhow::Result<Self> {
        let path = metafolder_dir.join(CONFIG_FILE);
        let content =
            std::fs::read_to_string(&path).with_context(|| format!("Failed to read {path:?}"))?;
        let mut config: Self =
            serde_json::from_str(&content).context("Failed to parse config.json")?;
        if config.root.is_relative() {
            let joined = containing_dir(metafolder_dir).join(&config.root);
            // Not required to exist: a backup's copy of the file is read too.
            let resolved = metafolder_core::fsentry::canonical(&joined).unwrap_or(joined);
            config.root_relative = Some(std::mem::replace(&mut config.root, resolved));
        }
        Ok(config)
    }

    /// Sets the root (absolute), recorded as `.` when it is the directory
    /// containing `metafolder_dir` and as the absolute path otherwise — an
    /// external `.metafolder/`, or a symlinked one.
    pub fn set_root(&mut self, root: PathBuf, metafolder_dir: &Path) {
        self.root_relative = (containing_dir(metafolder_dir) == root).then(|| PathBuf::from("."));
        self.root = root;
    }

    /// Writes `config.json` atomically — a complete new file renamed over
    /// the old one — so a crash leaves the old config or the new, never half
    /// of one: a backend conversion switches stores by this very write
    /// (doc "How the storage backend was built"). The new file is written in `internal/`,
    /// which the watcher never records.
    pub fn write(&self, metafolder_dir: &Path) -> anyhow::Result<()> {
        use std::io::Write as _;
        let path = metafolder_dir.join(CONFIG_FILE);
        let on_disk = match &self.root_relative {
            Some(relative) => Self { root: relative.clone(), ..self.clone() },
            None => self.clone(),
        };
        let content =
            serde_json::to_string_pretty(&on_disk).context("Failed to serialize config")?;
        let internal = metafolder_dir.join(crate::repo::INTERNAL_DIR);
        std::fs::create_dir_all(&internal)
            .with_context(|| format!("Failed to create {internal:?}"))?;
        let temp = internal.join(format!("{CONFIG_FILE}.new"));
        {
            let mut file = std::fs::File::create(&temp)
                .with_context(|| format!("Failed to create {temp:?}"))?;
            file.write_all(content.as_bytes())?;
            file.sync_all().with_context(|| format!("Failed to sync {temp:?}"))?;
        }
        std::fs::rename(&temp, &path).with_context(|| format!("Failed to write {path:?}"))?;
        if let Ok(dir) = std::fs::File::open(metafolder_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// This repository's effective retention: its own overrides where set,
    /// the daemon's settings otherwise.
    pub fn log_retention(&self, daemon: crate::log::Retention) -> crate::log::Retention {
        crate::log::Retention {
            watcher_entries: self.log_retention_watcher_entries.unwrap_or(daemon.watcher_entries),
            user_entries: self.log_retention_user_entries.unwrap_or(daemon.user_entries),
        }
    }

    /// This repository's mass-write thresholds: its own where set, the
    /// daemon's otherwise.
    pub fn mass_write_thresholds(
        &self,
        daemon: crate::log::MassThresholds,
    ) -> crate::log::MassThresholds {
        use crate::log::MassThresholds;
        match self.mass_write_threshold {
            None => daemon,
            Some(MassThresholdOverride::All(n)) => MassThresholds::all(n),
            Some(MassThresholdOverride::PerKind { add, remove, set, delete }) => MassThresholds {
                add: add.unwrap_or(daemon.add),
                remove: remove.unwrap_or(daemon.remove),
                set: set.unwrap_or(daemon.set),
                delete: delete.unwrap_or(daemon.delete),
            },
        }
    }

    /// Sets this repository's own threshold for every kind of write.
    pub fn set_mass_write_thresholds(&mut self, t: crate::log::MassThresholds) {
        self.mass_write_threshold = Some(MassThresholdOverride::PerKind {
            add: Some(t.add),
            remove: Some(t.remove),
            set: Some(t.set),
            delete: Some(t.delete),
        });
    }

    /// True when a repository is already initialised in this directory.
    pub fn exists(metafolder_dir: &Path) -> bool {
        metafolder_dir.join(CONFIG_FILE).exists()
    }
}

/// The directory a relative `root` is relative to: the one holding
/// `.metafolder/`.
fn containing_dir(metafolder_dir: &Path) -> &Path {
    metafolder_dir.parent().unwrap_or(metafolder_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_repository_says_kv_and_an_old_config_reads_as_sqlite() {
        let config = RepoConfig::new(PathBuf::from("/r"), "r".into());
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["storage"], "kv", "written out, so a reader never has to guess");
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("storage");
        let old: RepoConfig = serde_json::from_value(old).unwrap();
        assert_eq!(old.storage, Storage::Sqlite, "a config from before the choice");
    }

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("metafolder_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn test_write_and_read_roundtrip() {
        let dir = temp_dir();
        // Absolute on this platform (`C:` in front on Windows).
        let root = PathBuf::from(if cfg!(windows) { "C:/some/root" } else { "/some/root" });
        let config = RepoConfig::new(root.clone(), "music".to_string());
        let uuid = config.repo_uuid;

        config.write(&dir).unwrap();
        let read_back = RepoConfig::read(&dir).unwrap();

        assert_eq!(read_back.repo_uuid, uuid);
        assert_eq!(read_back.root, root);
        assert_eq!(read_back.name, "music");
        assert_eq!(read_back.version, CURRENT_VERSION);
        assert_eq!(read_back.schema, None);
        assert!(read_back.created_at > 0);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_schema_key_omitted_when_none() {
        let dir = temp_dir();
        let config = RepoConfig::new(PathBuf::from("/r"), "r".to_string());
        config.write(&dir).unwrap();
        let raw = std::fs::read_to_string(dir.join(CONFIG_FILE)).unwrap();
        assert!(!raw.contains("schema"), "schema key must be omitted when None");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_schema_key_roundtrip() {
        let dir = temp_dir();
        let mut config = RepoConfig::new(PathBuf::from("/r"), "r".to_string());
        config.schema = Some(PathBuf::from("my-schema.json"));
        config.write(&dir).unwrap();
        let back = RepoConfig::read(&dir).unwrap();
        assert_eq!(back.schema, Some(PathBuf::from("my-schema.json")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_read_fails_if_no_config() {
        let dir = temp_dir();
        assert!(RepoConfig::read(&dir).is_err());
        assert!(!RepoConfig::exists(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_log_retention_defers_to_the_daemon_unless_overridden() {
        let daemon = crate::log::Retention { watcher_entries: 500, user_entries: 900 };
        let mut config = RepoConfig::new(PathBuf::from("/r"), "r".into());
        assert_eq!(config.log_retention(daemon), daemon, "no override: the daemon decides");

        config.log_retention_watcher_entries = Some(20);
        assert_eq!(
            config.log_retention(daemon),
            crate::log::Retention { watcher_entries: 20, user_entries: 900 }
        );
    }

    #[test]
    fn test_the_retention_by_operations_reads_as_by_entries() {
        // Renamed in November 2026 (doc "Automatic retention"): an older
        // config.json reads under the new names, and is written with them.
        let dir = temp_dir();
        let json = r#"{"repo_uuid":"00000000-0000-4000-8000-000000000001","name":"old",
                       "version":1,"root":"/r","created_at":0,
                       "log_retention_watcher_ops":12,"log_retention_user_ops":34}"#;
        std::fs::write(dir.join("config.json"), json).unwrap();
        let config = RepoConfig::read(&dir).unwrap();
        assert_eq!(config.log_retention_watcher_entries, Some(12));
        assert_eq!(config.log_retention_user_entries, Some(34));
        let written = serde_json::to_string(&config).unwrap();
        assert!(written.contains("log_retention_watcher_entries"), "{written}");
        assert!(!written.contains("log_retention_watcher_ops"), "{written}");
    }

    #[test]
    fn test_a_config_written_before_retention_still_reads() {
        // The overrides are optional: a config.json from an older version has
        // neither key and must load unchanged, deferring to the daemon.
        let dir = temp_dir();
        let json = r#"{"repo_uuid":"00000000-0000-4000-8000-000000000001","name":"old",
                       "version":1,"root":"/r","created_at":0}"#;
        std::fs::write(dir.join("config.json"), json).unwrap();
        let config = RepoConfig::read(&dir).unwrap();
        assert_eq!(config.log_retention_watcher_entries, None);
        assert_eq!(config.log_retention_user_entries, None);
        assert_eq!(config.mass_write_threshold, None);
        assert_eq!(config.mass_write_thresholds(all(20)), all(20));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_a_repository_overrides_the_mass_write_threshold() {
        let dir = temp_dir();
        let json = r#"{"repo_uuid":"00000000-0000-4000-8000-000000000001","name":"r",
                       "version":1,"root":"/r","created_at":0,"mass_write_threshold":5}"#;
        std::fs::write(dir.join("config.json"), json).unwrap();
        let config = RepoConfig::read(&dir).unwrap();
        // A number, as written before November 2026: one for every operation.
        assert_eq!(config.mass_write_thresholds(all(20)), all(5));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn all(n: u64) -> crate::log::MassThresholds {
        crate::log::MassThresholds { add: n, remove: n, set: n, delete: n }
    }

    #[test]
    fn test_a_repository_overrides_the_threshold_of_each_operation() {
        // One per operation, those it leaves out deferring to the daemon.
        let dir = temp_dir();
        let json = r#"{"repo_uuid":"00000000-0000-4000-8000-000000000001","name":"r",
                       "version":1,"root":"/r","created_at":0,
                       "mass_write_threshold":{"add":5,"delete":300}}"#;
        std::fs::write(dir.join("config.json"), json).unwrap();
        let config = RepoConfig::read(&dir).unwrap();
        let t = config.mass_write_thresholds(all(20));
        assert_eq!(t, crate::log::MassThresholds { add: 5, remove: 20, set: 20, delete: 300 });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_the_thresholds_are_written_one_per_operation() {
        let mut config = RepoConfig::new("/r".into(), "r".into());
        config.set_mass_write_thresholds(crate::log::MassThresholds {
            add: 1,
            remove: 2,
            set: 3,
            delete: 4,
        });
        let written: serde_json::Value = serde_json::to_value(&config).unwrap();
        assert_eq!(
            written["mass_write_threshold"],
            serde_json::json!({"add": 1, "remove": 2, "set": 3, "delete": 4})
        );
    }
}
