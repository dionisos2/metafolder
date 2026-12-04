#!/usr/bin/env bash
# Tests for scripts/dev/windows-install.sh against stubs of `powershell.exe`
# and `cygpath`: the logon task stopped before the programs are replaced,
# registered on the background launcher and started; the folder added to the
# user's PATH only when absent, and taken out at uninstall only if the install
# added it (doc "Installing on Windows"). What the PowerShell does is seen on
# Windows itself: `--live` there (the CI) installs a real task.

set -uo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# shellcheck source=lib/assert.sh
. "$repo/scripts/dev/lib/assert.sh"
script="$repo/scripts/dev/windows-install.sh"

mkdir -p "${TMPDIR:-/tmp}/metafolder-tests"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/metafolder-tests/windows-install.XXXXXX")
trap '[ -n "${KEEP:-}" ] || rm -rf "$tmp"' EXIT

# Each PowerShell command opens on `# metafolder: <operation>`; the stub logs
# the operation with the paths it is handed, and answers add-path with 10 when
# the folder is "already" on the PATH.
mkdir -p "$tmp/bin"
cat >"$tmp/bin/powershell.exe" <<'PS'
#!/usr/bin/env bash
command=${!#}
op=$(sed -n 's/^# metafolder: //p' <<<"$command" | head -n1)
echo "$op task=${MF_TASK:-} exe=${MF_EXE:-} bin=${MF_BIN:-} args=${MF_ARGS:-}" >>"$STUB/calls"
[ "$op" = add-path ] && [ -e "$STUB/path-present" ] && exit 10
exit 0
PS
cat >"$tmp/bin/cygpath" <<'CP'
#!/usr/bin/env bash
[ "$1" = -w ] || exit 2
echo "C:${2//\//\\}"
CP
chmod +x "$tmp/bin/powershell.exe" "$tmp/bin/cygpath"

bindir="$tmp/prefix/bin"
mkdir -p "$bindir"
run() {
    : >"$tmp/calls"
    PATH="$tmp/bin:$PATH" STUB="$tmp" bash "$script" "$@" >"$tmp/out" 2>&1
}
calls() { cat "$tmp/calls"; }
winbin="C:${bindir//\//\\}"

# ── stop: before the programs are replaced, while Windows holds them open ────
run stop "$bindir"; rc=$?
assert_eq "stop succeeds" 0 "$rc"
assert_contains "stops the task" "$(calls)" "stop task=metafolder-daemon"
assert_contains "and waits for the daemon it ran" "$(calls)" "bin=$winbin"

# ── register: the task on the launcher, started, the PATH completed ─────────
run register "$bindir"; rc=$?
assert_eq "register succeeds" 0 "$rc"
assert_contains "registers the logon task on the launcher" "$(calls)" \
    "register task=metafolder-daemon exe=$winbin\\metafolder-daemon-background.exe"
assert_contains "adds the folder to the PATH" "$(calls)" "add-path task=metafolder-daemon exe= bin=$winbin"
assert "remembers it added it" [ -e "$bindir/.metafolder-path-added" ]
assert_eq "starts the daemon now" "start" "$(tail -n1 "$tmp/calls" | cut -d' ' -f1)"

# The daemon's arguments go to the task (the live test runs it on a port of its own).
run register "$bindir" --port 17523 --config "/c/a b/config.toml"
assert_contains "passes the daemon's arguments, quoted" "$(calls)" \
    'args="--port" "17523" "--config" "/c/a b/config.toml"'

# Another name keeps a test from touching the real task.
MF_LOGON_TASK=metafolder-test run register "$bindir"
assert_contains "the task's name can be changed" "$(calls)" "register task=metafolder-test"

# ── uninstall: the task gone, the PATH entry only if the install added it ────
run unregister "$bindir"; rc=$?
assert_eq "unregister succeeds" 0 "$rc"
assert_contains "stops the task first" "$(head -n1 "$tmp/calls")" "stop"
assert_contains "removes the task" "$(calls)" "unregister task=metafolder-daemon"
assert_contains "takes out the PATH entry it added" "$(calls)" "remove-path"
assert "and forgets it" [ ! -e "$bindir/.metafolder-path-added" ]

# Already on the PATH (put there by the user): not marked, so never removed.
touch "$tmp/path-present"
run register "$bindir"; rc=$?
assert_eq "register succeeds with the folder already on the PATH" 0 "$rc"
assert "does not claim the entry" [ ! -e "$bindir/.metafolder-path-added" ]
run unregister "$bindir"
assert_not "leaves the user's entry" grep -q remove-path "$tmp/calls"
rm "$tmp/path-present"

# A PowerShell failure is the script's.
cat >"$tmp/bin/powershell.exe" <<'PS'
#!/usr/bin/env bash
exit 1
PS
run register "$bindir"; rc=$?
assert "a failed registration fails" [ "$rc" -ne 0 ]

run nonsense "$bindir"; rc=$?
assert_eq "an unknown operation is a usage error" 2 "$rc"

assert_summary
