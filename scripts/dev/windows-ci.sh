#!/usr/bin/env bash
# Runs the Windows CI (.github/workflows/windows.yml) on GitHub and brings its
# output back into the checkout, for a session that has no GitHub keys (doc
# "Platform"). Run it where `gh` is logged in — the host, not the container:
#
#   scripts/dev/windows-ci.sh            # start a run on main, wait, fetch it
#   scripts/dev/windows-ci.sh --last     # fetch the newest run, start nothing
#   scripts/dev/windows-ci.sh --ref BR   # a run on branch BR (pushed first)
#
# The run's files land in target/windows-ci/<run id>/ — tests.log (the totals
# and the failed tests, from run-tests.sh), port-probe.txt (the port's
# measures, from the port_probe example), disk.txt, failed-steps.log,
# run.json — and target/windows-ci/latest points at the last one fetched.
#
# Exit status: 0 the tests passed, 1 they failed (the files are fetched
# anyway), 2 nothing was run (no gh, the branch not pushed…).
#
# WINDOWS_CI_REMOTE names the GitHub remote (default: origin2).

set -uo pipefail

repo=$(git rev-parse --show-toplevel) || exit 2
cd "$repo" || exit 2

remote=${WINDOWS_CI_REMOTE:-origin2}
ref=main
last=false
while [ $# -gt 0 ]; do
    case "$1" in
        --last) last=true ;;
        --ref) shift; ref=${1:?--ref needs a branch} ;;
        -h|--help) sed -n '2,18p' "$0" | sed 's/^# \?//'; exit 0 ;;
        *) echo "windows-ci: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done

die() { echo "windows-ci: $*" >&2; exit 2; }

command -v gh >/dev/null || die "needs the GitHub CLI, gh, logged in (gh auth login)"

# owner/name, from the remote's URL (git@github.com:o/n.git, https://github.com/o/n).
url=$(git remote get-url "$remote" 2>/dev/null) || die "no remote $remote"
slug=${url#*github.com[:/]}
slug=${slug%.git}
[ "$slug" != "$url" ] || die "$remote is not a GitHub remote: $url"

workflow=windows.yml
newest() {
    gh run list --workflow "$workflow" --branch "$ref" --limit 1 -R "$slug" \
        --json databaseId --jq '.[0].databaseId // empty'
}

if $last; then
    id=$(newest)
    [ -n "$id" ] || die "no run of $workflow on $ref yet"
else
    # The CI tests what GitHub has: a local branch ahead of it would be
    # reported on as if it had been tested.
    local_sha=$(git rev-parse --verify -q "$ref") || die "no branch $ref"
    pushed_sha=$(git rev-parse --verify -q "$remote/$ref") || die "$ref was never pushed to $remote"
    [ "$local_sha" = "$pushed_sha" ] \
        || die "$ref is not what $remote has: push it first (git push $remote $ref)"
    before=$(newest)
    gh workflow run "$workflow" --ref "$ref" -R "$slug" || die "could not start the run"
    # The run appears in the list a few seconds after it is asked for.
    id=""
    for _ in $(seq 1 60); do
        id=$(newest)
        [ -n "$id" ] && [ "$id" != "$before" ] && break
        id=""
        sleep 2
    done
    [ -n "$id" ] || die "the run did not appear"
    echo "windows-ci: run $id started — https://github.com/$slug/actions/runs/$id"
fi

status=0
gh run watch "$id" -R "$slug" --exit-status --interval 60 >/dev/null || status=1

out="target/windows-ci"
rm -rf "${out:?}/$id"
mkdir -p "$out/$id"
gh run view "$id" -R "$slug" --json status,conclusion,headSha,createdAt,updatedAt,url \
    >"$out/$id/run.json" || true
gh run download "$id" -R "$slug" --dir "$out/$id" || echo "windows-ci: the run left no files" >&2
gh run view "$id" -R "$slug" --log-failed >"$out/$id/failed-steps.log" 2>/dev/null || true
ln -sfn "$id" "$out/latest"

echo "windows-ci: run $id — $out/$id/"
tests=$(find "$out/$id" -name tests.log -print -quit)
[ -n "$tests" ] && tail -n 30 "$tests"
exit "$status"
