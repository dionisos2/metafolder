//! `metafolder-daemon-background`: the daemon beside it, run without a window,
//! its output in `%LOCALAPPDATA%\metafolder\daemon.log` (doc "Installing on
//! Windows"). The logon task starts it; its arguments go to the daemon.
//!
//! A windowed program on Windows, so that the Task Scheduler opens no console
//! for it; it has none to report to either, so a failure goes to the log when
//! there is one, and to the exit status always.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write;
use std::process::ExitCode;

use metafolder_daemon::background::{daemon_beside, log_path, open_log, run};

fn main() -> ExitCode {
    let Some(log_file) = log_path(std::env::var_os("LOCALAPPDATA").as_deref()) else {
        eprintln!("metafolder-daemon-background: LOCALAPPDATA is not an absolute path");
        return ExitCode::FAILURE;
    };
    let mut log = match open_log(&log_file) {
        Ok(log) => log,
        Err(e) => {
            eprintln!("metafolder-daemon-background: {}: {e}", log_file.display());
            return ExitCode::FAILURE;
        }
    };
    let daemon = match std::env::current_exe() {
        Ok(exe) => daemon_beside(&exe),
        Err(e) => {
            let _ = writeln!(log, "metafolder-daemon-background: cannot find itself: {e}");
            return ExitCode::FAILURE;
        }
    };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let for_errors = log.try_clone();
    match run(&daemon, &args, log) {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            if let Ok(mut log) = for_errors {
                let _ = writeln!(log, "metafolder-daemon-background: the daemon ended: {status}");
            }
            ExitCode::FAILURE
        }
        Err(e) => {
            if let Ok(mut log) = for_errors {
                let _ = writeln!(log, "metafolder-daemon-background: {}: {e}", daemon.display());
            }
            ExitCode::FAILURE
        }
    }
}
