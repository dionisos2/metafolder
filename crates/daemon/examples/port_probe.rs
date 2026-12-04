//! Measures what the port to another system asks to see (roadmap.org, doc
//! "Platform"), on the machine it runs on — the Windows CI's runner, or here
//! for a comparison:
//!
//! * what a store costs on disk: `data.mdb`'s length and the space it
//!   takes, new, then holding a tree's records (on Windows LMDB grows the
//!   file as it fills, with no `MDB_FIXEDSIZE`);
//! * what reading an entry's identity costs: a bare `stat` of each file
//!   against the daemon's stat fields (which open each entry on Windows), and
//!   a full reconcile of the tree.
//!
//!   cargo run --release -p metafolder-daemon --example port_probe -- [dir] [files]
//!
//! `dir` (default: a new directory under the system's temporary one) is
//! created and removed; `files` defaults to 10000. Prints one line a
//! measure.

use std::path::{Path, PathBuf};
use std::time::Instant;

use metafolder_core::metarecord::Value;
use metafolder_daemon::log::Writer;
use metafolder_daemon::state::RepoState;

const SHIPPED_CONFIG: &str = include_str!("../default-config/config.toml");
const METADATA_MAP: &str = include_str!("../default-config/repo-default/metadata-map.toml");

/// The space `path` takes on its disk, which a sparse or preallocated file
/// makes differ from its length.
#[cfg(unix)]
fn allocated(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(0, |m| m.blocks() * 512)
}

/// See the other `allocated`.
#[cfg(windows)]
fn allocated(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut high = 0u32;
    // SAFETY: a NUL-terminated path and an out-parameter, both alive for the
    // call.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX {
        return 0;
    }
    (u64::from(high) << 32) | u64::from(low)
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn store_size(root: &Path, when: &str) {
    let data = root.join(".metafolder/internal/kv/data.mdb");
    let length = std::fs::metadata(&data).map_or(0, |m| m.len());
    println!("store {when:<28} length {:>10}  on disk {:>10}", mib(length), mib(allocated(&data)));
}

fn timed<T>(what: &str, files: usize, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    let ms = start.elapsed().as_secs_f64() * 1e3;
    println!("{what:<34} {ms:>10.1} ms  {:>8.2} µs a file", ms * 1e3 / files as f64);
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = args.get(1).map_or_else(
        || std::env::temp_dir().join(format!("metafolder-port-probe-{}", std::process::id())),
        PathBuf::from,
    );
    let files: usize = args.get(2).map_or(10_000, |n| n.parse().expect("a number of files"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    println!(
        "system {} {}, {files} files under {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        root.display()
    );

    // The tree: 100 files a folder.
    let mut paths = Vec::with_capacity(files);
    for i in 0..files {
        let path = root.join(format!("d{}/f{i}", i / 100));
        if i % 100 == 0 {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::write(&path, i.to_le_bytes()).unwrap();
        paths.push(path);
    }

    // The shipped configuration, as a test reads it: no setting has a default
    // in the code (doc "No runtime fallback").
    let config = root.join(".metafolder/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("metadata-map.toml"), METADATA_MAP).unwrap();
    let opened = metafolder_daemon::repo::init_repository(&root, None, None, false).unwrap();
    let settings =
        metafolder_daemon::daemon_config::parse_config(SHIPPED_CONFIG, Path::new("shipped"))
            .unwrap()
            .settings;
    let repo = RepoState::from_opened_with(opened, &settings);
    repo.load_config().unwrap();
    store_size(&root, "new");

    timed("stat (symlink_metadata)", files, || {
        for p in &paths {
            std::hint::black_box(std::fs::symlink_metadata(p).unwrap());
        }
    });
    timed("stat fields (identity included)", files, || {
        for p in &paths {
            std::hint::black_box(metafolder_daemon::fs_meta::stat_fields(p).unwrap());
        }
    });

    {
        let mut conn = repo.conn.lock().unwrap();
        let root_uuid =
            metafolder_daemon::store::Rows::child_by_bytes(&*conn, "mfr_path", None, b"")
                .unwrap()
                .unwrap();
        let mut w = Writer::begin(&mut conn, None).unwrap();
        w.set_field(root_uuid, "mf_watch", Value::Bool(true)).unwrap();
        w.commit().unwrap();
    }
    let result = timed("reconcile, creating", files, || {
        metafolder_daemon::reconcile::reconcile(&repo).unwrap()
    });
    println!("  created {}", result.created);
    store_size(&root, "holding the tree");
    timed("reconcile, nothing to do", files, || {
        metafolder_daemon::reconcile::reconcile(&repo).unwrap()
    });
    store_size(&root, "after a second reconcile");

    drop(repo);
    let _ = std::fs::remove_dir_all(&root);
}
