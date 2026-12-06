//! `mf:move` (doc "Moving records to another repository"): the GUI's half of
//! `mf move`. The orchestration is shared with the CLI
//! ([`metafolder_core::moving`]); this module runs it on a blocking thread and
//! phrases the outcome for the message log. The GUI has neither `--force` nor
//! `--unlink`: a refusal names the `mf` options that would override it.

use std::sync::Arc;

use serde::Serialize;
use uuid::Uuid;

use metafolder_core::metarecord::TreePath;
use metafolder_core::moving::{self, MoveError, MoveReport, MoveRequest};

use crate::blocking_client::BlockingClient;
use crate::commands::App;

/// What the command reports back to the shell.
#[derive(Debug, Clone, Serialize)]
pub struct MoveOutcome {
    /// Whether anything moved.
    pub moved: usize,
    /// Whether the move ended as asked: nothing refused, nothing stopped.
    pub ok: bool,
    /// The status-bar line.
    pub status: String,
    /// The message-log text: what moved, or every refusal.
    pub message: String,
}

/// The outcome of a move as the shell shows it.
fn outcome(result: Result<MoveReport, MoveError>, target: &str) -> MoveOutcome {
    match result {
        Ok(report) => {
            let mut lines: Vec<String> =
                report.moved.iter().map(|item| format!("moved to {target}: {item}")).collect();
            lines.extend(report.warnings.iter().map(|w| format!("warning: {w}")));
            let summary = format!(
                "{} item(s), {} record(s) moved to {target}",
                report.moved.len(),
                report.records
            );
            match report.stopped {
                None => MoveOutcome {
                    moved: report.moved.len(),
                    ok: true,
                    status: summary.clone(),
                    message: {
                        lines.push(summary);
                        lines.join("\n")
                    },
                },
                Some((item, why)) => {
                    lines.push(format!("stopped at {item}: {why}"));
                    lines.push(format!(
                        "left in the source ({}), run the move again to finish:",
                        report.left.len()
                    ));
                    lines.extend(report.left.iter().map(|l| format!("  {l}")));
                    MoveOutcome {
                        moved: report.moved.len(),
                        ok: false,
                        status: format!("{summary}, then stopped at {item}"),
                        message: lines.join("\n"),
                    }
                }
            }
        }
        Err(MoveError::Refused(refusals)) => {
            let mut lines = vec![format!(
                "The move to {target} is refused, nothing was touched ({} reason(s)):",
                refusals.len()
            )];
            lines.extend(refusals.iter().map(|r| format!("  {}: {}", r.record, r.reason)));
            lines.push(
                "`mf move --force` leaves the references dangling, `--unlink` deletes the \
                 sync links; fix the rest, then move again."
                    .to_string(),
            );
            MoveOutcome {
                moved: 0,
                ok: false,
                status: format!("The move to {target} is refused: see the message log"),
                message: lines.join("\n"),
            }
        }
        Err(MoveError::Op(m)) => MoveOutcome {
            moved: 0,
            ok: false,
            status: format!("The move to {target} failed: {m}"),
            message: format!("The move to {target} failed: {m}"),
        },
    }
}

/// `move_run`: moves what `query` (IR) selects in `repo` to `target`, landing
/// under `path` when it is not empty.
#[tauri::command]
pub async fn move_run(
    app: tauri::State<'_, Arc<App>>,
    repo: String,
    target: String,
    target_name: String,
    query: serde_json::Value,
    path: Option<String>,
) -> Result<MoveOutcome, String> {
    let source = Uuid::parse_str(&repo).map_err(|_| format!("invalid repository uuid {repo}"))?;
    let target_uuid =
        Uuid::parse_str(&target).map_err(|_| format!("invalid repository uuid {target}"))?;
    let req = MoveRequest {
        source,
        target: target_uuid,
        query,
        dest: path.filter(|p| !p.trim().is_empty()).map(|p| TreePath::from(p.trim())),
        force: false,
        unlink: false,
    };
    let base = app.daemon.base_url();
    tokio::task::spawn_blocking(move || {
        outcome(moving::move_records(&BlockingClient::new(base), &req), &target_name)
    })
    .await
    .map_err(|e| format!("move task panicked: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use metafolder_core::moving::Refusal;

    #[test]
    fn a_refusal_lists_every_record_and_says_what_mf_would_override() {
        let refusals = vec![
            Refusal { record: "/a.jpg".into(), reason: "already exists in the target".into() },
            Refusal { record: "/b.jpg".into(), reason: "references x".into() },
        ];
        let out = outcome(Err(MoveError::Refused(refusals)), "archive");
        assert!(!out.ok);
        assert_eq!(out.moved, 0);
        assert!(out.message.contains("/a.jpg: already exists") && out.message.contains("/b.jpg"));
        assert!(out.message.contains("--force") && out.message.contains("--unlink"));
        assert!(out.status.contains("refused"));
    }

    #[test]
    fn a_stopped_run_says_what_is_left() {
        let report = MoveReport {
            moved: vec!["/a.jpg".into()],
            records: 1,
            stopped: Some(("/b.jpg".into(), "disk full".into())),
            left: vec!["/b.jpg".into(), "/c.jpg".into()],
            warnings: vec![],
        };
        let out = outcome(Ok(report), "archive");
        assert!(!out.ok);
        assert_eq!(out.moved, 1);
        assert!(out.message.contains("stopped at /b.jpg: disk full"));
        assert!(out.message.contains("  /c.jpg"));
    }

    #[test]
    fn a_complete_run_lists_what_moved() {
        let report =
            MoveReport { moved: vec!["/a.jpg".into()], records: 3, ..MoveReport::default() };
        let out = outcome(Ok(report), "archive");
        assert!(out.ok);
        assert!(out.message.contains("moved to archive: /a.jpg"));
        assert_eq!(out.status, "1 item(s), 3 record(s) moved to archive");
    }
}
