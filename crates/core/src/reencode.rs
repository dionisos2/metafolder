//! Re-encoding a video, by `ffmpeg` in the helper sandbox (doc "Re-encoding a
//! video") — what `mf media reencode` runs.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::sandbox::{Limits, Scratch, Spec};

/// The codec of the re-encoded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    H264,
    Vp9,
}

/// What to make of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub codec: Codec,
    /// The new height in pixels, the width following; `None` keeps the size.
    pub height: Option<u32>,
}

impl Codec {
    /// Its encoder on the graphics card (VA-API), and the quality asked of it.
    fn card_encoder(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Codec::Hevc => ("hevc_vaapi", &["-rc_mode", "CQP", "-global_quality", "25"]),
            Codec::H264 => ("h264_vaapi", &["-rc_mode", "CQP", "-global_quality", "23"]),
            Codec::Vp9 => ("vp9_vaapi", &["-rc_mode", "CQP", "-global_quality", "100"]),
        }
    }

    /// Its encoder on the processor, and the quality asked of it: a constant
    /// quality, and a speed that keeps a 4K film within hours.
    fn processor_encoder(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Codec::Hevc => ("libx265", &["-crf", "24", "-preset", "fast"]),
            Codec::H264 => ("libx264", &["-crf", "21", "-preset", "fast"]),
            Codec::Vp9 => (
                "libvpx-vp9",
                &["-crf", "33", "-b:v", "0", "-row-mt", "1", "-deadline", "good", "-cpu-used", "4"],
            ),
        }
    }

    /// The name `mf media reencode --codec` takes, and a file suffix.
    pub fn name(self) -> &'static str {
        match self {
            Codec::Hevc => "hevc",
            Codec::H264 => "h264",
            Codec::Vp9 => "vp9",
        }
    }
}

/// The `ffmpeg` arguments re-encoding `input` into `output`: by the graphics
/// card through VA-API when `render_node` names one, by the processor otherwise.
/// The first video stream is re-encoded; the sound and the subtitles are copied
/// as they are; an existing `output` is never overwritten.
pub fn ffmpeg_args(
    input: &Path,
    output: &Path,
    target: Target,
    render_node: Option<&Path>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |a: &str| args.push(OsString::from(a));
    for a in ["-hide_banner", "-nostdin", "-n", "-loglevel", "error"] {
        push(a);
    }
    let mut filters: Vec<String> = Vec::new();
    if let Some(h) = target.height {
        filters.push(format!("scale=-2:{h}"));
    }
    let (encoder, quality) = match render_node {
        Some(node) => {
            args.push("-vaapi_device".into());
            args.push(node.into());
            // Decoded (and scaled) by the processor, encoded by the card: the
            // frames are uploaded to it in the format its encoders take.
            filters.push("format=nv12".into());
            filters.push("hwupload".into());
            target.codec.card_encoder()
        }
        None => target.codec.processor_encoder(),
    };
    args.push("-i".into());
    args.push(input.into());
    for a in ["-map", "0:v:0", "-map", "0:a?", "-map", "0:s?"] {
        args.push(a.into());
    }
    if !filters.is_empty() {
        args.push("-vf".into());
        args.push(filters.join(",").into());
    }
    args.push("-c:v".into());
    args.push(encoder.into());
    args.extend(quality.iter().map(OsString::from));
    if render_node.is_none() {
        // 8 bits, 4:2:0: what every graphics card decodes.
        args.extend(["-pix_fmt", "yuv420p"].map(OsString::from));
    }
    args.extend(
        ["-c:a", "copy", "-c:s", "copy", "-progress", "pipe:1", "-nostats"].map(OsString::from),
    );
    args.push(output.into());
    args
}

/// The position `ffmpeg -progress` reports in one of its lines, in seconds.
pub fn progress_seconds(line: &str) -> Option<f64> {
    let micros: f64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    Some(micros / 1_000_000.0)
}

/// How a re-encoding went.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// Whether the graphics card encoded it.
    pub by_card: bool,
    /// Why the card did not, when it was tried and failed.
    pub card_failure: Option<String>,
}

/// The first render node of a graphics card, `/dev/dri/renderD128` usually.
pub fn render_node() -> Option<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// The duration of `input` in seconds, asked of a sandboxed `ffprobe`; `None`
/// when it cannot say.
pub fn duration(input: &Path) -> Option<f64> {
    let args = ["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"];
    let spec = Spec::new("ffprobe").args(args.map(OsString::from)).arg(input).read_only(input);
    let cmd = crate::sandbox::command(&spec)?;
    let out = crate::proc::run_with_timeout(cmd, std::time::Duration::from_secs(30))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<f64>().ok().filter(|d| d.is_finite() && *d > 0.0)
}

/// What a re-encoding may consume: no bound on time — a film takes hours —
/// but on memory, and on the bytes it writes, a few times the input.
fn limits(input_len: u64) -> Limits {
    Limits {
        address_space: 8 * 1024 * 1024 * 1024,
        cpu_seconds: u64::MAX,
        file_size: input_len.saturating_mul(4).saturating_add(1024 * 1024 * 1024),
    }
}

/// Re-encodes `input` into `output`, which must not exist, by `ffmpeg` in the
/// helper sandbox: it sees `input` read-only and writes into a scratch
/// directory beside `output`, the only place it may. The graphics card is
/// tried first when `try_card` and one is there; failing, the processor does
/// it. `progress` is called with each position `ffmpeg` reports, in seconds.
pub fn reencode(
    input: &Path,
    output: &Path,
    target: Target,
    try_card: bool,
    progress: &mut dyn FnMut(f64),
) -> Result<Outcome, String> {
    // Absolute, both: the sandbox binds them at the same paths and runs ffmpeg
    // from `/`, where a relative `usr/a.webm` would land on its own `/usr`.
    let input =
        &crate::fsentry::canonical(input).map_err(|e| format!("{}: {e}", input.display()))?;
    let meta = std::fs::metadata(input).map_err(|e| format!("{}: {e}", input.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", input.display()));
    }
    if std::fs::symlink_metadata(output).is_ok() {
        return Err(format!("{} already exists", output.display()));
    }
    let (Some(dir), Some(name)) = (output.parent(), output.file_name()) else {
        return Err(format!("{} names no file", output.display()));
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let dir = &crate::fsentry::canonical(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let scratch = Scratch::new(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let made = scratch.dir().join(name);
    let mut outcome = Outcome::default();
    let node = if try_card { render_node() } else { None };
    if let Some(node) = node {
        match run(input, &made, target, Some(&node), meta.len(), progress) {
            Ok(()) => outcome.by_card = true,
            Err(why) => {
                let _ = std::fs::remove_file(&made);
                outcome.card_failure = Some(why);
            }
        }
    }
    if !outcome.by_card {
        run(input, &made, target, None, meta.len(), progress)?;
    }
    // What ffmpeg left must be a non-empty regular file — never a link.
    let left = std::fs::symlink_metadata(&made).is_ok_and(|m| m.is_file() && m.len() > 0);
    if !left || std::fs::rename(&made, output).is_err() {
        return Err(format!("ffmpeg left no file to put at {}", output.display()));
    }
    Ok(outcome)
}

/// One `ffmpeg` run; `Err` with the end of what it said when it fails.
fn run(
    input: &Path,
    output: &Path,
    target: Target,
    node: Option<&Path>,
    input_len: u64,
    progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let scratch = output.parent().unwrap_or(Path::new("/"));
    let mut spec = Spec::new("ffmpeg")
        .args(ffmpeg_args(input, output, target, node))
        .read_only(input)
        .read_write(scratch)
        .limits(limits(input_len));
    if node.is_some() {
        spec = spec.gpu();
    }
    let mut cmd = crate::sandbox::command(&spec).ok_or(
        "no sandbox to run ffmpeg in (bubblewrap): nothing was run, a video is never \
         decoded unconfined",
    )?;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("starting ffmpeg: {e}"))?;
    let stderr = child.stderr.take().expect("piped");
    let said = std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            tail.push(line);
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
        tail
    });
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(seconds) = progress_seconds(&line) {
                progress(seconds);
            }
        }
    }
    let status = child.wait().map_err(|e| format!("waiting for ffmpeg: {e}"))?;
    let tail = said.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg failed ({status}): {}", tail.join(" / ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2).find(|w| w[0] == flag).map(|w| w[1].as_str())
    }

    const HEVC_1080: Target = Target { codec: Codec::Hevc, height: Some(1080) };

    #[test]
    fn by_the_graphics_card_the_frames_are_uploaded_to_it() {
        let node = Path::new("/dev/dri/renderD128");
        let args = strings(ffmpeg_args(
            Path::new("/in/a.webm"),
            Path::new("/out/a.mkv"),
            HEVC_1080,
            Some(node),
        ));
        assert_eq!(after(&args, "-vaapi_device"), Some("/dev/dri/renderD128"));
        assert_eq!(after(&args, "-c:v"), Some("hevc_vaapi"));
        assert_eq!(after(&args, "-vf"), Some("scale=-2:1080,format=nv12,hwupload"));
    }

    #[test]
    fn by_the_processor_no_device_is_named() {
        let args =
            strings(ffmpeg_args(Path::new("/in/a.webm"), Path::new("/out/a.mkv"), HEVC_1080, None));
        assert!(!args.iter().any(|a| a.contains("vaapi")), "{args:?}");
        assert_eq!(after(&args, "-c:v"), Some("libx265"));
        assert_eq!(after(&args, "-vf"), Some("scale=-2:1080"));
    }

    #[test]
    fn each_codec_has_its_encoders() {
        let node = Some(Path::new("/dev/dri/renderD128"));
        for (codec, card, processor) in [
            (Codec::Hevc, "hevc_vaapi", "libx265"),
            (Codec::H264, "h264_vaapi", "libx264"),
            (Codec::Vp9, "vp9_vaapi", "libvpx-vp9"),
        ] {
            let target = Target { codec, height: None };
            let a = Path::new("/a");
            assert_eq!(after(&strings(ffmpeg_args(a, a, target, node)), "-c:v"), Some(card));
            assert_eq!(after(&strings(ffmpeg_args(a, a, target, None)), "-c:v"), Some(processor));
        }
    }

    #[test]
    fn the_size_is_kept_unless_a_height_is_given() {
        let target = Target { codec: Codec::Hevc, height: None };
        let a = Path::new("/a");
        assert_eq!(after(&strings(ffmpeg_args(a, a, target, None)), "-vf"), None);
        let node = Some(Path::new("/dev/dri/renderD128"));
        assert_eq!(
            after(&strings(ffmpeg_args(a, a, target, node)), "-vf"),
            Some("format=nv12,hwupload")
        );
    }

    #[test]
    fn the_sound_and_subtitles_are_copied_and_nothing_is_overwritten() {
        let args =
            strings(ffmpeg_args(Path::new("/in/a.webm"), Path::new("/out/a.mkv"), HEVC_1080, None));
        assert_eq!(after(&args, "-i"), Some("/in/a.webm"));
        assert_eq!(after(&args, "-c:a"), Some("copy"));
        assert_eq!(after(&args, "-c:s"), Some("copy"));
        assert!(args.contains(&"-n".to_string()), "never overwrites: {args:?}");
        assert_eq!(after(&args, "-progress"), Some("pipe:1"));
        assert_eq!(args.last().map(String::as_str), Some("/out/a.mkv"));
    }

    #[test]
    fn the_progress_is_read_from_out_time_us() {
        assert_eq!(progress_seconds("out_time_us=1500000"), Some(1.5));
        assert_eq!(progress_seconds("out_time_us=N/A"), None);
        assert_eq!(progress_seconds("frame=12"), None);
    }
}
