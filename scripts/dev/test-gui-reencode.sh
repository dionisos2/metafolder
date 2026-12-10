#!/usr/bin/env bash
# Tests for scripts/shipped/gui-reencode.sh, against a real daemon with only
# `mf gui …` stubbed (scripts/dev/lib/daemon-fixture.sh) and a real, sandboxed
# re-encoding of one-second clips (doc "Re-encoding a video").
#
# Exits 77 (skipped) when the binaries are not built, or when this machine
# cannot re-encode at all (no ffmpeg, no bubblewrap).
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
cd "$HERE/../.." || exit 1
# shellcheck source=lib/daemon-fixture.sh
source "$HERE/lib/daemon-fixture.sh"
# shellcheck source=lib/assert.sh
source "$HERE/lib/assert.sh"

if ! df_available; then
    echo "SKIP: ${_DF_BIN}/metafolder-daemon or mf not built (run make dev)"
    exit 77
fi
if ! command -v ffmpeg >/dev/null || ! bwrap --ro-bind / / true 2>/dev/null; then
    echo "SKIP: ffmpeg or a working bubblewrap is missing: nothing can be re-encoded"
    exit 77
fi
if ! df_start; then
    echo "FAIL: the isolated daemon did not come up"
    tail -n 20 "$_DF_TMP/daemon.log"
    exit 1
fi

REENCODE="$HERE/../shipped/gui-reencode.sh"

REPO_DIR=$(mktemp -d "${TMPDIR:-/tmp}/mf-reenc.XXXXXX")
export XDG_CACHE_HOME="$REPO_DIR.cache"   # the script works under the cache
trap 'rm -rf "$REPO_DIR" "$XDG_CACHE_HOME"; _df_stop' EXIT
for name in slow fine; do
    ffmpeg -v error -f lavfi -i testsrc=duration=1:size=128x96:rate=10 \
        -c:v libvpx-vp9 -b:v 100k "$REPO_DIR/$name.webm" || exit 1
done
printf 'notes' >"$REPO_DIR/notes.txt"
df_init_repo "$REPO_DIR"
df_hybrid "$DF_REPO"

uuid_at() { df_mf metarecord -q "mfr_path:value = \"$1\"" get 2>/dev/null | head -n1; }
field_of() { df_mf metarecord -i "$1" field get "$2" 2>/dev/null; }
SLOW=$(uuid_at slow.webm)
FINE=$(uuid_at fine.webm)
assert "fixture: both clips are recorded" [ -n "$SLOW" ] && [ -n "$FINE" ]
df_mf metarecord -i "$SLOW" field set rating:int=5 >/dev/null

run() { # <args...>  — the script, which must finish cleanly
    local out rc=0
    out=$(bash "$REENCODE" "$@" 2>&1) || rc=$?
    assert "gui-reencode $*: finishes cleanly" [ "$rc" -eq 0 ]
    assert "gui-reencode $*: reports no error" [ "$(printf '%s\n' "$out" | grep -c '^error:')" -eq 0 ]
    [ "$rc" -eq 0 ] || printf '%s\n' "$out" | tail -n 5 | sed 's/^/     /'
    LAST_OUT=$out
}

# ── Only what plays badly, by default ─────────────────────────────────────────
hy_reset
hy_slow slow.webm
run --codec h264 --height 48 'mfr_type = "file"'
NEW=$(uuid_at slow.48p.h264.mkv)
assert "slow: re-encoded beside its original" [ -f "$REPO_DIR/slow.48p.h264.mkv" ]
assert "slow: the new file has its record" [ -n "$NEW" ]
assert_eq "slow: the copy keeps the original's fields" 5 "$(field_of "$NEW" rating)"
assert_eq "slow: the copy says what it was made from" "$SLOW" "$(field_of "$NEW" reencoded_from)"
assert_eq "slow: the original names its re-encoding" "$NEW" "$(field_of "$SLOW" reencoded_as)"
assert "slow: the original stays" [ -f "$REPO_DIR/slow.webm" ]
assert_not "fine: a video that plays is left alone" [ -e "$REPO_DIR/fine.48p.h264.mkv" ]
assert "the probe was asked per video, never of another file" \
    [ "$(hy_log | grep -c '^gui media-probe')" -eq 2 ]
assert "nothing is left in the work directory" \
    [ -z "$(find "$XDG_CACHE_HOME" -type f 2>/dev/null)" ]

# ── Again: neither the original nor its re-encoding is taken twice ────────────
hy_reset
hy_slow slow.webm slow.48p.h264.mkv
run --codec h264 --height 48 'mfr_type = "file"'
assert_contains "again: nothing to do" "$LAST_OUT" "nothing to re-encode"
assert_eq "again: still one re-encoding" "$NEW" "$(field_of "$SLOW" reencoded_as)"

# ── --all, and the questions: the scope, the codec, the size ──────────────────
hy_reset
hy_query 'mfr_type = "file"'
hy_input q a k            # the list's query; H.264; size kept
run --all
assert "all: a video that plays is re-encoded too" [ -f "$REPO_DIR/fine.h264.mkv" ]
FINE_NEW=$(uuid_at fine.h264.mkv)
assert_eq "all: tied to its original" "$FINE" "$(field_of "$FINE_NEW" reencoded_from)"
assert_eq "all: its size kept" 96 \
    "$(ffprobe -v error -select_streams v:0 -show_entries stream=height -of csv=p=0 "$REPO_DIR/fine.h264.mkv")"

# ── A name already taken: reported, nothing overwritten ───────────────────────
TAKEN=$(mktemp -d "${TMPDIR:-/tmp}/mf-reenc-taken.XXXXXX")
cp "$REPO_DIR/fine.webm" "$TAKEN/clip.webm"
printf 'mine' >"$TAKEN/clip.48p.h264.mkv"
df_init_repo "$TAKEN"
export HYBRID_REPO="$DF_REPO"
hy_reset
rc=0
out=$(bash "$REENCODE" --all --codec h264 --height 48 'mfr_type = "file"' 2>&1) || rc=$?
assert "taken: the run says it failed" [ "$rc" -ne 0 ]
assert_contains "taken: names the file" "$out" "clip.48p.h264.mkv already exists"
assert_eq "taken: nothing overwritten" mine "$(cat "$TAKEN/clip.48p.h264.mkv")"
rm -rf "$TAKEN"

assert_summary
