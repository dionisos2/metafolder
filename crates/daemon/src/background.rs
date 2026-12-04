//! The daemon run in the background on Windows (doc "Installing on Windows"):
//! what `metafolder-daemon-background` does when the logon task starts it.
//!
//! The daemon is a console program; started as is by the Task Scheduler it
//! would keep a console window open for the whole session. The launcher is a
//! windowed program instead: it starts the daemon beside it without a window,
//! its output going to a log file, and waits for it, so that ending the task
//! ends the daemon (a job object kills it with the launcher).

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

/// The log the daemon writes to when run in the background:
/// `<LOCALAPPDATA>\metafolder\daemon.log`, where a user's programs keep what
/// is theirs on this machine only. `None` when `LOCALAPPDATA` is unset or not
/// absolute.
pub fn log_path(local_app_data: Option<&OsStr>) -> Option<PathBuf> {
    let base = PathBuf::from(local_app_data?);
    base.is_absolute().then(|| base.join("metafolder").join("daemon.log"))
}

/// The daemon the launcher starts: `metafolder-daemon` beside the launcher.
pub fn daemon_beside(launcher: &Path) -> PathBuf {
    launcher.with_file_name(format!("metafolder-daemon{}", std::env::consts::EXE_SUFFIX))
}

/// Opens a fresh log at `path`, its directory created: the previous run's log
/// is kept as `<path>.old`, replacing the one before, so the log never grows
/// past two sessions.
pub fn open_log(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".old");
    match std::fs::rename(path, &old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // Appending: the daemon's two outputs and the launcher's last word share
    // the file, each write landing at its end. The rename above left none.
    std::fs::OpenOptions::new().create(true).append(true).open(path)
}

/// Runs `daemon` with `args`, its standard output and error appended to
/// `log`, without a console window and tied to this process, and waits for it.
pub fn run(daemon: &Path, args: &[OsString], log: File) -> io::Result<ExitStatus> {
    let mut command = Command::new(daemon);
    command.args(args).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW`: a console program started without a console.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    #[cfg(windows)]
    let _job = windows_job::kill_with_this_process(&child)?;
    child.wait()
}

/// The daemon put in a job that dies with the launcher: the Task Scheduler
/// ending the task, or the launcher killed, ends the daemon with it.
#[cfg(windows)]
mod windows_job {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// The job's handle: closed when the launcher ends, whichever way, which
    /// kills what the job holds.
    pub struct Job(HANDLE);

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by CreateJobObjectW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn kill_with_this_process(child: &Child) -> io::Result<Job> {
        // SAFETY: no name and no security attributes; the handle is checked.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(handle);
        // SAFETY: a zeroed limit structure is a valid "no limit" one.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and length describe `limits`, alive for the call.
        let set = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        // SAFETY: both handles are valid for the call: the job's, the child's.
        if set == 0 || unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}
