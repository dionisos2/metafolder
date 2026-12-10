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

// ── mf media reencode -q / -i: records re-encoded beside their files ───────

use super::moving::{field_of, set_field, tracked_file};

/// A repository holding the clip at `rel`, recorded; returns (repo, root, uuid).
fn repo_with_clip(prefix: &str, rel: &str) -> Option<(String, TempDir, String)> {
    let scratch = temp_dir(&format!("{prefix}_src"));
    let clip = clip(&scratch)?;
    let (repo, root) = init_repo(prefix);
    let uuid = tracked_file(&repo, &root, rel, &std::fs::read(clip).unwrap());
    Some((repo, root, uuid))
}

fn reencode_records(repo: &str, cache: &std::path::Path, args: &[&str]) -> Out {
    let mut all = vec!["-u", repo, "media", "reencode", "--codec", "h264", "--height", "48"];
    all.extend_from_slice(args);
    mf_full(&all, None, &[("XDG_CACHE_HOME", cache.to_str().unwrap())], true)
}

fn values_of(repo: &str, uuid: &str, field: &str) -> Vec<String> {
    let out = mf(&["-u", repo, "metarecord", "-i", uuid, "field", "get", field]);
    out.stdout.lines().map(str::to_string).collect()
}

#[test]
fn test_reencode_records_beside_their_files_tied_both_ways() {
    let Some((repo, root, film)) = repo_with_clip("rr_basic", "films/film.webm") else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    set_field(&repo, &film, "rating:int=5");
    tracked_file(&repo, &root, "films/notes.txt", b"not a video");
    let cache = temp_dir("rr_basic_cache");

    let out = reencode_records(&repo, &cache, &["-q", "mfr_type = \"file\""]);
    assert_ok(&out);

    let made = root.join("films/film.48p.h264.mkv");
    assert_eq!(video_stream(&made), ("h264".to_string(), "48".to_string()));
    let new = mf(&["-u", &repo, "uuid", made.to_str().unwrap()]).stdout.trim().to_string();
    assert!(is_hex_uuid(&new), "the new file has its record");
    assert_eq!(field_of(&repo, &new, "rating"), serde_json::json!(5));
    assert_eq!(values_of(&repo, &new, "reencoded_from"), std::slice::from_ref(&film));
    assert_eq!(values_of(&repo, &film, "reencoded_as"), std::slice::from_ref(&new));
    assert!(!root.join("films/notes.48p.h264.mkv").exists(), "only videos");
    let left: Vec<_> = walk(&cache);
    assert!(left.is_empty(), "nothing left in the cache: {left:?}");

    // Again: neither the original, which has its re-encoding, nor the copy.
    let out = reencode_records(&repo, &cache, &["-q", "mfr_type = \"file\""]);
    assert_ok(&out);
    assert_eq!(values_of(&repo, &film, "reencoded_as"), [new]);
    assert!(out.stderr.contains("no video"), "{}", out.stderr);
}

#[test]
fn test_reencode_records_named_are_taken_even_when_already_reencoded() {
    let Some((repo, root, film)) = repo_with_clip("rr_named", "film.webm") else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    let cache = temp_dir("rr_named_cache");
    assert_ok(&reencode_records(&repo, &cache, &["-i", &film]));
    let first = values_of(&repo, &film, "reencoded_as");

    let out = mf_full(
        &["-u", &repo, "media", "reencode", "--codec", "h264", "-i", &film],
        None,
        &[("XDG_CACHE_HOME", cache.to_str().unwrap())],
        true,
    );
    assert_ok(&out);
    let second = mf(&["-u", &repo, "uuid", root.join("film.h264.mkv").to_str().unwrap()]);
    let second = second.stdout.trim().to_string();
    let all = values_of(&repo, &film, "reencoded_as");
    assert_eq!(all.len(), 2, "two re-encodings: {all:?}");
    assert!(all.contains(&first[0]) && all.contains(&second));
    // The copy does not claim the original's other re-encoding.
    assert_eq!(values_of(&repo, &second, "reencoded_as"), Vec::<String>::new());
}

#[test]
fn test_reencode_records_reports_a_taken_name_and_goes_on() {
    let Some((repo, root, film)) = repo_with_clip("rr_taken", "a.webm") else {
        eprintln!("skipping: ffmpeg or the sandbox is not available");
        return;
    };
    let other = tracked_file(&repo, &root, "b.webm", &std::fs::read(root.join("a.webm")).unwrap());
    std::fs::write(root.join("a.48p.h264.mkv"), b"mine").unwrap();
    let cache = temp_dir("rr_taken_cache");

    let out = reencode_records(&repo, &cache, &["-q", "mfr_type = \"file\""]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("a.48p.h264.mkv already exists"), "{}", out.stderr);
    assert_eq!(std::fs::read(root.join("a.48p.h264.mkv")).unwrap(), b"mine");
    assert_eq!(values_of(&repo, &film, "reencoded_as"), Vec::<String>::new());
    assert_eq!(values_of(&repo, &other, "reencoded_as").len(), 1, "the next one went on");
}

/// Every file under `dir`, recursively.
fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
