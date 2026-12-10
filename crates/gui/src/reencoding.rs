//! `media:reencode` (doc "Re-encoding a video"): the GUI's way to re-encode
//! the videos it plays badly. The work is shared with `mf media reencode -i/-q`
//! ([`metafolder_core::reencode::reencode_videos`]); this module runs it on a
//! blocking thread, reports its progress to the shell's job (an event per
//! step), stops it when the job is stopped, and phrases the outcome.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use metafolder_core::reencode::{self, Codec, RunReport, Target, Video};

use crate::blocking_client::BlockingClient;
use crate::commands::App;
use metafolder_core::sync::MutexExt;

/// The progress of a run, for the shell's job: `{ "job", "index", "count",
/// "path", "seconds", "total" }`.
pub const REENCODE_PROGRESS: &str = "reencode-progress";

/// What the command reports back to the shell.
#[derive(Debug, Clone, Serialize)]
pub struct ReencodeOutcome {
    /// How many videos were re-encoded.
    pub placed: usize,
    /// Whether every video asked was: none failed, the run was not stopped.
    pub ok: bool,
    /// The status-bar line.
    pub status: String,
    /// The message-log text: what was made, what failed and why.
    pub message: String,
}

/// The outcome of a run as the shell shows it.
pub fn outcome(report: &RunReport, asked: usize, target: Target) -> ReencodeOutcome {
    let mut lines: Vec<String> = report
        .placed
        .iter()
        .map(|p| {
            let by = if p.outcome.by_card { "the graphics card" } else { "the processor" };
            format!("re-encoded: {} (by {by})", p.path.display())
        })
        .collect();
    lines.extend(report.placed.iter().filter_map(|p| {
        p.outcome.card_failure.as_ref().map(|why| {
            format!("{}: the graphics card could not encode it: {why}", p.path.display())
        })
    }));
    lines.extend(
        report
            .failed
            .iter()
            .map(|(path, why)| format!("not re-encoded: {}: {why}", path.display())),
    );
    let done = report.placed.len();
    let what = match target.height {
        Some(h) => format!("{} {h}p", target.codec.name()),
        None => target.codec.name().to_string(),
    };
    let mut status = format!("{done} of {asked} video(s) re-encoded in {what}");
    if report.stopped {
        status.push_str(", stopped");
        lines.push(format!(
            "stopped: {} video(s) left as they were",
            asked - done - report.failed.len()
        ));
    }
    if !report.failed.is_empty() {
        status.push_str(&format!(", {} failed: see the message log", report.failed.len()));
    }
    ReencodeOutcome {
        placed: done,
        ok: report.failed.is_empty() && !report.stopped,
        status,
        message: lines.join("\n"),
    }
}

/// The codec a `media:reencode` argument names.
pub fn codec(name: &str) -> Option<Codec> {
    match name {
        "hevc" => Some(Codec::Hevc),
        "h264" => Some(Codec::H264),
        "vp9" => Some(Codec::Vp9),
        _ => None,
    }
}

/// The height a `media:reencode` size names: `keep`, or `1080p`/`1080`.
pub fn height(size: &str) -> Result<Option<u32>, String> {
    let size = size.trim();
    if size.is_empty() || size == "keep" {
        return Ok(None);
    }
    size.trim_end_matches('p')
        .parse::<u32>()
        .ok()
        .filter(|h| (16..=8640).contains(h))
        .map(Some)
        .ok_or_else(|| format!("unknown size \"{size}\" (expected keep, 2160p, 1080p, 720p, 480p)"))
}

/// The stop flags of the runs in progress, by job.
fn stops() -> &'static Mutex<HashMap<u64, Arc<AtomicBool>>> {
    static STOPS: OnceLock<Mutex<HashMap<u64, Arc<AtomicBool>>>> = OnceLock::new();
    STOPS.get_or_init(Default::default)
}

/// `media_reencode_stop`: stops the run of `job`; false when there is none.
#[tauri::command]
pub fn media_reencode_stop(job: u64) -> bool {
    match stops().lock_recover().get(&job) {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// `media_reencode`: re-encodes the videos `query` (IR) selects in `repo` —
/// with `all` false, only those the GUI would play badly and neither already
/// re-encoded nor re-encodings. `named` says the query names the records
/// themselves (the checked ones, the one shown): then those already
/// re-encoded are taken as well, as `mf media reencode -i` does.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn media_reencode(
    app: tauri::State<'_, Arc<App>>,
    repo: String,
    query: Value,
    named: bool,
    all: bool,
    codec_name: String,
    size: String,
    job: u64,
) -> Result<ReencodeOutcome, String> {
    let repo = Uuid::parse_str(&repo).map_err(|_| format!("invalid repository uuid {repo}"))?;
    let codec = codec(&codec_name)
        .ok_or_else(|| format!("unknown codec \"{codec_name}\" (expected hevc, h264 or vp9)"))?;
    let target = Target { codec, height: height(&size)? };
    let base = app.daemon.base_url();
    let gui = app.gui.clone();
    let stop = Arc::new(AtomicBool::new(false));
    stops().lock_recover().insert(job, stop.clone());
    let result = tokio::task::spawn_blocking(move || -> Result<Option<ReencodeOutcome>, String> {
        let client = BlockingClient::new(base);
        let mut videos = reencode::videos(&client, repo, &query, !named)?;
        if !all {
            let root =
                metafolder_core::moving::repo_root(&client, repo).map_err(|e| e.to_string())?;
            videos.retain(|v: &Video| {
                metafolder_core::fsentry::join_tree(&root, &v.path)
                    .map(|file| crate::media_support::probe_file(&file).slow.is_some())
                    .unwrap_or(false)
            });
        }
        if videos.is_empty() {
            return Ok(None);
        }
        let count = videos.len();
        let mut progress = |step: reencode::Step| {
            gui.notify(
                REENCODE_PROGRESS,
                json!({
                    "job": job,
                    "index": step.index,
                    "count": count,
                    "path": step.video.path.display(),
                    "seconds": step.seconds,
                    "total": step.total,
                }),
            );
        };
        let run =
            reencode::reencode_videos(&client, repo, &videos, target, true, &mut progress, &stop)?;
        Ok(Some(outcome(&run, count, target)))
    })
    .await
    .map_err(|e| format!("re-encoding task panicked: {e}"));
    stops().lock_recover().remove(&job);
    match result?? {
        Some(out) => Ok(out),
        None => Ok(ReencodeOutcome {
            placed: 0,
            ok: true,
            status: if all {
                "no video to re-encode".into()
            } else {
                "no video the GUI plays badly to re-encode".into()
            },
            message: String::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metafolder_core::reencode::{Outcome, Placed};

    fn placed(path: &str, by_card: bool) -> Placed {
        Placed {
            uuid: Uuid::nil(),
            path: path.into(),
            outcome: Outcome { by_card, card_failure: None },
        }
    }

    const HEVC_1080: Target = Target { codec: Codec::Hevc, height: Some(1080) };

    #[test]
    fn a_complete_run_lists_what_was_made() {
        let report =
            RunReport { placed: vec![placed("/a.1080p.hevc.mkv", true)], ..Default::default() };
        let out = outcome(&report, 1, HEVC_1080);
        assert!(out.ok);
        assert_eq!(out.placed, 1);
        assert_eq!(out.status, "1 of 1 video(s) re-encoded in hevc 1080p");
        assert_eq!(out.message, "re-encoded: /a.1080p.hevc.mkv (by the graphics card)");
    }

    #[test]
    fn failures_and_a_stop_are_told() {
        let report = RunReport {
            placed: vec![placed("/a.hevc.mkv", false)],
            failed: vec![("/b.webm".into(), "/b.hevc.mkv already exists".into())],
            stopped: true,
        };
        let target = Target { codec: Codec::Hevc, height: None };
        let out = outcome(&report, 4, target);
        assert!(!out.ok);
        assert_eq!(
            out.status,
            "1 of 4 video(s) re-encoded in hevc, stopped, 1 failed: see the message log"
        );
        assert!(out.message.contains("re-encoded: /a.hevc.mkv (by the processor)"));
        assert!(out.message.contains("not re-encoded: /b.webm: /b.hevc.mkv already exists"));
        assert!(out.message.contains("stopped: 2 video(s) left as they were"));
    }

    #[test]
    fn sizes_and_codecs_are_read() {
        assert_eq!(height("keep"), Ok(None));
        assert_eq!(height(""), Ok(None));
        assert_eq!(height("1080p"), Ok(Some(1080)));
        assert_eq!(height("720"), Ok(Some(720)));
        assert!(height("big").is_err());
        assert!(height("0").is_err());
        assert_eq!(codec("vp9"), Some(Codec::Vp9));
        assert_eq!(codec("av1"), None);
    }

    #[test]
    fn stopping_an_unknown_job_says_so() {
        assert!(!media_reencode_stop(u64::MAX));
        let flag = Arc::new(AtomicBool::new(false));
        stops().lock_recover().insert(u64::MAX - 1, flag.clone());
        assert!(media_reencode_stop(u64::MAX - 1));
        assert!(flag.load(Ordering::Relaxed));
        stops().lock_recover().remove(&(u64::MAX - 1));
    }
}
