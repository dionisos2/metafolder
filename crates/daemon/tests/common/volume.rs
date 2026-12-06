//! A volume to plug into a folder of a repository and unplug again, the same
//! way on every platform the tests run on (doc "Mount points"): a drive kept
//! mounted outside the repository — its content reachable there at all times —
//! and mounted in the repository's folder as well while it is plugged in.
//!
//! - Linux: a tmpfs, bound into the folder; needs a user namespace of its own
//!   ([`available`] runs the test again in one).
//! - Windows: a small virtual disk (VHD) made by `diskpart`, its volume
//!   mounted in the folder by `mountvol`; needs an elevated process, which the
//!   CI's runner is.
//! - macOS: not yet (the port to macOS is set aside): the tests skip, saying so.

use std::path::{Path, PathBuf};

use super::TempDir;

/// Whether the test `test` (its name in the binary) can make volumes here.
/// On Linux, `false` outside the user namespace, after running the test
/// again inside one ([`super::in_userns`]); elsewhere, `false` with a SKIP
/// where volumes cannot be made.
pub fn available(test: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        super::in_userns(test)
    }
    #[cfg(windows)]
    {
        // `net session` answers only to an elevated process.
        let elevated = std::process::Command::new("net")
            .arg("session")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !elevated {
            eprintln!("SKIP {test}: making a volume needs an elevated process");
        }
        elevated
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        eprintln!("SKIP {test}: volumes are not made on this platform yet");
        false
    }
}

/// One volume, holding only what its filesystem puts in a new one
/// ([`Volume::own`]); unmounted everywhere when dropped.
pub struct Volume {
    /// Where the volume stays mounted, outside any repository.
    outside: PathBuf,
    /// What the filesystem put in it when it was made.
    own: Vec<String>,
    #[cfg(windows)]
    vhd: PathBuf,
    /// `\\?\Volume{…}\`: what `mountvol` mounts.
    #[cfg(windows)]
    name: String,
    /// Holds the volume's files; removed after the volume is unmounted.
    _dir: TempDir,
}

impl Volume {
    /// A new, empty volume. Only where [`available`] said so.
    pub fn new(label: &str) -> Self {
        let dir = TempDir::new(&format!("volume_{label}"));
        let outside = dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        #[cfg(target_os = "linux")]
        {
            // Named by its label: a tmpfs's identity is its source (doc
            // "mfr_mount"), so two volumes are told apart.
            let source = format!("mf-{label}");
            run("mount", &["-t".as_ref(), "tmpfs".as_ref(), source.as_ref(), outside.as_os_str()]);
            let own = entries(&outside);
            Self { outside, own, _dir: dir }
        }
        #[cfg(windows)]
        {
            let vhd = dir.join("volume.vhdx");
            diskpart(&format!(
                "create vdisk file=\"{vhd}\" maximum=32 type=expandable\n\
                 select vdisk file=\"{vhd}\"\n\
                 attach vdisk\n\
                 convert mbr\n\
                 create partition primary\n\
                 format fs=ntfs quick label=mf\n\
                 assign mount=\"{outside}\"\n",
                vhd = vhd.display(),
                outside = outside.display(),
            ));
            let out = std::process::Command::new("mountvol")
                .arg(&outside)
                .arg("/L")
                .output()
                .expect("mountvol");
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert!(name.starts_with(r"\\?\Volume{"), "the volume's name: {name:?}");
            let own = entries(&outside);
            Self { outside, own, vhd, name, _dir: dir }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (outside, dir);
            unreachable!("no volume here: `available` said so")
        }
    }

    /// What the filesystem put in the volume when it was made, as paths
    /// relative to its root, `/`-separated, the readable ones: nothing on a
    /// tmpfs, `System Volume Information` on NTFS. A repository tracks them as
    /// any other entry.
    pub fn own(&self) -> &[String] {
        &self.own
    }

    /// Where the volume's content is reached while it is not plugged in.
    pub fn outside(&self) -> &Path {
        &self.outside
    }

    /// Mounts the volume in the folder `at`, which exists (and, on Windows,
    /// is empty: NTFS mounts a volume in an empty folder only).
    pub fn plug(&self, at: &Path) {
        #[cfg(target_os = "linux")]
        run("mount", &["--bind".as_ref(), self.outside.as_os_str(), at.as_os_str()]);
        #[cfg(windows)]
        run("mountvol", &[at.as_os_str(), self.name.as_ref()]);
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = at;
    }

    /// Unmounts the volume from `at`, which stays, an empty folder.
    pub fn unplug(&self, at: &Path) {
        #[cfg(target_os = "linux")]
        run("umount", &[at.as_os_str()]);
        #[cfg(windows)]
        {
            run("mountvol", &[at.as_os_str(), "/D".as_ref()]);
            // The folder is the mount point's: kept, or made again.
            let _ = std::fs::create_dir(at);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = at;
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("umount").arg(&self.outside).status();
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("mountvol").arg(&self.outside).arg("/D").status();
            let script =
                format!("select vdisk file=\"{vhd}\"\ndetach vdisk\n", vhd = self.vhd.display());
            let _ = try_diskpart(&script);
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn run(program: &str, args: &[&std::ffi::OsStr]) {
    let out = std::process::Command::new(program).args(args).output().expect(program);
    assert!(
        out.status.success(),
        "{program} {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Runs a `diskpart` script, panicking with its output if it fails.
#[cfg(windows)]
fn diskpart(script: &str) {
    if let Err(output) = try_diskpart(script) {
        panic!("diskpart failed:\n{script}\n{output}");
    }
}

#[cfg(windows)]
fn try_diskpart(script: &str) -> Result<(), String> {
    let file = TempDir::new("diskpart");
    let path = file.join("script.txt");
    std::fs::write(&path, script).unwrap();
    let out = std::process::Command::new("diskpart")
        .arg("/s")
        .arg(&path)
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    out.status.success().then_some(()).ok_or(text)
}

/// Every entry beneath `dir` that can be read, relative and `/`-separated; a
/// folder that cannot be listed is an entry with nothing beneath it.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn entries(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, relative)) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&path) else { continue };
        for entry in listing.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if relative.is_empty() { name } else { format!("{relative}/{name}") };
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push((entry.path(), child.clone()));
            }
            found.push(child);
        }
    }
    found.sort();
    found
}
