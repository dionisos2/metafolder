//! Running the helper subprocesses that read untrusted files — the GUI's
//! media decoders (`ffmpeg`, `gst-discoverer-1.0`, poppler), `mf media
//! reencode`'s `ffmpeg` — inside a `bwrap` (bubblewrap) sandbox (doc
//! "Sandboxing the media decoders").
//!
//! inside a `bwrap` (bubblewrap) sandbox.
//!
//! These helpers parse **untrusted input**: a thumbnail is generated, and a
//! codec probe is run, for any file that merely appears in a panel — the user
//! never opens it. Their decoders are large C libraries with a long history of
//! memory-safety bugs (libwebp/CVE-2023-4863 and friends), so a crafted file
//! is a plausible code-execution vector, and it fires *passively*, just by
//! browsing a directory. Unsandboxed, that is code execution with the user's
//! full privileges.
//!
//! Each helper therefore runs with: a syscall filter (`crate::seccomp`: no new
//! namespace, no io_uring/bpf/keyctl…), no network, no IPC/PID/user namespace
//! sharing, an empty environment, a read-only view of the system directories,
//! and **only the file being examined** bound in (read-only) — plus, for
//! `ffmpeg`, the thumbnail cache directory bound read-write, the single place
//! it may write. A compromised helper can trash the thumbnail cache and read
//! `/usr`; it cannot reach the user's files, the network, or the repositories.
//!
//! Fail closed: when `bwrap` is unavailable, [`command`] returns `None` and the
//! helper is *not run at all* (the feature degrades to a glyph) rather than run
//! unsandboxed. [`preflight`] makes that case a hard startup error anyway — the
//! WebView's own sandbox needs `bwrap` too.
//!
//! Not covered here: `shell_exec` (commands the *user* typed — deliberately
//! unsandboxed) and `gst-inspect-1.0` (reads the plugin registry, never a
//! user file).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The `bwrap` binary, resolved through `PATH`.
const BWRAP: &str = "bwrap";

/// What a sandboxed helper may run and touch. Everything not listed is
/// invisible to it.
pub struct Spec {
    /// Program name, resolved through the sandbox's `PATH`.
    pub program: &'static str,
    pub args: Vec<OsString>,
    /// Bound read-only, at the same path (the file under examination).
    pub read_only: Vec<PathBuf>,
    /// Bound read-write, at the same path (the thumbnail cache).
    pub read_write: Vec<PathBuf>,
    /// Extra environment; the sandbox otherwise starts from an empty one.
    pub env: Vec<(&'static str, OsString)>,
    /// What it may consume (memory, CPU, bytes written).
    pub limits: Limits,
    /// Whether it reaches the graphics card: the render nodes, and `/sys`
    /// read-only, where the video drivers find what card it is.
    pub gpu: bool,
}

impl Spec {
    pub fn new(program: &'static str) -> Self {
        Spec {
            program,
            args: Vec::new(),
            read_only: Vec::new(),
            read_write: Vec::new(),
            env: Vec::new(),
            limits: Limits::default(),
            gpu: false,
        }
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I: IntoIterator<Item = OsString>>(mut self, args: I) -> Self {
        self.args.extend(args);
        self
    }

    pub fn read_only(mut self, path: &Path) -> Self {
        self.read_only.push(path.to_path_buf());
        self
    }

    pub fn read_write(mut self, path: &Path) -> Self {
        self.read_write.push(path.to_path_buf());
        self
    }

    /// Lets it reach the graphics card ([`Spec::gpu`]), to encode or decode
    /// there. A card the system has not is simply absent inside.
    pub fn gpu(mut self) -> Self {
        self.gpu = true;
        self
    }

    pub fn env(mut self, name: &'static str, value: impl Into<OsString>) -> Self {
        self.env.push((name, value.into()));
        self
    }
}

/// The `bwrap` argument list for `spec`, up to and including the program and
/// its arguments after `--`.
///
/// Order matters: the system binds and the `/tmp` tmpfs come first, so a
/// `read_only`/`read_write` path that happens to live under one of them (a
/// file in `/tmp`) is bound *over* it and stays visible.
fn bwrap_args(spec: &Spec, seccomp_fd: Option<i32>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |arg: &str| args.push(OsString::from(arg));

    // A read-only system, enough to load and run the helper.
    push("--ro-bind");
    push("/usr");
    push("/usr");
    for dir in ["/lib", "/lib64", "/bin", "/sbin"] {
        push("--ro-bind-try");
        push(dir);
        push(dir);
    }
    // Only the loader/font configuration, not all of /etc (which holds host
    // configuration and, on some systems, secrets).
    for file in ["/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/fonts"] {
        push("--ro-bind-try");
        push(file);
        push(file);
    }
    push("--dev");
    push("/dev");
    if spec.gpu {
        push("--dev-bind-try");
        push("/dev/dri");
        push("/dev/dri");
        push("--ro-bind-try");
        push("/sys");
        push("/sys");
    }
    push("--tmpfs");
    push("/tmp");

    // No network, no IPC, no PID/user/UTS/cgroup sharing. `/proc` is *not*
    // mounted: neither helper needs it, and a fresh `proc` mount is refused
    // inside some containers.
    push("--unshare-all");
    push("--die-with-parent");
    // No controlling terminal (a sandboxed process could otherwise inject
    // keystrokes into ours with TIOCSTI).
    push("--new-session");

    push("--clearenv");
    push("--setenv");
    push("PATH");
    push("/usr/bin:/bin:/usr/sbin:/sbin");
    push("--setenv");
    push("HOME");
    push("/tmp");
    for (name, value) in &spec.env {
        args.push(OsString::from("--setenv"));
        args.push(OsString::from(*name));
        args.push(value.clone());
    }

    for path in &spec.read_only {
        args.push(OsString::from("--ro-bind"));
        args.push(path.into());
        args.push(path.into());
    }
    for path in &spec.read_write {
        args.push(OsString::from("--bind"));
        args.push(path.into());
        args.push(path.into());
    }

    // The syscall filter (`crate::seccomp`), read by bwrap from this fd and
    // installed just before it runs the helper.
    if let Some(fd) = seccomp_fd {
        args.push(OsString::from("--add-seccomp-fd"));
        args.push(OsString::from(fd.to_string()));
    }

    args.push(OsString::from("--chdir"));
    args.push(OsString::from("/"));
    args.push(OsString::from("--"));
    args.push(OsString::from(spec.program));
    args.extend(spec.args.iter().cloned());
    args
}

/// A private, empty directory for one helper run to write into — the only
/// thing bound read-write in its sandbox.
///
/// Binding the whole cache directory instead would let a compromised decoder
/// rewrite *every* cached image — the posters and pages of other files, which
/// the WebView then decodes — or fill the cache without bound. Here it reaches
/// one empty directory, the caller takes the one file it expects out of it
/// ([`take`](Self::take)), and the directory goes with whatever else was
/// left in it.
pub struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    /// A new directory under `parent` (the cache it will feed), unique to this
    /// process and call.
    pub fn new(parent: &Path) -> std::io::Result<Scratch> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(parent)?;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!(".tmp-{}-{}", std::process::id(), n));
        // `create_dir`, not `_all`: an existing entry at this name is not ours.
        std::fs::create_dir(&dir)?;
        Ok(Scratch { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the helper should write its output `name`.
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Moves the output `name` to `dest` (atomically: a concurrent reader
    /// never sees half a file) if it is what a helper should have left: a
    /// non-empty *regular* file. A symbolic link is refused — moved into the
    /// cache, it would be served in place of an image.
    pub fn take(&self, name: &str, dest: &Path) -> bool {
        let file = self.file(name);
        let ok =
            std::fs::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_file() && m.len() > 0);
        ok && std::fs::rename(&file, dest).is_ok()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Resource ceilings for a helper. `bwrap` bounds what a decoder can *reach*;
/// these bound what it can *consume* — a crafted file whose decode balloons to
/// gigabytes, spins forever, or writes without end must die on its own rather
/// than take the machine with it. The wall-clock timeout in `proc` only kills a
/// process that is still *running*; it does nothing about a machine already
/// thrashing on a 30 GiB allocation.
///
/// Generous by design: an honest extraction must be untouched by them (a
/// 320-px poster is ~40 KiB and a fraction of a second of CPU).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Address space (`RLIMIT_AS`), bytes.
    pub address_space: u64,
    /// CPU time (`RLIMIT_CPU`), seconds — a backstop under the wall clock.
    pub cpu_seconds: u64,
    /// Size of any file it writes (`RLIMIT_FSIZE`), bytes.
    pub file_size: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            address_space: 2 * 1024 * 1024 * 1024, // 2 GiB
            cpu_seconds: 30,
            file_size: 64 * 1024 * 1024, // 64 MiB
        }
    }
}

/// A [`Command`] running `spec` under `bwrap`, or `None` when the sandbox is
/// unavailable — in which case the helper must **not** be run (fail closed).
pub fn command(spec: &Spec) -> Option<Command> {
    if !available() {
        return None;
    }
    sandboxed(spec).ok()
}

/// The sandboxed command for `spec`: `bwrap`, its rlimits and its syscall
/// filter. `Err` names why it cannot be built — a filter that cannot be handed
/// to `bwrap` is a sandbox that cannot be built (fail closed).
fn sandboxed(spec: &Spec) -> Result<Command, String> {
    let seccomp = seccomp_fd()?;
    let mut cmd = Command::new(BWRAP);
    cmd.args(bwrap_args(spec, seccomp));
    apply_limits(&mut cmd, spec.limits);
    if let Some(fd) = seccomp {
        pass_seccomp_fd(&mut cmd, fd);
    }
    Ok(cmd)
}

/// The filter program, written once into a memfd kept open for the life of
/// the GUI; `None` where `crate::seccomp` has no table for the architecture.
#[cfg(target_os = "linux")]
fn seccomp_fd() -> Result<Option<i32>, String> {
    use std::os::fd::{AsRawFd, OwnedFd};
    static FD: std::sync::OnceLock<Result<Option<OwnedFd>, String>> = std::sync::OnceLock::new();
    let fd = FD.get_or_init(|| {
        let Some(program) = crate::seccomp::program() else {
            return Ok(None);
        };
        let fd = rustix::fs::memfd_create("metafolder-seccomp", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|e| format!("memfd_create: {e}"))?;
        let mut file = std::fs::File::from(fd);
        std::io::Write::write_all(&mut file, &program)
            .map_err(|e| format!("writing the syscall filter: {e}"))?;
        Ok(Some(OwnedFd::from(file)))
    });
    match fd {
        Ok(fd) => Ok(fd.as_ref().map(|fd| fd.as_raw_fd())),
        Err(e) => Err(e.clone()),
    }
}

#[cfg(not(target_os = "linux"))]
fn seccomp_fd() -> Result<Option<i32>, String> {
    Ok(None)
}

/// Hands the filter to the child at the fd number its arguments name. The
/// shared memfd's offset is at its end (and shared by every helper spawned
/// concurrently), so the child reopens it — `/proc/self/fd/N` opens a *new*
/// description at offset 0 — and puts that copy at `N`, without close-on-exec.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn pass_seccomp_fd(cmd: &mut Command, fd: i32) {
    use std::os::unix::process::CommandExt;
    // Built before the fork: nothing may allocate in the child.
    let path = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).expect("no NUL");
    // SAFETY: runs in the forked child before exec, and only makes
    // async-signal-safe system calls on a path prepared beforehand.
    unsafe {
        cmd.pre_exec(move || {
            let fresh = libc::open(path.as_ptr(), libc::O_RDONLY);
            if fresh < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(fresh, fd) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(fresh);
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn pass_seccomp_fd(_cmd: &mut Command, _fd: i32) {}

/// Sets the rlimits on the child. They are applied to `bwrap` itself, between
/// `fork` and `exec`, and every process it goes on to spawn inherits them —
/// the helper included.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn apply_limits(cmd: &mut Command, limits: Limits) {
    use std::os::unix::process::CommandExt;

    // SAFETY: runs in the forked child before exec. `setrlimit` is
    // async-signal-safe, allocates nothing, and touches no lock.
    unsafe {
        cmd.pre_exec(move || {
            for (resource, value) in [
                (libc::RLIMIT_AS, limits.address_space),
                (libc::RLIMIT_CPU, limits.cpu_seconds),
                (libc::RLIMIT_FSIZE, limits.file_size),
                // No core dump: a decoder that crashes on a crafted file would
                // otherwise drop a multi-gigabyte image of it on the disk.
                (libc::RLIMIT_CORE, 0),
            ] {
                let limit = libc::rlimit { rlim_cur: value, rlim_max: value };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_limits(_cmd: &mut Command, _limits: Limits) {}

/// Whether a working `bwrap` is available: the binary exists *and* a real
/// sandbox can actually be created (unprivileged user namespaces may be
/// disabled by the kernel or a container policy). Probed once.
pub fn available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| smoke_test().is_ok())
}

/// Runs a trivial command through the real sandbox profile. `Err` carries the
/// reason, for the startup error message.
pub fn smoke_test() -> Result<(), String> {
    let spec = Spec::new("sh").arg("-c").arg(":");
    let mut cmd = sandboxed(&spec)?;
    // The limits too, so the probe exercises exactly what a helper will run
    // under: a ceiling low enough to break bwrap itself must fail here, at
    // startup, not silently disable thumbnails later.
    apply_limits(&mut cmd, spec.limits);
    let output = crate::proc::run_with_timeout(cmd, std::time::Duration::from_secs(10))
        .ok_or_else(|| format!("`{BWRAP}` could not be run (is bubblewrap installed?)"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(format!("`{BWRAP}` cannot create a sandbox: {stderr}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(spec: &Spec) -> Vec<String> {
        bwrap_args(spec, None).iter().map(|arg| arg.to_string_lossy().into_owned()).collect()
    }

    /// The arg list must window into `[flag, source, dest]` triplets; this
    /// finds one by flag + source.
    fn has_bind(args: &[String], flag: &str, path: &str) -> bool {
        args.windows(3).any(|w| w[0] == flag && w[1] == path && w[2] == path)
    }

    #[test]
    fn test_isolation_flags_are_always_present() {
        let args = strings(&Spec::new("ffmpeg"));
        for flag in ["--unshare-all", "--die-with-parent", "--new-session", "--clearenv"] {
            assert!(args.contains(&flag.to_string()), "missing {flag}: {args:?}");
        }
        // A fresh /proc is never mounted (some containers forbid it).
        assert!(!args.contains(&"--proc".to_string()));
        // The whole of /etc is never exposed, only the loader/font bits.
        assert!(!has_bind(&args, "--ro-bind", "/etc"));
        assert!(has_bind(&args, "--ro-bind-try", "/etc/ld.so.cache"));
    }

    #[test]
    fn test_the_syscall_filter_is_handed_to_bwrap_before_the_program() {
        let args: Vec<String> = bwrap_args(&Spec::new("ffmpeg"), Some(7))
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let filter = args
            .windows(2)
            .position(|w| w[0] == "--add-seccomp-fd" && w[1] == "7")
            .expect("--add-seccomp-fd 7");
        let dashes = args.iter().position(|arg| arg == "--").expect("--");
        assert!(filter < dashes);
    }

    #[test]
    fn test_examined_file_is_read_only_and_cache_is_read_write() {
        let spec = Spec::new("ffmpeg")
            .read_only(Path::new("/home/u/clip.mp4"))
            .read_write(Path::new("/repo/.metafolder/internal/thumbnails"));
        let args = strings(&spec);
        assert!(has_bind(&args, "--ro-bind", "/home/u/clip.mp4"));
        assert!(has_bind(&args, "--bind", "/repo/.metafolder/internal/thumbnails"));
        // The home directory itself is never bound.
        assert!(!has_bind(&args, "--ro-bind", "/home/u"));
    }

    #[test]
    fn test_binds_come_after_the_tmpfs_so_a_tmp_file_stays_visible() {
        let spec = Spec::new("ffmpeg").read_only(Path::new("/tmp/clip.mp4"));
        let args = strings(&spec);
        let tmpfs = args.iter().position(|arg| arg == "--tmpfs").expect("tmpfs");
        // The *file's* bind, not the /usr one that opens the list.
        let bind = args
            .windows(2)
            .position(|w| w[0] == "--ro-bind" && w[1] == "/tmp/clip.mp4")
            .expect("the file's ro-bind");
        assert!(tmpfs < bind, "a /tmp source bound before the tmpfs would be hidden by it");
    }

    #[test]
    fn test_program_and_args_come_after_the_double_dash() {
        let spec = Spec::new("gst-discoverer-1.0").arg("/a/file.mp4");
        let args = strings(&spec);
        let dashes = args.iter().position(|arg| arg == "--").expect("--");
        assert_eq!(args[dashes + 1..], ["gst-discoverer-1.0", "/a/file.mp4"]);
    }

    #[test]
    fn test_extra_env_is_set_on_an_otherwise_empty_environment() {
        let spec = Spec::new("gst-discoverer-1.0").env("GST_REGISTRY", "/tmp/registry.bin");
        let args = strings(&spec);
        assert!(args.contains(&"--clearenv".to_string()));
        assert!(args
            .windows(3)
            .any(|w| w[0] == "--setenv" && w[1] == "GST_REGISTRY" && w[2] == "/tmp/registry.bin"));
    }

    #[test]
    fn test_no_graphics_card_unless_asked() {
        let args = strings(&Spec::new("ffmpeg"));
        assert!(!args.iter().any(|arg| arg.starts_with("/dev/dri") || arg == "/sys"), "{args:?}");
    }

    #[test]
    fn test_the_graphics_card_is_its_render_nodes_and_a_read_only_sys() {
        let args = strings(&Spec::new("ffmpeg").gpu());
        assert!(has_bind(&args, "--dev-bind-try", "/dev/dri"), "{args:?}");
        assert!(has_bind(&args, "--ro-bind-try", "/sys"), "{args:?}");
        // After the minimal /dev, or the bind would be hidden by it.
        let dev = args.windows(2).position(|w| w[0] == "--dev" && w[1] == "/dev").expect("--dev");
        let dri = args.iter().position(|arg| arg == "--dev-bind-try").expect("dri");
        assert!(dev < dri);
    }

    // --- The syscall filter: what a compromised decoder may ask the kernel.

    /// Runs `python3 -c <script>` in the real sandbox; its exit code. `None`
    /// when the sandbox or python3 is unavailable (nothing to assert then).
    fn sandboxed_python(script: &str) -> Option<i32> {
        if !available() || !Path::new("/usr/bin/python3").exists() {
            return None;
        }
        let cmd = command(&Spec::new("python3").arg("-c").arg(script))?;
        let out = crate::proc::run_with_timeout(cmd, std::time::Duration::from_secs(20))?;
        out.status.code()
    }

    /// `syscall(nr, args…)` from inside the sandbox: 0 when it succeeded,
    /// else its errno.
    #[cfg(target_os = "linux")]
    fn errno_of(call: &str) -> Option<i32> {
        sandboxed_python(&format!(
            "import ctypes, sys\n\
             libc = ctypes.CDLL(None, use_errno=True)\n\
             r = libc.syscall({call})\n\
             sys.exit(0 if r >= 0 else ctypes.get_errno())"
        ))
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_a_sandboxed_helper_cannot_create_a_namespace() {
        // A user namespace hands a process every capability *inside* it —
        // the first step of most kernel privilege escalations.
        for flags in [libc::CLONE_NEWUSER, libc::CLONE_NEWNS, libc::CLONE_NEWNET] {
            if let Some(errno) = errno_of(&format!("{}, {flags}", libc::SYS_unshare)) {
                assert_eq!(errno, libc::EPERM, "unshare({flags:#x}) was allowed");
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_a_sandboxed_helper_cannot_reach_the_riskiest_kernel_interfaces() {
        // keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0) succeeds
        // for anyone unfiltered; io_uring_setup and bpf are the classic
        // kernel attack surface a media decoder never needs.
        for call in [
            format!("{}, 0, -3, 0", libc::SYS_keyctl),
            format!("{}, 1, None", libc::SYS_io_uring_setup),
            format!("{}, 0, None, 0", libc::SYS_bpf),
        ] {
            if let Some(errno) = errno_of(&call) {
                assert_eq!(errno, libc::EPERM, "syscall({call}) was allowed");
            }
        }
    }

    #[test]
    fn test_a_sandboxed_helper_still_runs_threads() {
        // clone3 is refused with ENOSYS (its flags sit behind a pointer the
        // filter cannot read): the C library must fall back to clone, whose
        // flags the filter can check. ffmpeg decodes on threads.
        let script = "import threading\n\
                      t = threading.Thread(target=lambda: None)\n\
                      t.start(); t.join()";
        if let Some(code) = sandboxed_python(script) {
            assert_eq!(code, 0, "a thread could not be started in the sandbox");
        }
    }
}
