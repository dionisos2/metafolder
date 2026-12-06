//! Volumes plugged into a folder of a repository and unplugged again, the
//! same tests on every platform (doc "Mount points", doc "Mount point
//! detection"): a plugged volume is recorded as a mount point and its content
//! tracked; unplugged, its records are frozen, never orphaned; plugged back,
//! what changed while it was away is found; and the watcher follows what
//! changes on it.
//!
//! Real volumes (`common::volume`): a tmpfs in a user namespace on Linux, a
//! virtual disk on Windows. Where none can be made, each test skips, saying
//! so. The notify source, the one every platform has. `watch_mounts.rs` holds
//! what only Linux's mount table and broker do.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use axum::Router;

mod common;
use common::journey::{
    journey_repo, orphan_count, reconcile, reconcile_agrees, request, settle_on, tracked_paths,
};
use common::volume::Volume;
use common::Regime;

/// Runs `scenario` where volumes can be made (on Linux, inside a user
/// namespace of its own).
fn run<F: Future<Output = ()>>(test: &str, scenario: fn() -> F) {
    if !common::volume::available(test) {
        return;
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(scenario());
}

/// Linux's mount table is read at most once a second (`mount::table`): what
/// the daemon says right after a mount change can be a second old.
async fn mount_table_read_again() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

/// The declared mount points, `(path, state)`.
async fn mounts(app: &Router, repo: &str) -> Vec<(String, String)> {
    let (_, body) = request(app, "GET", &format!("/repos/{repo}/mounts"), None).await;
    let list = body["mounts"].as_array().unwrap_or_else(|| panic!("mounts: {body}"));
    list.iter()
        .map(|m| {
            let path = m["path"].as_str().unwrap_or("?").to_string();
            (path, m["state"].as_str().unwrap_or("?").to_string())
        })
        .collect()
}

/// What the orphan scan reports, by path.
async fn orphans_scanned(app: &Router, repo: &str) -> Vec<String> {
    let (_, body) = request(app, "POST", &format!("/repos/{repo}/orphans/scan"), None).await;
    body["orphans"]
        .as_array()
        .unwrap_or_else(|| panic!("orphan scan: {body}"))
        .iter()
        .map(|o| o["stale_path"].as_str().map_or_else(|| o.to_string(), str::to_string))
        .collect()
}

fn sorted(paths: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
    out.sort();
    out
}

fn write(path: impl AsRef<Path>, content: &[u8]) {
    std::fs::write(path.as_ref(), content)
        .unwrap_or_else(|e| panic!("write {}: {e}", path.as_ref().display()));
}

/// A repository with `docs/a.txt` and an empty folder `usb`, then a volume
/// holding `album/b.jpg` and `photo.jpg` — besides what its filesystem put
/// there ([`Volume::own`]) — plugged in at `usb` and found by a reconcile.
async fn plugged() -> (Router, String, common::TempDir, Volume) {
    let (app, repo, root) = journey_repo("volume", Regime::Inotify).await;
    std::fs::create_dir(root.join("docs")).unwrap();
    write(root.join("docs/a.txt"), b"a");
    std::fs::create_dir(root.join("usb")).unwrap();
    settle_on(&app, &repo, &["", "docs", "docs/a.txt", "usb"]).await;

    let volume = Volume::new("photos");
    std::fs::create_dir(volume.outside().join("album")).unwrap();
    write(volume.outside().join("album/b.jpg"), b"b");
    write(volume.outside().join("photo.jpg"), b"p");
    volume.plug(&root.join("usb"));
    mount_table_read_again().await;

    // Plugging a volume in starts nothing (doc "Offline subtrees"): what it
    // holds is found by a reconcile, which records the mount point.
    let result = reconcile(&app, &repo, "the volume plugged in").await;
    assert_eq!(result["created"], 3 + volume.own().len(), "{result}");
    (app, repo, root, volume)
}

/// Each scenario as a test, `volume::<name>` in the binary.
macro_rules! on_a_volume {
    ($($name:ident),* $(,)?) => {
        mod volume {
            $(
                #[test]
                fn $name() {
                    super::run(concat!("volume::", stringify!($name)), super::$name)
                }
            )*
        }
    };
}

on_a_volume!(
    a_plugged_volume_is_a_mount_point_and_its_content_is_tracked,
    an_unplugged_volume_is_frozen,
    a_volume_plugged_back_is_online_and_what_changed_away_is_found,
    another_volume_plugged_in_its_place_is_not_taken_for_it,
    the_watcher_follows_what_changes_on_a_plugged_volume,
);

const PLUGGED: [&str; 7] =
    ["", "docs", "docs/a.txt", "usb", "usb/album", "usb/album/b.jpg", "usb/photo.jpg"];

/// `paths` and what the volume's filesystem put in it, under `usb`, sorted.
fn with_own(volume: &Volume, paths: &[&str]) -> Vec<String> {
    let own: Vec<String> = volume.own().iter().map(|p| format!("usb/{p}")).collect();
    let mut all: Vec<&str> = paths.to_vec();
    all.extend(own.iter().map(String::as_str));
    sorted(&all)
}

// ── Plugged in ────────────────────────────────────────────────────────────────

async fn a_plugged_volume_is_a_mount_point_and_its_content_is_tracked() {
    let (app, repo, root, volume) = plugged().await;
    assert_eq!(tracked_paths(&app, &repo).await, with_own(&volume, &PLUGGED));
    assert_eq!(mounts(&app, &repo).await, [("/usb".to_string(), "online".to_string())]);
    reconcile_agrees(&app, &repo, "the volume plugged in").await;
    volume.unplug(&root.join("usb"));
}

// ── Unplugged ─────────────────────────────────────────────────────────────────

async fn an_unplugged_volume_is_frozen() {
    let (app, repo, root, volume) = plugged().await;
    volume.unplug(&root.join("usb"));
    mount_table_read_again().await;
    assert_eq!(mounts(&app, &repo).await, [("/usb".to_string(), "offline".to_string())]);

    // Nothing removed, nothing orphaned.
    reconcile_agrees(&app, &repo, "the volume unplugged").await;
    assert_eq!(tracked_paths(&app, &repo).await, with_own(&volume, &PLUGGED));
    assert_eq!(orphan_count(&app, &repo).await, 0);
    assert_eq!(orphans_scanned(&app, &repo).await, Vec::<String>::new());

    // The empty folder it leaves is frozen too: what is written there is not
    // the volume's, and neither the watcher nor a reconcile takes it.
    write(root.join("usb/beneath.txt"), b"x");
    write(root.join("docs/c.txt"), b"c");
    let mut away = PLUGGED.to_vec();
    away.push("docs/c.txt");
    let away = with_own(&volume, &away);
    let away: Vec<&str> = away.iter().map(String::as_str).collect();
    settle_on(&app, &repo, &away).await;
    reconcile_agrees(&app, &repo, "work while the volume is away").await;
    assert_eq!(tracked_paths(&app, &repo).await, sorted(&away));
}

// ── Plugged back ──────────────────────────────────────────────────────────────

async fn a_volume_plugged_back_is_online_and_what_changed_away_is_found() {
    let (app, repo, root, volume) = plugged().await;
    volume.unplug(&root.join("usb"));
    mount_table_read_again().await;
    // Used elsewhere meanwhile.
    write(volume.outside().join("away.jpg"), b"w");

    volume.plug(&root.join("usb"));
    mount_table_read_again().await;
    assert_eq!(mounts(&app, &repo).await, [("/usb".to_string(), "online".to_string())]);
    let result = reconcile(&app, &repo, "the volume plugged back").await;
    assert_eq!(result["created"], 1, "what was written while away: {result}");
    let mut back = PLUGGED.to_vec();
    back.push("usb/away.jpg");
    assert_eq!(tracked_paths(&app, &repo).await, with_own(&volume, &back));
    assert_eq!(orphan_count(&app, &repo).await, 0);
    volume.unplug(&root.join("usb"));
}

async fn another_volume_plugged_in_its_place_is_not_taken_for_it() {
    let (app, repo, root, volume) = plugged().await;
    volume.unplug(&root.join("usb"));
    let other = Volume::new("other");
    other.plug(&root.join("usb"));
    mount_table_read_again().await;
    assert_eq!(mounts(&app, &repo).await, [("/usb".to_string(), "mismatch".to_string())]);
    other.unplug(&root.join("usb"));
}

// ── Watched ───────────────────────────────────────────────────────────────────

async fn the_watcher_follows_what_changes_on_a_plugged_volume() {
    let (app, repo, root, volume) = plugged().await;
    write(root.join("usb/new.jpg"), b"n");
    std::fs::rename(root.join("usb/photo.jpg"), root.join("usb/album/photo.jpg")).unwrap();
    std::fs::remove_file(root.join("usb/album/b.jpg")).unwrap();
    let after =
        ["", "docs", "docs/a.txt", "usb", "usb/album", "usb/album/photo.jpg", "usb/new.jpg"];
    let after = with_own(&volume, &after);
    let after: Vec<&str> = after.iter().map(String::as_str).collect();
    settle_on(&app, &repo, &after).await;
    reconcile_agrees(&app, &repo, "work on the volume").await;
    assert_eq!(orphan_count(&app, &repo).await, 1, "the one file deleted");
    volume.unplug(&root.join("usb"));
}
