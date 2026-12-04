#!/usr/bin/env bash
# Tests for the Makefile, the one entry point for building and installing.
#
# Compiling anything here would defeat the purpose, so the real Makefile runs in
# a fake checkout against stubs: a PATH shim for cargo and npm, and stub
# repo-local programs. What is asserted is the ORDER and the PATHS.

set -uo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# shellcheck source=lib/assert.sh
. "$repo/scripts/dev/lib/assert.sh"

mkdir -p "${TMPDIR:-/tmp}/metafolder-tests"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/metafolder-tests/makefile.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fake="$tmp/repo"
bin="$tmp/bin"
log="$tmp/log"
mkdir -p "$fake/scripts/dev" "$fake/target/debug" "$fake/target/release" "$bin"
cp "$repo/Makefile" "$fake/"
cp "$repo/scripts/dev/check-deps.sh" "$fake/scripts/dev/"
touch "$fake/package.json" "$fake/package-lock.json"

# `npm ci` leaves what a real one leaves: the hidden lockfile make reads.
cat >"$bin/npm" <<STUB
#!/usr/bin/env bash
printf 'npm %s\n' "\$*" >>"$log"
if [ "\$1" = ci ]; then mkdir -p node_modules; touch node_modules/.package-lock.json; fi
STUB
cat >"$bin/cargo" <<STUB
#!/usr/bin/env bash
printf 'cargo %s\n' "\$*" >>"$log"
echo message-from-this-run
STUB
chmod +x "$bin/npm" "$bin/cargo"

cat >"$fake/scripts/dev/doc" <<STUB
#!/usr/bin/env bash
printf 'doc %s\n' "\$*" >>"$log"
STUB
chmod +x "$fake/scripts/dev/doc"

cat >"$fake/scripts/dev/prune-target.sh" <<STUB
#!/usr/bin/env bash
printf 'prune-target %s\n' "\$*" >>"$log"
STUB
chmod +x "$fake/scripts/dev/prune-target.sh"

for profile in debug release; do
    cat >"$fake/target/$profile/metafolder-sync-config" <<STUB
#!/usr/bin/env bash
printf 'sync-config $profile\n' >>"$log"
STUB
    chmod +x "$fake/target/$profile/metafolder-sync-config"
    touch "$fake/target/$profile/metafolder-daemon" "$fake/target/$profile/mf" \
          "$fake/target/$profile/metafolder-gui"
done

# Forces every dependency present but those it lists (check-deps' testing seam).
stub="$tmp/deps"
: >"$stub"

run() {
    : >"$log"
    (cd "$fake" && PATH="$bin:$PATH" MF_CHECK_STUB="$stub" make --no-print-directory \
        PREFIX="$tmp/prefix" "$@" >"$tmp/out" 2>&1)
}
line_of() { grep -n -- "$1" "$log" | head -n1 | cut -d: -f1; }
assert_before() {
    local a b
    a=$(line_of "$2"); b=$(line_of "$3")
    assert "$1" [ "${a:-999999}" -lt "${b:-0}" ]
}

# ── 1. a fresh checkout: the npm deps go in at the workspace root ───────────
# `npm --prefix crates/gui/frontend install` ignored the root workspace, so
# `make docs` died on "Cannot find module 'tiddlywiki'".
run docs; rc=$?
assert_eq "docs succeeds on a fresh checkout" 0 "$rc"
assert_contains "installs from the root lockfile" "$(cat "$log")" "npm ci"
assert_before "installs the deps before rendering" "npm ci" "doc build"

run docs
assert "with the deps current it does not reinstall" [ "$(grep -c 'npm ci' "$log")" -eq 0 ]

# A pull that moves the lockfile moves the dependencies.
sleep 0.01; touch "$fake/package-lock.json"
run docs
assert_contains "a newer lockfile reinstalls" "$(cat "$log")" "npm ci"

# ── 2. make dev: the complete development build ─────────────────────────────
run dev; rc=$?
assert_eq "dev succeeds" 0 "$rc"
# Tauri embeds the bundle when cargo compiles the GUI: bundled after, the binary
# carries the previous one until the next run.
assert_before "bundles the frontend before cargo embeds it" "run build" "^cargo build --message-format"
assert_contains "builds the test binaries" "$(cat "$log")" "cargo test --workspace --no-run"
# The prune deletes what these did not report: each must add to the list.
assert_eq "all three builds report what they use" 3 "$(grep -c '^cargo .*--message-format=json' "$log")"
assert_contains "the prune reads that list" "$(cat "$log")" "prune-target target/debug target/debug/.live-artifacts"
assert_contains "scopes the feature to core" "$(cat "$log")" \
    "cargo build -p metafolder-core --features sync-config"
assert_before "renders the documentation before the sync" "doc build" "sync-config debug"
assert_before "builds the sync binary before running it" \
    "features sync-config" "sync-config debug"
# Pruning between two builds of different feature sets makes each look new and
# evict the other: all three go first, doc "Keeping the target directory small".
assert_before "builds the workspace before pruning" "^cargo build --message-format" "prune-target"
assert_before "builds the test binaries before pruning" "test --workspace --no-run" "prune-target"
assert_before "builds the sync-config core before pruning" "features sync-config" "prune-target"
assert_eq "the sync is the last step" "sync-config debug" "$(tail -n1 "$log")"

# A list left by an earlier run would keep what this one no longer uses.
assert_eq "the list holds this run only" 3 "$(grep -c message-from-this-run "$fake/target/debug/.live-artifacts")"
run dev
assert_eq "and is not appended to across runs" 3 "$(grep -c message-from-this-run "$fake/target/debug/.live-artifacts")"

# ── 3. install-headless: no GUI toolkit, and it says so ─────────────────────
printf 'webkit2gtk=0\ngtk3=0\nlibrsvg=0\nbwrap=0\n' >"$stub"
run install-headless; rc=$?
assert_eq "install-headless works without the GUI toolkit" 0 "$rc"
assert "installs the daemon" [ -x "$tmp/prefix/bin/metafolder-daemon" ]
assert "installs mf" [ -x "$tmp/prefix/bin/mf" ]
assert "does not install the GUI" [ ! -e "$tmp/prefix/bin/metafolder-gui" ]
assert_not "does not build the GUI" grep -q 'metafolder-gui' "$log"
assert_not "a partial build does not prune" grep -q 'prune-target' "$log"

run install; rc=$?
assert "install still requires the GUI toolkit" [ "$rc" -ne 0 ]
: >"$stub"

# The wiki needs node whichever way it is installed: sync-config refuses a
# checkout without the rendered documentation.
printf 'node=0\n' >"$stub"
run install-headless; rc=$?
assert "install-headless still requires node" [ "$rc" -ne 0 ]
: >"$stub"

# ── 4. on Windows (doc "Installing on Windows") ─────────────────────────────
# Windows sets OS=Windows_NT in every environment, which make reads; under Git
# Bash, cygpath gives the folders. The logon task and the PATH are
# windows-install.sh's (scripts/dev/test-windows-install.sh): here, only that
# the Makefile calls it around the copy, and where the copy goes.
cat >"$bin/cygpath" <<'STUB'
#!/usr/bin/env bash
[ "$1" = -u ] || exit 2
p=${2//\\//}; echo "/${p%%:*}" | tr 'A-Z' 'a-z' | tr -d '\n'; echo "${p#*:}"
STUB
chmod +x "$bin/cygpath"
cat >"$fake/scripts/dev/windows-install.sh" <<STUB
#!/usr/bin/env bash
there=no; [ -e "\$2/mf.exe" ] && there=yes
printf 'windows-install %s %s mf.exe=%s\n' "\$1" "\$2" "\$there" >>"$log"
STUB
chmod +x "$fake/scripts/dev/windows-install.sh"
for b in metafolder-daemon mf metafolder-gui metafolder-daemon-background; do
    touch "$fake/target/release/$b.exe"
done
rm -f "$fake/target/release/metafolder-daemon-background"

run_windows() {
    : >"$log"
    (cd "$fake" && PATH="$bin:$PATH" MF_CHECK_STUB="$stub" OS=Windows_NT \
        LOCALAPPDATA='C:\Users\u\AppData\Local' make --no-print-directory "$@" >"$tmp/out" 2>&1)
}
win_prefix="$tmp/winprefix"

run_windows PREFIX="$win_prefix" install; rc=$?
assert_eq "install succeeds on Windows" 0 "$rc"
for b in metafolder-daemon mf metafolder-gui metafolder-daemon-background; do
    assert "installs $b.exe" [ -e "$win_prefix/bin/$b.exe" ]
done
assert_contains "stops the daemon before replacing its programs" "$(cat "$log")" \
    "windows-install stop $win_prefix/bin"
assert_before "stops it before the copy" "windows-install stop" "windows-install register"
assert_contains "registers the logon task once they are in place" "$(cat "$log")" \
    "windows-install register $win_prefix/bin mf.exe=yes"

run_windows PREFIX="$win_prefix" install-headless; rc=$?
assert_eq "install-headless succeeds on Windows" 0 "$rc"
assert_contains "and starts the daemon with the session too" "$(cat "$log")" "windows-install register"

run_windows PREFIX="$win_prefix" uninstall; rc=$?
assert_eq "uninstall succeeds on Windows" 0 "$rc"
assert_contains "removes the task while the programs are still there" "$(cat "$log")" \
    "windows-install unregister $win_prefix/bin mf.exe=yes"
assert "removes the programs" [ ! -e "$win_prefix/bin/mf.exe" ]
assert "the launcher too" [ ! -e "$win_prefix/bin/metafolder-daemon-background.exe" ]

# Where a user's programs go on Windows, not ~/.local.
run_windows help
assert_contains "installs under LOCALAPPDATA by default" "$(cat "$tmp/out")" \
    "PREFIX=/c/Users/u/AppData/Local/Programs/metafolder"

# Off Windows nothing of this runs.
run install
assert_not "no logon task off Windows" grep -q windows-install "$log"
assert "nor the launcher" [ ! -e "$tmp/prefix/bin/metafolder-daemon-background" ]

assert_summary
