#!/usr/bin/env bash
# Runs every static check the project has, in increasing order of cost, and
# prints one summary line per check.
#
#   scripts/dev/check.sh              # the standard pass
#   scripts/dev/check.sh --lax        # clippy warnings stay warnings (for work in progress)
#   scripts/dev/check.sh --coverage   # also measure test coverage (slow, ~9 GiB in target/)
#
# Checks, and what each is for:
#
#   fmt         rustfmt over the workspace (rustfmt.toml). The tree is
#               formatted, and enforcing it here is what stops a stray
#               `cargo fmt` from burying a real change under a reformatting
#               diff — which is exactly how this check came to exist.
#   clippy      lints rustc cannot see. Run with -D warnings: the tree is clean,
#               and the only way it stays clean is if the first new warning
#               fails the build. --lax downgrades them while you work.
#   windows     clippy over the workspace for x86_64-pc-windows-gnu, the port's
#               guard while no Windows machine runs the tests (doc "Platform").
#               The bench is left out: a Linux tool. Skipped where the target
#               or the mingw-w64 C compiler (LMDB, libgit2) is not installed.
#   macos       the same for x86_64-apple-darwin. No Apple SDK here: the C the
#               crates build goes to scripts/dev/fake-cc, which writes empty
#               objects (clippy links nothing). Skipped without the target.
#   test        the Rust workspace suite, via scripts/dev/run-tests.sh (which adds
#               the global total cargo never prints).
#   scripts     the shipped GUI helper scripts (the ones reachable from the
#               GUI's `script:run`), driven against a mocked `mf` CLI + GUI and
#               a throwaway daemon. Reported as skipped if the binaries are not
#               built.
#   tooling     the project's own build/check/prune scripts (check-deps,
#               prune-target, run-tests), against stubbed probes.
#   wiki        the documentation (docs/wiki/): links, fields, catalogs, and the
#               notes the code cites.
#   types       tsc --noEmit + svelte-check over the GUI frontend (the latter
#               is the only thing that reads .svelte at all). Nothing else runs
#               a compiler: vite strips the types without checking them.
#               svelte-check runs --fail-on-warnings: the tree is clean, and an
#               a11y or dead-CSS regression is worth failing on.
#   frontend    the vitest suite + JS coverage. The thresholds are a ratchet at
#               the measured floor; raise them as the panels get tested.
#   lint        ESLint over the GUI's JS/TS/Svelte, with type-aware rules
#               (eslint.config.js). Catches what tsc will not: a floating
#               promise, an async handler where a void return is expected.
#   deny        dependency vulnerabilities, licenses and sources (deny.toml).
#               Every ignored advisory is justified in that file.
#   hakari      the workspace-hack crate matches the manifests.
#   semgrep     the project invariants no type checker can express
#               (.semgrep/invariants.yml) — writes go through log::Writer,
#               background tasks hold Weak<RepoState>, decoders run sandboxed,
#               panels query their Shadow root, reconcile never writes
#               mfr_path = Nothing.
#
# target/ is not pruned here (see disk_warning below); a disk with less than
# METAFOLDER_CHECK_MIN_FREE_GIB (default 10) GiB free is announced instead.
#
# A missing optional tool (cargo-deny, cargo-hakari, semgrep, cargo-llvm-cov) is reported as
# SKIP with its install line, not as a failure — but a skipped check has
# verified nothing, so the summary says so out loud.

set -uo pipefail   # NOT -e: every check must run, even after one fails.

# `set -e` is deliberately off below, so the `cd` guards itself: without git,
# `repo` is empty, `cd ""` succeeds as a no-op, and every check would silently
# run against whatever directory the caller happened to be in.
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
cd "$repo" || exit 1

strict=true
coverage=false
for arg in "$@"; do
    case "$arg" in
        --lax) strict=false ;;
        --coverage) coverage=true ;;
        -h|--help) sed -n '2,/^[^#]/p' "$0" | sed -n '/^#/s/^# \?//p'; exit 0 ;;
        *) echo "unknown option: $arg (try --help)" >&2; exit 2 ;;
    esac
done

# Terminal colours, but only when writing to one.
if [ -t 1 ]; then
    red=$'\e[31m'; green=$'\e[32m'; yellow=$'\e[33m'; bold=$'\e[1m'; off=$'\e[0m'
else
    red=''; green=''; yellow=''; bold=''; off=''
fi

log=$(mktemp -d)
trap 'rm -rf "$log"' EXIT

failed=()
skipped=()

# run <name> <command...> — runs the command, keeps its output, prints a verdict.
run() {
    local name=$1; shift
    printf '%s┄ %-10s%s' "$bold" "$name" "$off"
    if "$@" >"$log/$name" 2>&1; then
        printf '%s ok%s\n' "$green" "$off"
        return 0
    fi
    printf '%s FAILED%s\n' "$red" "$off"
    failed+=("$name")
    return 1
}

# run_skippable <name> <command...> — run, for a suite whose exit status 77 means
# it verified nothing; the first SKIP line of its output is the reason.
run_skippable() {
    local name=$1 rc=0; shift
    printf '%s┄ %-10s%s' "$bold" "$name" "$off"
    "$@" >"$log/$name" 2>&1 || rc=$?
    case "$rc" in
        0) printf '%s ok%s\n' "$green" "$off" ;;
        77)
            printf '%s skipped%s — %s\n' "$yellow" "$off" "$(grep -m1 '^SKIP' "$log/$name")"
            skipped+=("$name")
            ;;
        *)
            printf '%s FAILED%s\n' "$red" "$off"
            failed+=("$name")
            ;;
    esac
}

skip() {
    local name=$1 reason=$2
    printf '%s┄ %-10s%s%s skipped%s — %s\n' "$bold" "$name" "$off" "$yellow" "$off" "$reason"
    skipped+=("$name")
}

# target/ is never pruned here: clippy and the tests are not every universe
# make dev builds, so a prune now would evict the others and they
# would be rebuilt every run. A target/ left to grow ends with a test dying on
# "No space left on device" (38 GB on 28 Sept. 2026), so say it out loud —
# before the tests, where it would fail, and again in the summary.
min_free_gib=${METAFOLDER_CHECK_MIN_FREE_GIB:-10}
disk_warning() {
    mkdir -p target
    local free_gib
    free_gib=$(df -Pk target | awk 'NR == 2 { print int($4 / 1048576) }')
    [ -n "$free_gib" ] && [ "$free_gib" -lt "$min_free_gib" ] || return 0
    echo "${yellow}${free_gib} GiB free on the disk holding target/${off} — reclaim with" \
        "make dev, which prunes, or cargo clean"
}

echo "${bold}metafolder — static checks${off}"
disk_warning
echo

# ── formatting ───────────────────────────────────────────────────────────────
# rustfmt ships with the toolchain, but a minimal install can lack it.
if cargo fmt --version >/dev/null 2>&1; then
    run fmt cargo fmt --all --check
else
    skip fmt "run: rustup component add rustfmt"
fi

# ── clippy ───────────────────────────────────────────────────────────────────
if $strict; then
    run clippy cargo clippy --workspace --all-targets -- -D warnings
else
    run clippy cargo clippy --workspace --all-targets
    # Surface the warning count even when the check passes: silent drift is how
    # a codebase ends up with hundreds of them.
    # Count the warnings themselves, not cargo's "generated N warnings" recaps.
    warnings=$(grep -E '^warning: ' "$log/clippy" | grep -cvE 'generated [0-9]+ warning' || true)
    if [ "${warnings:-0}" -gt 0 ]; then
        # cargo only re-emits warnings for the crates it recompiled, so this is
        # a floor, not a total. `cargo clean` first for the real number.
        echo "             ${yellow}${warnings} warning(s)${off} in the crates rebuilt just now — list them with: cargo clippy --workspace --all-targets"
    fi
fi

# ── windows ──────────────────────────────────────────────────────────────────
win=x86_64-pc-windows-gnu
if rustup target list --installed 2>/dev/null | grep -qx "$win" \
        && command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
    if $strict; then
        run windows cargo clippy --workspace --exclude metafolder-bench --all-targets \
            --target "$win" -- -D warnings
    else
        run windows cargo clippy --workspace --exclude metafolder-bench --all-targets \
            --target "$win"
    fi
else
    skip windows "run: rustup target add $win, and install mingw-w64-gcc"
fi

# ── macos ────────────────────────────────────────────────────────────────────
mac=x86_64-apple-darwin
if rustup target list --installed 2>/dev/null | grep -qx "$mac"; then
    lints=(-- -D warnings)
    $strict || lints=()
    CC_x86_64_apple_darwin="$repo/scripts/dev/fake-cc" AR_x86_64_apple_darwin=ar \
        run macos cargo clippy --workspace --exclude metafolder-bench --all-targets \
        --target "$mac" "${lints[@]}"
else
    skip macos "run: rustup target add $mac"
fi

# ── tests ────────────────────────────────────────────────────────────────────
run test bash "$repo/scripts/dev/run-tests.sh"
# One "ok" hides forty suites: surface the wrapper's global total either way.
sed -n 's/^  \(ok\|FAILED\) — /             /p' "$log/test"

# ── shipped-script tests (the `mf` CLI + GUI mocked, then a throwaway daemon) ─
run_skippable scripts bash "$repo/scripts/dev/test-shipped-scripts.sh"

# ── tooling tests (the scripts that build/check/prune the tree itself) ────────
run tooling bash "$repo/scripts/dev/test-tooling.sh"

# ── documentation wiki (docs/wiki/): links, fields, catalogs, code citations ──
if command -v node >/dev/null 2>&1; then
    run wiki bash "$repo/scripts/dev/doc" check
else
    skip wiki "install node"
fi

# node_modules lives at the repo root: the frontend is an npm workspace member.
if [ -d node_modules ]; then
    run types npm --prefix crates/gui/frontend run typecheck
    run frontend npm --prefix crates/gui/frontend test
    run lint npx eslint .
else
    skip types "run: npm install"
    skip frontend "run: npm install"
    skip lint "run: npm install"
fi

# ── dependency audit ─────────────────────────────────────────────────────────
if cargo deny --version >/dev/null 2>&1; then
    run deny cargo deny check
else
    skip deny "run: cargo install cargo-deny"
fi

# ── workspace-hack ───────────────────────────────────────────────────────────
# Out of date, `-p` builds drift back to their own variants of the dependencies
# (doc "Keeping the target directory small"), which nothing else would notice.
if cargo hakari --version >/dev/null 2>&1; then
    run hakari bash -c 'cargo hakari generate --diff && cargo hakari manage-deps --dry-run'
else
    skip hakari "run: cargo install cargo-hakari"
fi

# ── project invariants ───────────────────────────────────────────────────────
if command -v semgrep >/dev/null 2>&1; then
    # semgrep exits 0 with findings unless told otherwise.
    run semgrep semgrep scan --error --quiet --metrics=off \
        --config .semgrep/invariants.yml --exclude=target
else
    skip semgrep "run: pipx install semgrep"
fi

# ── coverage (opt-in: slow, and it doubles the size of target/) ───────────────
if $coverage; then
    if cargo llvm-cov --version >/dev/null 2>&1; then
        if run coverage cargo llvm-cov --workspace --summary-only; then
            grep -E '^TOTAL' "$log/coverage" | awk '{printf "             regions %s, lines %s\n", $4, $10}'
        fi
    else
        skip coverage "run: cargo install cargo-llvm-cov"
    fi
fi

# ── summary ──────────────────────────────────────────────────────────────────
echo
disk_warning
if [ ${#failed[@]} -gt 0 ]; then
    echo "${red}${bold}${#failed[@]} check(s) failed: ${failed[*]}${off}"
    for name in "${failed[@]}"; do
        echo
        echo "${bold}── $name ──${off}"
        tail -30 "$log/$name"
    done
    exit 1
fi

if [ ${#skipped[@]} -gt 0 ]; then
    echo "${green}all checks passed${off}, but ${yellow}${#skipped[@]} were skipped (${skipped[*]}) and verified nothing${off}"
    exit 0
fi

echo "${green}${bold}all checks passed${off}"
