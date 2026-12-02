//! Loopback session-token authentication (doc "Session tokens").
//!
//! The daemon and the GUI HTTP servers bind `127.0.0.1`, which is reachable
//! from the user's own browser. To keep web content out, every request must
//! carry a per-service secret token that only a process able to read a
//! user-only token file can supply. The token lives in a per-user runtime
//! directory (`$XDG_RUNTIME_DIR/metafolder/`, a hardened
//! `/tmp/metafolder-<uid>/`, or on Windows `%LOCALAPPDATA%\metafolder\runtime\`),
//! one file per service (`daemon.token`, `gui.token`), mode `0600`, inside a
//! `0700` directory.
//!
//! Randomness comes from `/dev/urandom` on Unix, from the system's generator
//! through `getrandom` elsewhere.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Authorization header prefix for the bearer scheme.
pub const BEARER_PREFIX: &str = "Bearer ";

/// The per-user runtime directory holding the session tokens (not created).
///
/// `$XDG_RUNTIME_DIR/metafolder` when `XDG_RUNTIME_DIR` is absolute, otherwise
/// `/tmp/metafolder-<uid>` (Unix) or `%LOCALAPPDATA%\metafolder\runtime`
/// (Windows). `Err` when none is resolvable.
pub fn runtime_dir() -> Result<PathBuf, String> {
    let local_app_data = if cfg!(windows) { std::env::var_os("LOCALAPPDATA") } else { None };
    runtime_base(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        current_uid(),
        local_app_data.as_deref(),
    )
    .ok_or_else(|| {
        "cannot locate a runtime directory for the session token \
         (set XDG_RUNTIME_DIR)"
            .to_string()
    })
}

/// Pure resolution of the runtime base directory, parameterised for tests.
/// An absolute `$XDG_RUNTIME_DIR` wins (relative values are ignored, per XDG);
/// otherwise the per-uid `/tmp` fallback is used, and with no uid (Windows)
/// an absolute `%LOCALAPPDATA%`, which only its user can read.
fn runtime_base(
    xdg: Option<&OsStr>,
    uid: Option<u32>,
    local_app_data: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = xdg.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Some(dir.join("metafolder"));
    }
    if let Some(uid) = uid {
        return Some(PathBuf::from(format!("/tmp/metafolder-{uid}")));
    }
    let local = local_app_data.map(PathBuf::from).filter(|p| p.is_absolute())?;
    Some(local.join("metafolder").join("runtime"))
}

/// The current user's (effective) uid, without a `libc` dependency. Used to
/// name and verify the `/tmp` fallback directory.
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    uid_of(std::env::var_os("HOME").as_deref())
}

/// The owner of `/proc/self` — the process's effective uid, whatever `$HOME`
/// says (`sudo -E` keeps another user's) — and where there is no `/proc`
/// (macOS), the owner of `home`.
#[cfg(unix)]
fn uid_of(home: Option<&OsStr>) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    std::fs::metadata(home?).ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

/// Server side: ensure the token for `service` exists and return it.
///
/// Creates (and hardens) the runtime directory, then reuses an existing token
/// file or generates a new one written `0600`. Stable across restarts: an
/// existing non-empty token is reused so long-running clients keep working.
pub fn ensure_token(service: &str) -> Result<String, String> {
    ensure_token_in(&runtime_dir()?, service)
}

/// Client side: read the token for `service`. A missing/empty file is an
/// error (the server is not running, or not as this user).
pub fn read_token(service: &str) -> Result<String, String> {
    read_token_in(&runtime_dir()?, service)
}

fn token_file(dir: &Path, service: &str) -> PathBuf {
    dir.join(format!("{service}.token"))
}

fn ensure_token_in(dir: &Path, service: &str) -> Result<String, String> {
    create_secure_dir(dir)?;
    let path = token_file(dir, service);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return Ok(existing.to_string());
        }
    }
    let token = generate_token()?;
    write_token_file(&path, &token)?;
    Ok(token)
}

fn read_token_in(dir: &Path, service: &str) -> Result<String, String> {
    let path = token_file(dir, service);
    let contents = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read the {service} token ({}): {e}", path.display()))?;
    let token = contents.trim();
    if token.is_empty() {
        return Err(format!("the {service} token file {} is empty", path.display()));
    }
    Ok(token.to_string())
}

/// A fresh token: 32 random bytes, hex-encoded (64 ASCII chars).
pub fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    read_random(&mut bytes)?;
    Ok(crate::hex::encode(&bytes))
}

/// Extract the token from an `Authorization: Bearer <token>` header value.
pub fn bearer_token(header: Option<&str>) -> Option<&str> {
    header?.strip_prefix(BEARER_PREFIX)
}

/// Constant-time string comparison (no early exit on the first differing
/// byte). Token lengths are fixed, so the length-mismatch fast path leaks
/// nothing useful.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ── Unix filesystem primitives ──────────────────────────────────────────────

#[cfg(unix)]
fn read_random(buf: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("cannot open /dev/urandom: {e}"))?;
    file.read_exact(buf).map_err(|e| format!("cannot read /dev/urandom: {e}"))
}

/// Create the runtime directory `0700`, or verify a pre-existing one is safe
/// (a real directory, owned by us, mode `0700`, not a symlink). `/tmp` is
/// world-writable, so an unsafe pre-existing directory is refused rather than
/// trusted with a secret.
#[cfg(unix)]
fn create_secure_dir(dir: &Path) -> Result<(), String> {
    use std::fs::{DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {
            // Neutralise the umask: force the mode we intend.
            std::fs::set_permissions(dir, Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot set permissions on {}: {e}", dir.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => verify_secure_dir(dir),
        Err(e) => Err(format!("cannot create runtime directory {}: {e}", dir.display())),
    }
}

#[cfg(unix)]
fn verify_secure_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot stat runtime directory {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("runtime directory {} is a symlink; refusing", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("runtime path {} is not a directory", dir.display()));
    }
    if let Some(uid) = current_uid() {
        if meta.uid() != uid {
            return Err(format!(
                "runtime directory {} is not owned by the current user; refusing",
                dir.display()
            ));
        }
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(format!(
            "runtime directory {} has insecure permissions (expected 0700); refusing",
            dir.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn write_token_file(path: &Path, token: &str) -> Result<(), String> {
    use std::fs::{OpenOptions, Permissions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write token file {}: {e}", path.display()))?;
    file.write_all(token.as_bytes())
        .map_err(|e| format!("cannot write token file {}: {e}", path.display()))?;
    // Force 0600 even if the file pre-existed with a wider mode.
    std::fs::set_permissions(path, Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot set permissions on {}: {e}", path.display()))
}

// ── Non-Unix fallback (Windows: deferred hardening, doc "Session tokens") ─

#[cfg(not(unix))]
fn read_random(buf: &mut [u8]) -> Result<(), String> {
    getrandom::fill(buf).map_err(|e| format!("cannot read randomness: {e}"))
}

#[cfg(not(unix))]
fn create_secure_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create runtime directory {}: {e}", dir.display()))
}

#[cfg(not(unix))]
fn write_token_file(path: &Path, token: &str) -> Result<(), String> {
    std::fs::write(path, token)
        .map_err(|e| format!("cannot write token file {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir().join("metafolder-tests");
        p.push(format!("metafolder-auth-{tag}-{}", std::process::id()));
        p
    }

    /// An absolute path on this platform (`C:` in front on Windows).
    fn abs(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{path}"))
        } else {
            PathBuf::from(path)
        }
    }

    #[test]
    fn runtime_base_prefers_absolute_xdg() {
        let xdg = abs("/run/user/1000");
        let base = runtime_base(Some(xdg.as_os_str()), Some(1000), Some(abs("/local").as_os_str()));
        assert_eq!(base, Some(xdg.join("metafolder")));
    }

    #[test]
    fn runtime_base_ignores_relative_xdg_and_uses_tmp_uid() {
        let base = runtime_base(Some(OsStr::new("rel/dir")), Some(1000), None);
        assert_eq!(base, Some(PathBuf::from("/tmp/metafolder-1000")));
    }

    #[test]
    fn runtime_base_falls_back_to_tmp_when_no_xdg() {
        let base = runtime_base(None, Some(42), None);
        assert_eq!(base, Some(PathBuf::from("/tmp/metafolder-42")));
    }

    #[test]
    fn runtime_base_without_uid_is_the_user_s_local_app_data() {
        // Windows: no uid, and %LOCALAPPDATA% is readable by its user only.
        let local = abs("/Users/u/AppData/Local");
        let base = runtime_base(None, None, Some(local.as_os_str()));
        assert_eq!(base, Some(local.join("metafolder").join("runtime")));
        let relative = runtime_base(None, None, Some(OsStr::new("rel")));
        assert_eq!(relative, None, "a relative %LOCALAPPDATA% is not trusted");
    }

    #[test]
    fn runtime_base_none_without_xdg_or_uid() {
        assert_eq!(runtime_base(None, None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn current_uid_is_the_process_s_own_not_home_s_owner() {
        // A file this process creates is owned by its effective uid — what the
        // runtime directory must be owned by — whoever `$HOME` belongs to.
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir("uid");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("probe");
        std::fs::write(&file, b"").unwrap();
        let mine = std::fs::metadata(&file).unwrap().uid();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(uid_of(Some(std::ffi::OsStr::new("/"))), Some(mine));
    }

    #[test]
    fn generate_token_is_64_hex_chars_and_unique() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "two tokens must differ");
    }

    #[test]
    fn constant_time_eq_matches_string_equality() {
        assert!(constant_time_eq("abcd", "abcd"));
        assert!(!constant_time_eq("abcd", "abce"));
        assert!(!constant_time_eq("abcd", "abcde"));
        assert!(!constant_time_eq("", "x"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn bearer_token_strips_prefix() {
        assert_eq!(bearer_token(Some("Bearer xyz")), Some("xyz"));
        assert_eq!(bearer_token(Some("Basic xyz")), None);
        assert_eq!(bearer_token(None), None);
    }

    #[test]
    fn ensure_token_is_stable_and_readable() {
        let dir = temp_dir("stable");
        let _ = std::fs::remove_dir_all(&dir);

        let first = ensure_token_in(&dir, "daemon").unwrap();
        assert_eq!(first.len(), 64);
        let second = ensure_token_in(&dir, "daemon").unwrap();
        assert_eq!(first, second, "token must be stable across calls");

        let read = read_token_in(&dir, "daemon").unwrap();
        assert_eq!(read, first);

        // Distinct services get distinct tokens.
        let gui = ensure_token_in(&dir, "gui").unwrap();
        assert_ne!(gui, first);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_0600_in_0700_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let _ = std::fs::remove_dir_all(&dir);

        ensure_token_in(&dir, "daemon").unwrap();
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode =
            std::fs::metadata(token_file(&dir, "daemon")).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "runtime dir must be 0700");
        assert_eq!(file_mode, 0o600, "token file must be 0600");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_runtime_dir() {
        let real = temp_dir("symlink-target");
        let link = temp_dir("symlink-dir");
        let _ = std::fs::remove_dir_all(&real);
        let _ = std::fs::remove_file(&link);
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let err = ensure_token_in(&link, "daemon").unwrap_err();
        assert!(err.contains("symlink"), "got: {err}");

        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&real).unwrap();
    }

    #[test]
    fn read_token_reports_missing() {
        let dir = temp_dir("missing");
        let _ = std::fs::remove_dir_all(&dir);
        let err = read_token_in(&dir, "daemon").unwrap_err();
        assert!(err.contains("cannot read"), "got: {err}");
    }
}
