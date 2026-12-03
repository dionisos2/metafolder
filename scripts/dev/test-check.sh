#!/usr/bin/env bash
# Tests for scripts/dev/check.sh — the disk-space warning, the verdict of a suite
# that ran nothing, and the help.
#
# check.sh never prunes target/ (pruning after clippy and the tests, without
# the plain build and the sync-config core, would evict those universes every
# run: see make dev), so a target/ that grows until a test dies on
# "No space left on device" has to be announced instead. The checks
# themselves run against stubs: what is asserted is the warning.

set -uo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# shellcheck source=lib/assert.sh
. "$repo/scripts/dev/lib/assert.sh"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/metafolder-tests/check.XXXXXX" 2>/dev/null) \
    || { mkdir -p "${TMPDIR:-/tmp}/metafolder-tests"
         tmp=$(mktemp -d "${TMPDIR:-/tmp}/metafolder-tests/check.XXXXXX"); }
trap 'rm -rf "$tmp"' EXIT

fake="$tmp/repo"
bin="$tmp/bin"
mkdir -p "$fake/scripts/dev" "$fake/target" "$bin"
cp "$repo/scripts/dev/check.sh" "$repo/scripts/dev/fake-cc" "$fake/scripts/dev/"

# The repo-local suites check.sh runs: succeed, silently.
for s in run-tests.sh test-shipped-scripts.sh test-tooling.sh doc; do
    printf '#!/usr/bin/env bash\nexit 0\n' >"$fake/scripts/dev/$s"
done

# Every external: succeeds. `df` reports $FREE_KIB free, in its -P form.
for tool in cargo semgrep; do
    printf '#!/usr/bin/env bash\nexit 0\n' >"$bin/$tool"
done
cat >"$bin/git" <<STUB
#!/usr/bin/env bash
printf '%s\n' "$fake"
STUB
cat >"$bin/df" <<'STUB'
#!/usr/bin/env bash
echo "Filesystem 1024-blocks Used Available Capacity Mounted on"
echo "/dev/x 100000000 1 $FREE_KIB 99% /"
STUB
chmod +x "$bin"/*

run() { # <free KiB>
    (cd "$fake" && FREE_KIB=$1 TARGETS="x86_64-pc-windows-gnu x86_64-apple-darwin" PATH="$bin:$PATH" \
        bash scripts/dev/check.sh 2>&1)
}

# ── 1. plenty of room: no warning ────────────────────────────────────────────
out=$(run $((200 * 1024 * 1024))); rc=$?
assert_eq "exits 0 with room to spare" 0 "$rc"
assert_not "no warning with room to spare" grep -q 'free on' <<<"$out"

# ── 2. nearly full: a warning naming the cure, and still a pass ──────────────
out=$(run $((3 * 1024 * 1024))); rc=$?
assert_eq "a nearly full disk is a warning, not a failure" 0 "$rc"
assert_contains "the warning says how much is left" "$out" "3 GiB free on"
assert_contains "the warning names the cure" "$out" "make dev"

# ── 2b. the workspace-hack is checked against the manifests ─────────────────
assert_contains "the suite runs the hakari check" "$out" "hakari"

# ── 2c. the Windows build is checked where its target is installed ─────────
# cargo logs its arguments; rustup lists the targets $TARGETS names.
cat >"$bin/cargo" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$tmp/cargo.log"
exit 0
STUB
cat >"$bin/rustup" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' $TARGETS
STUB
printf '#!/usr/bin/env bash\nexit 0\n' >"$bin/x86_64-w64-mingw32-gcc"
chmod +x "$bin"/*
: >"$tmp/cargo.log"
out=$(cd "$fake" && FREE_KIB=$((200 * 1024 * 1024)) TARGETS="x86_64-unknown-linux-gnu x86_64-pc-windows-gnu" \
    PATH="$bin:$PATH" bash scripts/dev/check.sh 2>&1); rc=$?
assert_eq "with the Windows target the pass succeeds" 0 "$rc"
assert_contains "it checks every crate for Windows" "$(cat "$tmp/cargo.log")" \
    "clippy --workspace --exclude metafolder-bench --all-targets --target x86_64-pc-windows-gnu"
out=$(cd "$fake" && FREE_KIB=$((200 * 1024 * 1024)) TARGETS="x86_64-unknown-linux-gnu" \
    PATH="$bin:$PATH" bash scripts/dev/check.sh 2>&1); rc=$?
assert_eq "without it the pass still succeeds" 0 "$rc"
assert_contains "it is skipped, naming the install" "$out" "rustup target add x86_64-pc-windows-gnu"

# ── 2d. the macOS build is checked where its target is installed ──────────
# No Apple toolchain here: the C the crates build (LMDB) goes to a stand-in
# compiler, since clippy links nothing.
cat >"$bin/cargo" <<STUB
#!/usr/bin/env bash
printf '%s CC=%s\n' "\$*" "\${CC_x86_64_apple_darwin:-}" >>"$tmp/cargo.log"
exit 0
STUB
chmod +x "$bin/cargo"
: >"$tmp/cargo.log"
out=$(cd "$fake" && FREE_KIB=$((200 * 1024 * 1024)) TARGETS="x86_64-unknown-linux-gnu x86_64-apple-darwin" \
    PATH="$bin:$PATH" bash scripts/dev/check.sh 2>&1); rc=$?
assert_eq "with the macOS target the pass succeeds" 0 "$rc"
assert_contains "it checks every crate for macOS, C through the stand-in" "$(cat "$tmp/cargo.log")" \
    "clippy --workspace --exclude metafolder-bench --all-targets --target x86_64-apple-darwin -- -D warnings CC=$fake/scripts/dev/fake-cc"
out=$(cd "$fake" && FREE_KIB=$((200 * 1024 * 1024)) TARGETS="x86_64-unknown-linux-gnu" \
    PATH="$bin:$PATH" bash scripts/dev/check.sh 2>&1); rc=$?
assert_contains "without it macOS is skipped, naming the install" "$out" "rustup target add x86_64-apple-darwin"

# The stand-in writes the object it is asked for, in either spelling cc-rs
# uses (it may take an unknown compiler for MSVC), and succeeds.
assert_eq "the stand-in compiler succeeds" 0 \
    "$(bash "$repo/scripts/dev/fake-cc" -c x.c -o "$tmp/a.o"; echo $?)"
assert "it writes the -o object" test -f "$tmp/a.o"
bash "$repo/scripts/dev/fake-cc" -nologo "-Fo$tmp/b.o" -c x.c
assert "it writes the -Fo object" test -f "$tmp/b.o"
bash "$repo/scripts/dev/fake-cc" -c x.c "-o$tmp/c.o"
assert "it writes a joined -o object" test -f "$tmp/c.o"

# ── 3. the threshold can be moved ────────────────────────────────────────────
out=$(cd "$fake" && FREE_KIB=$((3 * 1024 * 1024)) METAFOLDER_CHECK_MIN_FREE_GIB=2 \
    PATH="$bin:$PATH" bash scripts/dev/check.sh 2>&1)
assert_not "under a lower threshold, no warning" grep -q 'free on' <<<"$out"

# ── 4. a suite that verified nothing is not an "ok" ──────────────────────────
printf '#!/usr/bin/env bash\necho "SKIP: not built"\nexit 77\n' \
    >"$fake/scripts/dev/test-shipped-scripts.sh"
out=$(run $((200 * 1024 * 1024))); rc=$?
assert_eq "a skipped suite does not fail the pass" 0 "$rc"
assert_contains "it is reported as skipped, with its reason" "$out" "skipped"
assert_contains "the reason comes from the suite" "$out" "SKIP: not built"
assert_contains "the summary counts it" "$out" "skipped (scripts"

# Only that suite may say so: 77 from any other check is a plain failure.
printf '#!/usr/bin/env bash\nexit 77\n' >"$fake/scripts/dev/test-tooling.sh"
out=$(run $((200 * 1024 * 1024))); rc=$?
assert_eq "77 from another check fails" 1 "$rc"
printf '#!/usr/bin/env bash\nexit 0\n' >"$fake/scripts/dev/test-tooling.sh"

# A real failure of that suite stays one.
printf '#!/usr/bin/env bash\nexit 1\n' >"$fake/scripts/dev/test-shipped-scripts.sh"
out=$(run $((200 * 1024 * 1024))); rc=$?
assert_eq "a failing suite fails the pass" 1 "$rc"

# ── 5. --help is the whole header, and the header names every check ──────────
help=$(bash "$repo/scripts/dev/check.sh" --help)
assert_contains "--help reaches the end of the header" "$help" "verified nothing"
assert_not "--help stops at the header" grep -q 'set -uo pipefail' <<<"$help"
assert_not "--help prints no comment marker" grep -q '^#' <<<"$help"
for name in $(sed -n 's/^\s*\(run\|skip\) \([a-z]*\) .*/\2/p' "$repo/scripts/dev/check.sh" | sort -u); do
    assert_contains "the header describes $name" "$help" "$name"
done

assert_summary
