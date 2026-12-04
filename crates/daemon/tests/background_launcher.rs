//! `metafolder-daemon-background`, the launcher the Windows logon task starts
//! (doc "Installing on Windows"): where its log goes, the daemon it finds, the
//! log kept to two sessions, and the daemon's output and status carried.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use metafolder_daemon::background::{daemon_beside, log_path, open_log, run};

mod common;
use common::TempDir;

#[test]
fn the_log_goes_under_local_app_data() {
    let base = std::env::temp_dir();
    assert_eq!(log_path(Some(base.as_os_str())), Some(base.join("metafolder").join("daemon.log")));
}

#[test]
fn no_log_without_an_absolute_local_app_data() {
    assert_eq!(log_path(None), None);
    assert_eq!(log_path(Some(OsStr::new("relative\\dir"))), None);
    assert_eq!(log_path(Some(OsStr::new(""))), None);
}

#[test]
fn the_daemon_is_the_one_beside_the_launcher() {
    let dir = Path::new("some").join("bin");
    let launcher =
        dir.join(format!("metafolder-daemon-background{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(
        daemon_beside(&launcher),
        dir.join(format!("metafolder-daemon{}", std::env::consts::EXE_SUFFIX))
    );
}

#[test]
fn the_log_keeps_the_previous_session_only() {
    let dir = TempDir::new("background_log");
    let log = dir.join("metafolder").join("daemon.log");

    drop(open_log(&log).expect("first log, its directory created"));
    std::fs::write(&log, "first").unwrap();
    drop(open_log(&log).expect("second log"));
    std::fs::write(&log, "second").unwrap();
    drop(open_log(&log).expect("third log"));

    assert_eq!(std::fs::read_to_string(&log).unwrap(), "", "a fresh log each run");
    assert_eq!(
        std::fs::read_to_string(dir.join("metafolder").join("daemon.log.old")).unwrap(),
        "second"
    );
    let names: Vec<_> = std::fs::read_dir(dir.join("metafolder"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "two sessions, no more: {names:?}");
}

/// A stand-in daemon that writes on both outputs and fails, and the arguments
/// it is given.
#[cfg(unix)]
fn fake_daemon(_dir: &Path) -> (std::path::PathBuf, Vec<OsString>) {
    let args = ["-c", "echo out $0; echo err >&2; exit 3", "given"];
    ("/bin/sh".into(), args.iter().map(OsString::from).collect())
}

#[cfg(windows)]
fn fake_daemon(_dir: &Path) -> (std::path::PathBuf, Vec<OsString>) {
    let args = ["/c", "echo out given& echo err 1>&2& exit 3"];
    ("cmd.exe".into(), args.iter().map(OsString::from).collect())
}

#[test]
fn the_daemon_writes_to_the_log_and_its_status_is_returned() {
    let dir = TempDir::new("background_run");
    let log_file = dir.join("daemon.log");
    let (daemon, args) = fake_daemon(&dir);

    let status = run(&daemon, &args, open_log(&log_file).unwrap()).expect("the daemon starts");

    assert_eq!(status.code(), Some(3));
    let log = std::fs::read_to_string(&log_file).unwrap();
    assert!(log.contains("out given"), "its output and its arguments: {log:?}");
    assert!(log.contains("err"), "its errors: {log:?}");
}

#[test]
fn a_missing_daemon_is_an_error() {
    let dir = TempDir::new("background_missing");
    let log = open_log(&dir.join("daemon.log")).unwrap();
    assert!(run(&dir.join("no-such-daemon"), &[], log).is_err());
}
