use super::*;

// ── mf media reencode: a video re-encoded by a sandboxed ffmpeg ─────────────
// (doc "Re-encoding a video")

/// A one-second test clip made by ffmpeg, or `None` when this machine cannot
/// run the re-encoding at all (no ffmpeg, no sandbox).
fn clip(dir: &std::path::Path) -> Option<PathBuf> {
    let path = dir.join("clip.webm");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=duration=1:size=128x96:rate=10"])
        .args(["-c:v", "libvpx-vp9", "-b:v", "100k"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    let sandbox = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success());
    (made && sandbox).then_some(path)
}

/// `(codec, height)` of the first video stream of `path`.
fn video_stream(path: &std::path::Path) -> (String, String) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=codec_name,height", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (codec, height) = text.split_once(',').unwrap_or((&text, ""));
    (codec.to_string(), height.to_string())
}

#[test]
fn test_reencode_makes_the_codec_and_height_asked() {
    let dir = temp_dir("reencode_basic");
    let Some(input) = clip(&dir) else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    let output = dir.join("clip.48.h264.mkv");
    let out = mf_full(
        &["media", "reencode", input.to_str().unwrap(), "--codec", "h264", "--height", "48"],
        None,
        &[],
        false,
    );
    assert_eq!(out.code, 2, "--out is required: {}", out.stderr);

    let out = mf_full(
        &[
            "media",
            "reencode",
            input.to_str().unwrap(),
            "--codec",
            "h264",
            "--height",
            "48",
            "--out",
            output.to_str().unwrap(),
        ],
        None,
        &[],
        false,
    );
    assert_ok(&out);
    assert_eq!(video_stream(&output), ("h264".to_string(), "48".to_string()));
    assert!(input.exists(), "the input stays");
    // Nothing but the input, the output and nothing of the sandbox's left.
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

#[test]
fn test_reencode_refuses_to_overwrite() {
    let dir = temp_dir("reencode_taken");
    let Some(input) = clip(&dir) else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    let output = dir.join("taken.mkv");
    std::fs::write(&output, b"mine").unwrap();
    let out = mf_full(
        &["media", "reencode", input.to_str().unwrap(), "--out", output.to_str().unwrap()],
        None,
        &[],
        false,
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(std::fs::read(&output).unwrap(), b"mine");
}

#[test]
fn test_reencode_reports_its_progress_on_request() {
    let dir = temp_dir("reencode_progress");
    let Some(input) = clip(&dir) else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    let output = dir.join("clip.mkv");
    let out = mf_full(
        &[
            "media",
            "reencode",
            input.to_str().unwrap(),
            "--codec",
            "h264",
            "--out",
            output.to_str().unwrap(),
            "--progress",
        ],
        None,
        &[],
        false,
    );
    assert_ok(&out);
    let last = out.stdout.lines().rfind(|l| l.starts_with("progress "));
    assert!(last.is_some(), "progress lines on stdout: {}", out.stdout);
    let (done, total) = last.unwrap()["progress ".len()..].split_once('/').expect("done/total");
    assert!(done.parse::<f64>().unwrap() > 0.0 && total.parse::<f64>().unwrap() > 0.0);
}

#[test]
fn test_reencode_takes_paths_relative_to_where_it_runs() {
    let dir = temp_dir("reencode_relative");
    let Some(_input) = clip(&dir) else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    std::fs::create_dir(dir.join("out")).unwrap();
    // From elsewhere than the sandbox's working directory, which is `/`.
    let out = Command::new(env!("CARGO_BIN_EXE_mf"))
        .current_dir(&dir)
        .args(["media", "reencode", "clip.webm", "--codec", "h264", "--out", "out/clip.mkv"])
        .env("XDG_CONFIG_HOME", config_xdg())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(video_stream(&dir.join("out/clip.mkv")).0, "h264");
}
