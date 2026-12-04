#!/usr/bin/env bash
# Tests for scripts/dev/port-ci.sh against a stub `gh`: it starts a run of
# the Windows (or macOS) CI, waits for that run — not an older one — and brings
# its output back under target/<os>-ci/, even when the tests failed;
# windows-ci.sh is the same for Windows.

set -uo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# shellcheck source=lib/assert.sh
. "$repo/scripts/dev/lib/assert.sh"
script="$repo/scripts/dev/port-ci.sh"
windows_script="$repo/scripts/dev/windows-ci.sh"

mkdir -p "${TMPDIR:-/tmp}/metafolder-tests"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/metafolder-tests/port-ci.XXXXXX")
trap '[ -n "${KEEP:-}" ] || rm -rf "$tmp"' EXIT

# A checkout whose GitHub remote is pushed up to date.
work="$tmp/work"
git init -q -b main "$work"
git -C "$work" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one
git -C "$work" remote add origin2 git@github.com:someone/metafolder.git
git -C "$work" update-ref refs/remotes/origin2/main HEAD

# The stub: runs 100 exists; `workflow run` makes 101, which fails its tests.
mkdir -p "$tmp/bin"
cat >"$tmp/bin/gh" <<'GH'
#!/usr/bin/env bash
echo "gh $*" >>"$GH_STUB/calls"
newest=$(cat "$GH_STUB/newest" 2>/dev/null || echo 100)
case "$1 $2" in
    "workflow run") echo 101 >"$GH_STUB/newest" ;;
    "run list") echo "$newest" ;;
    "run watch") exit 1 ;;
    "run view")
        case " $* " in
            *" --log-failed "*) echo "cargo test: 2 failed" ;;
            *) echo '{"conclusion":"failure","headSha":"abc"}' ;;
        esac ;;
    "run download")
        dir=${!#}
        mkdir -p "$dir/ci"
        printf 'test result\n  FAILED — 3400 passed, 2 failed\n' >"$dir/ci/tests.log" ;;
esac
GH
chmod +x "$tmp/bin/gh"

run_script() { # <script> <arguments...>
    local s=$1
    shift
    rm -rf "$tmp/stub"
    mkdir -p "$tmp/stub"
    (cd "$work" && PATH="$tmp/bin:$PATH" GH_STUB="$tmp/stub" bash "$s" "$@" >"$tmp/out" 2>&1)
}
run() { run_script "$script" "$@"; }

run
assert_eq "it says the tests failed" 1 "$?"
calls=$(cat "$tmp/stub/calls")
assert_contains "it starts the workflow on main" "$calls" "workflow run windows.yml --ref main -R someone/metafolder"
assert_contains "it waits for the run it started" "$calls" "run watch 101"
assert_not "not for the older one" grep -q "run watch 100" "$tmp/stub/calls"
out="$work/target/windows-ci"
assert "it brings the tests' output back" test -s "$out/101/ci/tests.log"
assert "and the failed steps" test -s "$out/101/failed-steps.log"
assert "and what the run was" test -s "$out/101/run.json"
assert_eq "latest names that run" 101 "$(readlink "$out/latest")"
assert_contains "it prints the totals" "$(cat "$tmp/out")" "3400 passed, 2 failed"

# --last fetches the newest run without starting one.
run --last
assert_not "--last starts nothing" grep -q "workflow run" "$tmp/stub/calls"
assert_contains "--last fetches the newest run" "$(cat "$tmp/stub/calls")" "run download 100"

# A local main ahead of the remote: the CI would test something else.
git -C "$work" -c user.name=t -c user.email=t@t commit -q --allow-empty -m two
run
assert_eq "an unpushed main is refused" 2 "$?"
assert_contains "saying why" "$(cat "$tmp/out")" "push"
assert_not "and starting nothing" grep -q "workflow run" "$tmp/stub/calls"

# --os macos: the macOS workflow, its own output directory.
git -C "$work" update-ref refs/remotes/origin2/main HEAD
run --os macos
assert_eq "macos: it says the tests failed" 1 "$?"
assert_contains "macos: it starts the macOS workflow" "$(cat "$tmp/stub/calls")" "workflow run macos.yml --ref main"
assert "macos: its output under target/macos-ci" test -s "$work/target/macos-ci/101/ci/tests.log"
assert_contains "macos: it names itself" "$(cat "$tmp/out")" "macos-ci: run 101"

run --os plan9
assert_eq "an unknown system is refused" 2 "$?"
assert_not "starting nothing" test -e "$tmp/stub/calls"

# windows-ci.sh is port-ci.sh --os windows.
run_script "$windows_script" --last
assert_contains "windows-ci.sh: the Windows workflow" "$(cat "$tmp/stub/calls")" "run list --workflow windows.yml"
assert "windows-ci.sh: under target/windows-ci" test -s "$work/target/windows-ci/101/ci/tests.log"

assert_summary
