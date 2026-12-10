#!/usr/bin/env bash
# Summary: Re-encode the videos the GUI plays badly, keeping their metadata.
# Re-encode videos into a codec the graphics card decodes, or at a smaller size,
# in the running metafolder GUI (doc "Re-encoding a video"). Each new file is
# put beside its original with a copy of the original's fields
# (doc "Copying a metarecord"), and the two are tied by references:
# `reencoded_as` on the original, `reencoded_from` on the copy.
#
# By default only the videos the GUI would play badly are taken — those its
# codec probe calls slow (`mf gui media-probe`); `--all` takes every video of
# the scope. A video that is itself a re-encoding, or that already has one, is
# left alone.
#
# The scope is a query (doc "A query is the scope"): the argument, or, without
# one, the checked selection or the query the list shows, asked. The codec and
# the size are asked when not given.
#
# Each video is re-encoded into a temporary directory under the cache, outside
# the repository, then put in place by `mf metarecord copy`: the watcher never
# sees a half-written file. A failure on one video is reported and the next one
# goes on.
#
# Usage: gui-reencode.sh [--all] [--codec hevc|h264|vp9] [--height N|keep] [<query>]

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=lib/mf-gui.sh
source "$HERE/lib/mf-gui.sh"

ALL=""
CODEC=""
HEIGHT=""
while [ $# -gt 0 ]; do
    case $1 in
        --all) ALL=1; shift ;;
        --codec) CODEC=${2:-}; shift 2 || mf_die "--codec needs a value" ;;
        --height) HEIGHT=${2:-}; shift 2 || mf_die "--height needs a value" ;;
        --) shift; break ;;
        -*) mf_die "usage: $0 [--all] [--codec hevc|h264|vp9] [--height N|keep] [<query>]" ;;
        *) break ;;
    esac
done
[ $# -le 1 ] || mf_die "usage: $0 [--all] [--codec hevc|h264|vp9] [--height N|keep] [<query>]"
case $CODEC in "" | hevc | h264 | vp9) ;; *) mf_die "unknown codec: $CODEC" ;; esac
case $HEIGHT in "" | keep | [1-9] | [1-9][0-9]*) ;; *) mf_die "not a height: $HEIGHT" ;; esac

mf_gui_bind_repo

# The scope, before anything else asks: both `mf gui` reads answer for what the
# focused workspace shows.
if [ $# -eq 1 ]; then
    SCOPE=$1
else
    SCOPE=$(mf_gui_default_scope "Folder to re-encode: ") || mf_die "cancelled"
fi

if [ -z "$CODEC" ]; then
    case "$(mf_gui_ask "Re-encode into:   [h] HEVC   [a] H.264   [v] VP9   [q] stop" h a v q)" in
        h) CODEC=hevc ;;
        a) CODEC=h264 ;;
        v) CODEC=vp9 ;;
        *) mf_die "cancelled" ;;
    esac
fi
if [ -z "$HEIGHT" ]; then
    case "$(mf_gui_ask "Size:   [k] keep   [1] 1080p   [7] 720p   [q] stop" k 1 7 q)" in
        k) HEIGHT=keep ;;
        1) HEIGHT=1080 ;;
        7) HEIGHT=720 ;;
        *) mf_die "cancelled" ;;
    esac
fi

mf_gui_read_root

# The last word, on the status bar of the workspace the script was run from: it
# opens no session of its own, so nothing moves it elsewhere.
finish() { # <text>
    mf_gui_report "$1"
}

# The videos of the scope: by their MIME type, or — a file the watcher recorded
# and no reconcile has read yet has none — by their extension. Neither a
# re-encoding nor an original that has one.
VIDEO='(mfr_mime MATCHES "^video/" OR (mfr_mime IS UNKNOWN AND mfr_path:value MATCHES "(?i)\.(webm|mkv|mp4|m4v|mov|avi|wmv|flv|ogv|ts|m2ts|mts|3gp)$"))'
PRED="mfr_type = \"file\" AND $VIDEO AND reencoded_from IS UNKNOWN AND reencoded_as IS UNKNOWN"

TMP=$(mktemp -d) || mf_die "cannot create a temporary directory"
trap 'rm -rf "$TMP" "${WORK:-}"' EXIT
mf_into "$TMP/videos" metarecord -q "$(mf_gui_scoped "$PRED")" get --resolve-tree mfr_path --tsv
VIDEOS=$(grep -c . "$TMP/videos" || true)
mf_check_scope_size "$VIDEOS" videos
[ "$VIDEOS" -gt 0 ] || { finish "no video to re-encode in the scope."; exit 0; }

# Which ones: those the GUI would play badly, unless --all.
: >"$TMP/todo"
checked=0
while IFS=$'\t' read -r uuid rel; do
    checked=$((checked + 1))
    if [ -n "$ALL" ]; then
        printf '%s\t%s\n' "$uuid" "$rel" >>"$TMP/todo"
        continue
    fi
    mf_gui_progress --done "$checked" --total "$VIDEOS" --phase "checking $rel"
    verdict=$(mf gui media-probe "$(mf_gui_abs_path "$rel")" 2>/dev/null) || verdict=""
    case $verdict in slow*) printf '%s\t%s\n' "$uuid" "$rel" >>"$TMP/todo" ;; esac
done <"$TMP/videos"
TODO=$(grep -c . "$TMP/todo" || true)
[ "$TODO" -gt 0 ] || { finish "every video of the scope plays smoothly: nothing to re-encode."; exit 0; }

# Under the cache, not /tmp: a re-encoded film takes gigabytes, and /tmp is
# often in memory.
CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/metafolder/reencode"
mkdir -p "$CACHE" || mf_die "cannot create $CACHE"
WORK=$(mktemp -d "$CACHE/run.XXXXXX") || mf_die "cannot create a directory under $CACHE"

# The new file's name: the original's, its extension replaced by the size and
# the codec — film.webm → film.1080p.hevc.mkv.
SUFFIX="$CODEC.mkv"
[ "$HEIGHT" = keep ] || SUFFIX="${HEIGHT}p.$SUFFIX"
HEIGHT_ARGS=()
[ "$HEIGHT" = keep ] || HEIGHT_ARGS=(--height "$HEIGHT")

# Turns `mf media reencode --progress` lines into the task bar's bar.
follow_progress() { # <index> <rel>
    local line pos all pct last=""
    while IFS= read -r line; do
        case $line in progress\ *) ;; *) continue ;; esac
        line=${line#progress }
        pos=${line%/*}
        all=${line#*/}
        pct=$(awk -v d="$pos" -v a="$all" 'BEGIN { if (a > 0) printf "%d", 100 * d / a; else print 0 }')
        [ "$pct" = "$last" ] && continue
        last=$pct
        mf_gui_progress --done "$1" --total "$TODO" --phase "$2 — $pct %"
    done
}

made=0
failed=()
i=0
while IFS=$'\t' read -r uuid rel; do
    i=$((i + 1))
    name=${rel##*/}
    new_name="${name%.*}.$SUFFIX"
    dest="$(mf_gui_abs_path "${rel%/*}")"
    dest="${dest%/}/$new_name"
    if [ -e "$dest" ]; then
        failed+=("$rel: $new_name already exists")
        continue
    fi
    out="$WORK/$new_name"
    rc=0
    mf media reencode "$(mf_gui_abs_path "$rel")" --out "$out" --codec "$CODEC" \
        "${HEIGHT_ARGS[@]}" --progress 2>"$WORK/err" | follow_progress "$i" "$rel" || rc=$?
    if [ "$rc" -ne 0 ]; then
        failed+=("$rel: $(tail -n 1 "$WORK/err")")
        rm -f "$out"
        continue
    fi
    rc=0
    new=$(mf metarecord -i "$uuid" copy --file "$out" --to "$dest" 2>"$WORK/err") || rc=$?
    if [ "$rc" -ne 0 ]; then
        failed+=("$rel: $(tail -n 1 "$WORK/err")")
        rm -f "$out"
        continue
    fi
    # The two references; the copy itself has neither (an original that had one
    # was left out of the scope).
    if ! mf metarecord -i "$new" field set "reencoded_from:ref=$uuid" >/dev/null 2>"$WORK/err" \
        || ! mf metarecord -i "$uuid" field add "reencoded_as:ref=$new" >/dev/null 2>"$WORK/err"; then
        failed+=("$rel: re-encoded as $new_name, but not tied to it: $(tail -n 1 "$WORK/err")")
        continue
    fi
    made=$((made + 1))
done <"$TMP/todo"

summary="re-encoded $made of $TODO video(s) into $SUFFIX"
for f in "${failed[@]}"; do
    mf_gui_report "error: $f"
done
[ ${#failed[@]} -eq 0 ] || summary="$summary; ${#failed[@]} failed (see the messages)"
finish "$summary."
[ ${#failed[@]} -eq 0 ]
