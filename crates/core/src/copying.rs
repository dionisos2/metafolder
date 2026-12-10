//! Copying a metarecord onto a new file (doc "Copying a metarecord") — what
//! `mf metarecord copy` does: a file made outside the repository (a re-encoded
//! video, a resized picture) is put in place with the fields of the record it
//! derives from.
//!
//! The order is the one `mf move` keeps (doc "Moving records to another
//! repository"): the record first, then the file, then a refresh. The watcher
//! finds the record already at the path the file arrives at and has nothing to
//! create; the refresh writes the stat fields, so its echo writes nothing. A file
//! that cannot be put in place takes its record back with it.

use std::path::{Path, PathBuf};

use serde_json::json;
use uuid::Uuid;

use crate::daemon_client::DaemonClient;
use crate::metarecord::{TreePath, Value};
use crate::moving::{hex, parse_fields, repo_base, repo_root, resolve, GROUP_FIELDS};

/// What to copy, onto what.
#[derive(Debug, Clone)]
pub struct CopyRequest {
    pub repo: Uuid,
    /// The record whose fields the new file gets.
    pub source: Uuid,
    /// The file to put in place, outside the repository or anywhere it is not
    /// tracked; it is moved, not copied.
    pub file: PathBuf,
    /// Where it lands, in the `mfr_path` convention (`/videos/a.mkv`).
    pub dest: TreePath,
    /// Fields the copy gets in place of the source's of the same name.
    pub set: Vec<(String, Value)>,
    /// Fields of the source the copy does not get.
    pub unset: Vec<String>,
}

/// What a copy did.
#[derive(Debug, Clone)]
pub struct CopyReport {
    /// The new record.
    pub uuid: Uuid,
    /// What went wrong without undoing the copy (a refresh refused).
    pub warnings: Vec<String>,
}

/// Whether `name` is copied: every field but those the daemon reads from a
/// file — the stat fields, the hashes, the embedded metadata, the duplicate
/// group. The new file gets its own.
pub fn is_copied(name: &str) -> bool {
    !name.starts_with("mfr_")
}

/// Copies `req.source`'s fields onto `req.file`, put at `req.dest`; see the
/// module's documentation. An error before the file moved leaves everything as
/// it was.
pub fn copy_record(client: &dyn DaemonClient, req: &CopyRequest) -> Result<CopyReport, String> {
    let base = repo_base(req.repo);
    let record = client
        .get(&format!("{base}/metarecords/{}", hex(req.source)))
        .map_err(|e| format!("metarecord {}: {}", hex(req.source), e.message))?;
    let fields = parse_fields(&record);
    if fields.iter().any(|(n, _)| GROUP_FIELDS.contains(&n.as_str())) {
        return Err("a duplicate group is the daemon's, it is never copied".into());
    }
    if fields.iter().any(|(n, v)| n == "mfr_type" && *v == Value::String("dir".into())) {
        return Err("a directory's record is not copied: a copy goes onto one file".into());
    }
    match std::fs::symlink_metadata(&req.file) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err(format!("{} is not a regular file", req.file.display())),
        Err(e) => return Err(format!("{}: {e}", req.file.display())),
    }

    let root = repo_root(client, req.repo).map_err(|e| e.to_string())?;
    let Some((Some(parent_path), name)) = req.dest.split_last() else {
        return Err(format!("{} names no file under the root", req.dest.display()));
    };
    let dst = crate::fsentry::join_tree(&root, &req.dest)?;
    let taken_in_store =
        resolve(client, req.repo, "mfr_path", &req.dest).map_err(|e| e.to_string())?.is_some();
    if taken_in_store || std::fs::symlink_metadata(&dst).is_ok() {
        return Err(format!("{} already exists", req.dest.display()));
    }
    let parent = if parent_path.is_empty() || parent_path == "/" {
        crate::daemon_client::repo_root_metarecord(client, &hex(req.repo)).map_err(|e| e.message)?
    } else {
        match resolve(client, req.repo, "mfr_path", &parent_path).map_err(|e| e.to_string())? {
            Some(u) => u,
            None => {
                return Err(format!(
                    "{} has no metarecord: record it first \
                     (mf metarecord add --parents --path DIR)",
                    parent_path.display()
                ))
            }
        }
    };

    let mut copied: Vec<_> = fields
        .into_iter()
        .filter(|(n, _)| {
            is_copied(n) && !req.unset.contains(n) && !req.set.iter().any(|(set, _)| set == n)
        })
        .chain(req.set.iter().cloned())
        .map(|(n, v)| json!({"name": n, "value": v}))
        .collect();
    let position = Value::TreeRef { parent: Some(parent), name };
    copied.push(json!({"name": "mfr_path", "value": position}));
    let uuid = Uuid::new_v4();

    // 1. The record, at the path the file is about to take.
    client
        .post(
            &format!("{base}/metarecords/bulk"),
            &json!({"metarecords": [{"uuid": hex(uuid), "fields": copied}], "force": true}),
        )
        .map_err(|e| format!("creating the record: {}", e.message))?;
    // 2. The file; the record goes with it when it cannot move.
    if let Err(e) = put_in_place(&req.file, &dst) {
        let mut why = format!("{} → {}: {e}", req.file.display(), dst.display());
        if let Err(back) =
            client.request("DELETE", &format!("{base}/metarecords/{}", hex(uuid)), None)
        {
            why.push_str(&format!(
                "; deleting its record {} failed too: {}",
                hex(uuid),
                back.message
            ));
        }
        return Err(why);
    }
    // 3. The record describes the file; a scoped reconcile then reads what a
    // refresh does not — the MIME type, the embedded metadata.
    let mut warnings = Vec::new();
    let record_uri = format!("{base}/metarecords/{}", hex(uuid));
    if let Err(e) = client.post(&format!("{record_uri}/refresh"), &json!({})) {
        warnings.push(format!("refreshing {}: {}", hex(uuid), e.message));
    }
    if let Err(e) = client.post(&format!("{base}/reconcile"), &json!({"metarecord": hex(uuid)})) {
        warnings.push(format!("reconciling {}: {}", hex(uuid), e.message));
    }
    Ok(CopyReport { uuid, warnings })
}

/// Moves `from` to `to`, nothing being there; a partial copy across filesystems
/// is removed.
fn put_in_place(from: &Path, to: &Path) -> std::io::Result<()> {
    crate::trash::move_path(from, to).inspect_err(|_| {
        if std::fs::symlink_metadata(from).is_ok() && std::fs::symlink_metadata(to).is_ok() {
            let _ = std::fs::remove_file(to);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_fields_are_copied_and_the_files_are_not() {
        for kept in ["rating", "category", "mf_schema", "mf_watch", "reencoded_from"] {
            assert!(is_copied(kept), "{kept}");
        }
        for left in ["mfr_path", "mfr_size", "mfr_full_hash", "mfr_meta_codec", "mfr_inode"] {
            assert!(!is_copied(left), "{left}");
        }
    }
}
