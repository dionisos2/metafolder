#!/usr/bin/env bash
# The logon task and the PATH for real, on Windows (doc "Installing on
# Windows"): what scripts/dev/test-windows-install.sh can only stub. Run by the
# Windows CI after `cargo build --release -p metafolder-daemon`:
#
#   scripts/dev/windows-install-live-test.sh
#
# The programs are copied to a folder of their own and the task is named
# metafolder-live-test, so an installed metafolder is not touched; but the
# daemon's log is the user's own (%LOCALAPPDATA%\metafolder\daemon.log), which
# this rotates: meant for a throwaway machine.
#
# Checked: the task registered, at this user's logon, and started; the daemon
# answering on its port, without a console, its startup report in the log;
# stopping the task ends the daemon (the launcher's job object), so that its
# programs can be replaced; the PATH entry added, then taken out with the task.

set -uo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# shellcheck source=lib/assert.sh
. "$repo/scripts/dev/lib/assert.sh"

case $(uname -s) in
    MINGW*|MSYS*|CYGWIN*) ;;
    *) echo "windows-install-live-test: Windows only (Git Bash)" >&2; exit 2 ;;
esac

export MF_LOGON_TASK=metafolder-live-test
port=17523
release="$repo/target/release"
tmp=$(mktemp -d)
bindir="$tmp/bin"
mkdir -p "$bindir"
cleanup() {
    "$repo/scripts/dev/windows-install.sh" unregister "$bindir" >/dev/null 2>&1
    rm -rf "$tmp"
}
trap cleanup EXIT

for b in metafolder-daemon metafolder-daemon-background; do
    cp "$release/$b.exe" "$bindir/" || { echo "build it first: cargo build --release -p metafolder-daemon" >&2; exit 2; }
done
config=$(cygpath -w "$repo/crates/daemon/default-config/config.toml")
log="$(cygpath -u "$LOCALAPPDATA")/metafolder/daemon.log"

ps() { powershell.exe -NoProfile -NonInteractive -Command "$1" | tr -d '\r'; }
# Any answer, 401 included (no session token is sent): the daemon is up.
health() {
    [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "http://127.0.0.1:$port/health")" != 000 ]
}
# up <want: yes|no>: waits up to 30 s for the daemon to answer, or to stop.
up() {
    local _
    for _ in $(seq 60); do
        if health; then [ "$1" = yes ] && return 0; else [ "$1" = no ] && return 0; fi
        sleep 0.5
    done
    return 1
}
on_path() {
    ps "[Environment]::GetEnvironmentVariable('Path','User')" | tr ';' '\n' \
        | grep -qixF "$(cygpath -w "$bindir")"
}

# ── register ────────────────────────────────────────────────────────────────
"$repo/scripts/dev/windows-install.sh" register "$bindir" --port "$port" --config "$config"
assert_eq "register succeeds" 0 "$?"
assert_eq "the task is registered" "$MF_LOGON_TASK" \
    "$(ps "(Get-ScheduledTask -TaskName $MF_LOGON_TASK).TaskName")"
assert_contains "it runs at logon" \
    "$(ps "(Get-ScheduledTask -TaskName $MF_LOGON_TASK).Triggers[0].CimClass.CimClassName")" "Logon"
assert_contains "for this user" \
    "$(ps "(Get-ScheduledTask -TaskName $MF_LOGON_TASK).Triggers[0].UserId")" "$USERNAME"
assert "the daemon answers once the task is started" up yes
assert_contains "its output goes to the log" "$(cat "$log" 2>/dev/null)" \
    "[daemon] Listening on http://127.0.0.1:$port"
assert "the folder is on the user's PATH" on_path
assert "and the install remembers it put it there" [ -e "$bindir/.metafolder-path-added" ]

# ── stop: the daemon ends with the task, its programs can be replaced ───────
"$repo/scripts/dev/windows-install.sh" stop "$bindir"
assert_eq "stop succeeds" 0 "$?"
assert "the daemon is gone" up no
assert "its program can be replaced" cp "$release/metafolder-daemon.exe" "$bindir/metafolder-daemon.exe"

# ── register again over it, then unregister ─────────────────────────────────
"$repo/scripts/dev/windows-install.sh" register "$bindir" --port "$port" --config "$config"
assert "a second register starts it again" up yes
"$repo/scripts/dev/windows-install.sh" unregister "$bindir"
assert_eq "unregister succeeds" 0 "$?"
assert "the daemon is gone with the task" up no
assert_eq "the task is gone" "" \
    "$(ps "Get-ScheduledTask -TaskName $MF_LOGON_TASK -ErrorAction SilentlyContinue | ForEach-Object TaskName")"
assert_not "the folder is off the PATH" on_path
assert "the programs can be deleted" rm "$bindir/metafolder-daemon.exe" "$bindir/metafolder-daemon-background.exe"

assert_summary
