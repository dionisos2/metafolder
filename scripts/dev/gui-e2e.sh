#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
# The predicates handed to until_ok and assert are only ever called through them.
# shellcheck disable=SC2329
# End-to-end tests of the GUI's commands (doc "Testing the GUI end to end").
#
# Boots an isolated daemon (scripts/dev/lib/daemon-fixture.sh: private auth-token
# dir, empty config, ephemeral port) and a real `metafolder-gui` on top of it,
# then runs each scenario through the scripting API: `mf gui command` types a
# command as the command input would, and `mf gui status-bar` / `mf gui
# messages` read back what it *said*. Nothing here looks at pixels, so a change
# of style never breaks a scenario; a change of wording or behaviour does.
#
# What it covers that `cargo test` cannot: the whole chain shell dispatcher →
# Tauri `invoke` → `#[tauri::command]` → daemon → state.
#
# The GUI runs on a private X server (Xvfb) when there is one, so its window
# never shows on the user's desktop. The keyboard scenarios (prompt history
# keybindings open-with) need it and xdotool: they press keys where no command
# reaches — the keybindings panel, the command input — and on a real display they
# would type into whatever the user is doing, or into the desktop's own
# shortcuts. They also need node and the inspector below, to know when a key has
# acted. Without all of them they are a loud SKIP.
#
# What only a mouse reaches (a tab's close button, the field editor's picker
# button, the keybindings panel's Remove) is clicked through WebKit's remote
# inspector (scripts/dev/lib/webview.mjs, node): by selector and text, never by
# coordinates. The inspector listens on loopback for the run's duration, open
# to any local process — a throwaway daemon, but the GUI runs shell commands.
# Without node, or an inspector that does not answer, those scenarios are a
# loud SKIP.
#
# All of that is the Linux driver's: the scenarios call only the functions of
# scripts/dev/lib/gui-driver.sh (keys, typed, drag, right_click_at, webview),
# and on Windows its other driver does the same through WebView2's DevTools
# protocol. GUI_E2E_DRIVER=linux|windows overrides the choice made by uname.
#
# Not part of check.sh: it needs a display, the WebView and a built frontend.
#
# Prerequisites:
#   - built binaries: cargo build -p metafolder-daemon -p metafolder-cli
#     -p metafolder-gui, and the frontend (npm --prefix crates/gui/frontend run
#     build) — make dev does all of it;
#   - the user configuration installed (metafolder-sync-config): the GUI reads
#     its panels and keybindings from ~/.config/metafolder/gui/;
#   - Xvfb (Arch: xorg-server-xvfb), else a display ($DISPLAY or
#     $WAYLAND_DISPLAY) and no keyboard scenario;
#   - xdotool, for the keyboard scenarios;
#   - node, for the keyboard and clicking ones, and for picking free ports.
#
# METAFOLDER_BIN_DIR (default target/debug) names the directory of the three
# binaries; scripts/dev/coverage.sh points it at instrumented ones, which is why
# the GUI is quit through its own `quit` command at the end and never killed:
# a killed process writes no coverage profile.
#
# Usage:  scripts/dev/gui-e2e.sh [--unsandboxed] [--keep-logs] [scenario...]
#   with no scenario, runs them all: undo-redo log-panel activity mass-delete duplicates duplicate-keep duplicate-walk orphans trash remove
#   field-keys reconcile ignore sync repos list tag-query folder-list panel-txn reveal layout script
#   script-escape script-sizes script-workspaces errors picker refs hierarchy hierarchy-form prompt history
#   keybindings keybindings-pick validate-keys open-with tab-close close-layout pick-button suggested-key config-files walk open-viewers
#   edit-text viewer-nav slideshow context-menu open-tree-node shell-line shell-cwd repos-memory help-keys help-cursor hints zoom order user-commands
#   settle macro clipboard saved-workspaces posters pdf-pages reencode, and
#   devtools last (it takes the inspector the clicking scenarios drive).
#   --unsandboxed  pass --allow-unsandboxed-webview to the GUI (a container
#                  that forbids WebKit's sandbox; never on real data)
#   --decode-in-webview  pass --decode-in-webview to the GUI: the web view
#                  decodes media, as off Linux (doc "Decoding media in the web
#                  view"); the posters scenario then checks that path
#   --keep-logs    keep the work directory (daemon.log, gui.log) on exit
#
# Exit status: 0 iff every assertion passed.

set -uo pipefail

cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)" || exit 2

GUI_BIN="${METAFOLDER_BIN_DIR:-target/debug}/metafolder-gui"
UNSANDBOXED=false
IN_WEBVIEW=false
KEEP_LOGS=false
SCENARIOS=()
for arg in "$@"; do
    case "$arg" in
        --unsandboxed) UNSANDBOXED=true ;;
        --keep-logs) KEEP_LOGS=true ;;
        --decode-in-webview) IN_WEBVIEW=true ;;
        -h | --help) sed -n '3,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
        -*) echo "error: unknown option $arg" >&2; exit 2 ;;
        *) SCENARIOS+=("$arg") ;;
    esac
done
# devtools runs last: opening the inspector inside the GUI takes the WebKit
# inspector the clicking scenarios drive (webview.mjs), and every click after it
# fails — forty tries of four seconds each.
[ ${#SCENARIOS[@]} -gt 0 ] \
    || SCENARIOS=(undo-redo log-panel activity mass-delete duplicates duplicate-keep duplicate-walk orphans trash remove field-keys reconcile ignore sync repos list folder-list panel-txn reveal layout script script-escape script-sizes script-workspaces
        errors picker refs hierarchy hierarchy-form prompt history keybindings keybindings-pick validate-keys open-with tab-close close-layout
        pick-button suggested-key walk open-viewers edit-text viewer-nav slideshow context-menu open-tree-node shell-line shell-cwd repos-memory
        help-keys help-cursor zoom refresh order user-commands settle macro paste clipboard saved-workspaces posters pdf-pages reencode devtools)

# shellcheck source=lib/daemon-fixture.sh
. scripts/dev/lib/daemon-fixture.sh
# shellcheck source=lib/assert.sh
. scripts/dev/lib/assert.sh
# shellcheck source=lib/gui-driver.sh
. scripts/dev/lib/gui-driver.sh

die() { echo "error: $*" >&2; exit 2; }

df_available && [ -x "$GUI_BIN" ] \
    || die "build first: cargo build -p metafolder-daemon -p metafolder-cli -p metafolder-gui"
command -v node >/dev/null || die "node is needed (free ports, the page, keys)"
case ${GUI_E2E_DRIVER:-$(uname -s)} in
    linux | Linux) driver_use linux ;;
    windows | MINGW* | MSYS* | CYGWIN*) driver_use windows ;;
    *) die "no driver for $(uname -s): GUI_E2E_DRIVER=linux|windows" ;;
esac
[ "$DRIVER" = windows ] || command -v Xvfb >/dev/null || [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ] \
    || die "no Xvfb and no display (\$DISPLAY / \$WAYLAND_DISPLAY)"

# The fixture moves XDG_RUNTIME_DIR to a private directory (its own auth
# tokens); a relative Wayland socket name would then point into it.
if [ -n "${WAYLAND_DISPLAY:-}" ] && [ "${WAYLAND_DISPLAY#/}" = "$WAYLAND_DISPLAY" ] \
    && [ -n "${XDG_RUNTIME_DIR:-}" ]; then
    export WAYLAND_DISPLAY="$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
fi

# The scenarios that write in bulk (activity, mass-delete) write to 30 records:
# past this threshold, whatever a calibration ships.
DF_MASS_WRITE_THRESHOLD=20
df_start || die "the daemon did not start"
WORK=$_DF_TMP
GUI_PORT=$(free_port)

cleanup() {
    [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
    driver_stop
    if $KEEP_LOGS; then
        [ -n "$_DF_DPID" ] && kill "$_DF_DPID" 2>/dev/null
        echo "logs kept in $WORK"
    else
        _df_stop
    fi
    return 0
}
trap cleanup EXIT

# A display of the run's own where the platform has one (Linux: Xvfb).
driver_display || die "no display of its own"

mfg() { "$_DF_MF" gui --gui-url "http://127.0.0.1:$GUI_PORT" "$@"; }

# The GUI reads a private copy of the installed configuration, so a scenario can
# install a script of its own and the user's edits to theirs (keybindings, a
# user command) cannot change an outcome. The rendered docs are only linked.
CONFIG_SRC=$(driver_config_root)
CONFIG_HOME="$WORK/config"
mkdir -p "$CONFIG_HOME/metafolder"
for part in cli core daemon gui scripts; do
    [ -d "$CONFIG_SRC/$part" ] && cp -R "$CONFIG_SRC/$part" "$CONFIG_HOME/metafolder/"
done
[ -d "$CONFIG_SRC/docs" ] && ln -s "$CONFIG_SRC/docs" "$CONFIG_HOME/metafolder/docs"
[ -d "$CONFIG_HOME/metafolder/gui" ] || die "no installed configuration in $CONFIG_SRC (metafolder-sync-config)"
mkdir -p "$CONFIG_HOME/metafolder/scripts"
# A script for the `script` scenario: one question, and what it got is said.
cat >"$CONFIG_HOME/metafolder/scripts/e2e-ask.sh" <<'SCRIPT'
#!/usr/bin/env bash
# Summary: e2e: asks for a key and says which one it got
if key=$(mf gui input y n); then
    mf gui message "e2e-ask: got $key"
else
    mf gui message "e2e-ask: no answer"
fi
SCRIPT
# A script for the `script-sizes` scenario: questions of every length, asked
# one after the other with its progress reported in between, as the shipped
# tag scripts do.
cat >"$CONFIG_HOME/metafolder/scripts/e2e-ask-many.sh" <<'SCRIPT'
#!/usr/bin/env bash
# Summary: e2e: asks a series of questions of different lengths
i=0
for prompt in "Short?" \
    "A much longer question, naming a file deep in a tree: /music/some artist/some album/01 - a track with a long title.flac — has it the tag genre/rock/progressive?" \
    "Again?" "Last one, of a middling length: keep it?"; do
    i=$((i + 1))
    mf gui progress --done "$i" --total 4 --phase "question $i" >/dev/null
    if [ "$i" = 2 ]; then keys="y n m s q left right up down"; else keys="y n"; fi
    # shellcheck disable=SC2086
    key=$(mf gui input --prompt "$prompt" $keys) || exit 1
    mf gui message "e2e-ask-many: $i got $key"
done
SCRIPT
# A panel for the `keybindings` scenario: it suggests a key for a command of
# its own, the way a panel's `addKeybinding` does. `e2e-keys:list` is the
# `panel-txn` scenario's: a panel command writing the list's query variables
# one by one.
mkdir -p "$CONFIG_HOME/metafolder/gui/panel-types/e2e-keys"
cat >"$CONFIG_HOME/metafolder/gui/panel-types/e2e-keys/index.html" <<'PANEL'
<p>e2e: a panel that suggests a key</p>
PANEL
cat >"$CONFIG_HOME/metafolder/gui/panel-types/e2e-keys/main.js" <<'PANEL'
export function mount(_root, metafolder) {
  void metafolder.commands.register('e2e-keys:ping', {
    label: 'e2e: say pinged',
    handler: (mf) => mf.statusBar.message('e2e: pinged', 60000),
  });
  void metafolder.addKeybinding('e2e-keys:ping', 'ctrl+alt+y');
  void metafolder.commands.register('e2e-keys:list', {
    label: 'e2e: list a folder, writing the variables one by one',
    args: [{ name: 'dir', prompt: () => 'Folder?' }],
    handler: async (mf, dir) => {
      await mf.workspace.set('metarecord-list:query', '');
      await mf.workspace.set('metarecord-list:normal-query', `mfr_path -> "/${dir}"`);
    },
  });
}
PANEL

gui_args=(--gui-port "$GUI_PORT" --daemon-port "$DF_PORT")
$UNSANDBOXED && gui_args+=(--allow-unsandboxed-webview)
$IN_WEBVIEW && gui_args+=(--decode-in-webview)
# What the GUI runs (scripts) finds this mf first; the GUI itself tells it which
# GUI and daemon to reach (doc "Scripting the GUI").
XDG_CONFIG_HOME="$CONFIG_HOME" PATH="$(cd "$(dirname "$_DF_MF")" && pwd):$PATH" \
    driver_start_gui "$WORK/gui.log" "$GUI_BIN" "${gui_args[@]}"

# Ready = the shell dispatches commands (its listener is the last thing it
# sets up), not merely the HTTP server answering.
ready=false
for _ in $(seq 1 120); do
    kill -0 "$GUI_PID" 2>/dev/null || break
    if mfg command --timeout-ms 1000 status:clear >/dev/null 2>&1; then
        ready=true
        break
    fi
    sleep 0.5
done
if ! $ready; then
    echo "error: the GUI did not become ready; its log:" >&2
    tail -n 20 "$WORK/gui.log" >&2
    exit 2
fi
# What the keyboard scenarios type into (sets KEYBOARD).
driver_attach

# ── helpers ──────────────────────────────────────────────────────────────────

WS=""

# new_repo <name> — a repository of its own under the work directory, empty of
# files until the scenario writes some, shown in a fresh focused workspace. The
# workspace shows the message panel: the metarecord list would select a record
# of its own once loaded, and the selection is what several commands act on.
new_repo() {
    local dir="$WORK/repos/$1"
    mkdir -p "$dir"
    df_init_repo "$dir"
    REPO_DIR=$dir
    WS=$(mfg workspace new --repo "$DF_REPO" --left message) || die "workspace new"
    mfg layout left "$WS" >/dev/null || die "layout left $WS"
}

# answering <yes|no> <invocation…> — a command typed into the focused
# workspace, every confirmation it asks answered so. LAST_QUESTIONS holds the
# questions (one per line), LAST_ERR what `mf gui command` reported, LAST_RC
# its exit status. A marker is posted first, so a command that reports nothing
# leaves the marker on the bar instead of passing on a stale message.
answering() {
    local answer=$1
    shift
    mfg message --workspace "$WS" "e2e: before $*" >/dev/null
    LAST_QUESTIONS=$(mfg command --timeout-ms 60000 --confirm "$answer" "$@" 2>"$WORK/err")
    LAST_RC=$?
    LAST_ERR=$(cat "$WORK/err")
}

# run <invocation…> — a command expected to ask nothing. It is still answered
# (no): a dialog left open would block every command after it, so an
# unexpected question fails here, naming itself, instead.
run() {
    answering no "$@"
    if [ -n "$LAST_QUESTIONS" ]; then
        fail=$((fail + 1))
        printf 'FAIL %s asked an unexpected confirmation (refused):\n%s\n' "$*" "$LAST_QUESTIONS"
    fi
}

# select_path <abs path> — show it in the left slot's viewer panel, which makes
# its metarecord the workspace's selection.
select_path() { mfg view left viewer --path "$1" >/dev/null || die "view viewer $1"; }

# show_panel <slot> <type> <invocation…> — shows a panel type and waits until it
# has mounted: until the `invocation` (one that loads, so the panel's data is
# there too) is known and resolves.
show_panel() {
    local slot=$1 type=$2
    shift 2
    # The rest is the invocation, whatever its number of words
    # (`view:refresh repos`).
    local command="$*"
    mfg view "$slot" "$type" >/dev/null || die "view $slot $type"
    # A generous timeout: it only retries a panel not mounted yet. A try given up on
    # goes on in the GUI, and a slow panel's next one would pile on top of it.
    for _ in $(seq 1 40); do
        mfg command --timeout-ms 120000 "$command" >/dev/null 2>&1 && return 0
        sleep 0.25
    done
    die "the $type panel never answered $command"
}

# record <abs path> — create the metarecord of a path (its parent recorded), print it.
record() { df_mf metarecord add --path "$1"; }

# ignore_count <uuid> — how many mf_ignore rows the metarecord has.
ignore_count() { df_mf metarecord -i "$1" field get mf_ignore 2>/dev/null | grep -c .; }

# gui_status <python expression> — evaluated over `mf gui status` as `s`.
gui_status() {
    mfg status | python3 -c 'import json, sys
s = json.load(sys.stdin)
print(eval(sys.argv[1]))' "$1"
}

# ws_count — how many workspaces the GUI holds.
ws_count() { gui_status 'len(s["workspaces"])'; }

# slot_ws <left|right> — the workspace a slot shows, None when hidden.
slot_ws() { gui_status "(s['layout']['$1'] or {}).get('workspace_id')"; }

# repo_named <name> — the uuid of the loaded repository so named, or nothing.
repo_named() {
    df_mf repo list | python3 -c 'import json, sys
print(next((r["repo_uuid"] for r in json.load(sys.stdin)
            if r["name"] == sys.argv[1] and not r.get("lost")), ""))' "$1"
}

# status_is <name> <kind> <glob> — the last status message, kind and text.
status_is() {
    local name=$1 kind=$2 glob=$3 got
    got=$(mfg status-bar --workspace "$WS")
    # shellcheck disable=SC2053 # the right-hand side is a glob on purpose
    if [[ $got == "$kind"$'\t'$glob ]]; then
        pass=$((pass + 1)); printf 'ok   %s\n' "$name"
    else
        fail=$((fail + 1)); printf 'FAIL %s\n       want: %s\t%s\n       got:  %s\n' \
            "$name" "$kind" "$glob" "$got"
    fi
}

# command_ok <name> — the last `run` resolved without an error.
command_ok() { assert_eq "$1" "0" "$LAST_RC"; }

# needs_keyboard <scenario> — false, and a loud SKIP, when keys cannot be
# pressed (the driver says what is missing). keys, typed: lib/gui-driver.sh.
needs_keyboard() {
    $KEYBOARD && inspector_answers && return 0
    printf 'SKIP %s: needs %s\n' "$1" "$DRIVER_KEYS_NEED"
    return 1
}

# needs_clicks <scenario> — false, and a loud SKIP, when nothing can click.
CLICKS=""
# Asked once: the inspector answers for the shell's page.
inspector_answers() {
    if [ -z "$CLICKS" ]; then
        CLICKS=false
        command -v node >/dev/null && webview ready >/dev/null 2>&1 && CLICKS=true
    fi
    $CLICKS
}
needs_clicks() {
    inspector_answers && return 0
    printf 'SKIP %s: needs %s\n' "$1" "$DRIVER_PAGE_NEED"
    return 1
}

# webview <action> <args…> — scripts/dev/lib/webview.mjs against this GUI
# (lib/gui-driver.sh). click <selector> [<text> [<inner selector> [<inner text>]]] clicks the one
# visible element so named, and fails, clicking nothing, unless exactly one
# matches: wrapped in until_ok, it waits for the element to appear.
click() { webview click "$@" >/dev/null 2>&1; }
# shows <selector> [<text>] — exactly one such element is visible.
shows() { webview text "$@" >/dev/null 2>&1; }
# reads <value> <selector…> — the element's text (an input's value) is <value>.
reads() {
    local want=$1
    shift
    [ "$(webview text "$@" 2>/dev/null)" = "$want" ]
}
# not_reads <value> <selector…> — one such element is shown, its text is not <value>.
not_reads() {
    local want=$1 got
    shift
    got=$(webview text "$@" 2>/dev/null) && [ "$got" != "$want" ]
}

# A key acts when the GUI gets to it, and what it does may finish later still (a
# field taking the focus, a question opening). Keys that depend on it wait for the
# state it leaves, never for a duration: on a loaded machine any duration is short.
COMMAND_LINE='.command-input input'
# focused <selector…> — that element holds the keyboard focus.
focused() { webview focused "$@" >/dev/null 2>&1; }
# no_field — no text field holds the focus: a letter pressed now is a binding.
no_field() { webview no-field >/dev/null 2>&1; }
# leave_fields — presses Escape and waits until it has left any text field.
leave_fields() {
    keys Escape
    assert "keys: Escape leaves the field" until_ok 10 no_field
}
# command_line — the command input, focused through its `:` binding.
command_line() {
    leave_fields
    keys colon
    assert "keys: the colon focuses the command input" until_ok 10 focused "$COMMAND_LINE"
}
# question_open — a question waits in the command input, which holds the focus.
question_open() {
    not_reads ":" '.command-input .prompt' && focused "$COMMAND_LINE"
}
# answer <text> — once a question is open with nothing typed, types the answer.
# The line empties when the previous answer is taken, so this cannot mistake the
# question just answered for the next one.
answer() {
    assert "keys: the question opens" until_ok 10 question_empty
    typed "$1"
}
question_empty() { reads "" "$COMMAND_LINE" && question_open; }
no_question() { ! question_open; }

# ── scenarios ────────────────────────────────────────────────────────────────

scenario_undo_redo() {
    new_repo undo
    df_mf metarecord add note:string=hello >/dev/null

    run log:undo
    command_ok "undo: the command resolves"
    status_is "undo: takes back the log context of the last change" info "Undid log context * (1 operations)*"

    run log:redo
    status_is "redo: takes the undo back" info "Redid log context * (1 operations)*"

    run log:redo
    status_is "redo at the tip: nothing to redo" info "Nothing to redo."
}

# The log panel (doc "log panel"): the top level lists the log contexts from their
# summaries, a log context is gone into, its badges say what undid what.
scenario_log_panel() {
    needs_clicks log-panel || return 0
    new_repo log-panel
    df_mf metarecord add note:string=one >/dev/null
    df_mf metarecord add note:string=two >/dev/null
    show_panel left log view:refresh log
    sleep 2
    # The top level: one row per log context, the newest holding HEAD.
    assert "log panel: the log contexts are listed from their summaries" until_ok 10 \
        webview text '#rows tr' 'note:string=two' 
    assert_eq "log panel: the status line counts the units" "6 units of work" "$(webview text '#status-line')"
    assert "log panel: the newest log context holds HEAD" until_ok 5 webview text '#rows tr' 'note:string=two' '.head-marker' HEAD
    assert_not "log panel: an older log context does not" webview text '#rows tr' 'note:string=one' '.head-marker'

    # Going into a log context lists its operations; the breadcrumb is the way back.
    assert "log panel: a log context is gone into" until_ok 5 click '#rows tr' 'note:string=one' 'button'
    assert "log panel: its operation is listed" until_ok 5 webview text '#rows tr' 'op '
    assert "log panel: the breadcrumb says where it is" until_ok 5 webview text '#breadcrumb' 'note:string=one'
    run view:refresh log
    assert "log panel: a refresh stays inside the log context" until_ok 5 webview text '#rows tr' 'op '
    assert_not "log panel: and does not list the top level" webview text '#rows tr' 'note:string=two'
    run cursor:parent log
    assert "log panel: back out to the log contexts" until_ok 5 webview text '#rows tr' 'note:string=two'

    # Reverting a log context whole: the row is marked undone, a new row says what it undid.
    assert "log panel: a row is selected" until_ok 5 click '#rows tr' 'note:string=two' '.name'
    answering yes log:revert log-context
    status_is "log panel: the revert is reported, not an error" info "Reverted log context #7 in log context #8 *"
    assert "log panel: the new row says what it undid" until_ok 10 \
        webview text '#rows tr' '#8 log:revert log-context' '.badge.revert' 'undo of #7'
    assert "log panel: the reverted row says what undid it" until_ok 5 \
        webview text '#rows tr' 'note:string=two' '.badge.undone' 'undone by #8'
    assert "log panel: HEAD moved to the revert" until_ok 5 webview text '#rows tr' '#8 log:revert log-context' '.head-marker' HEAD

    # Past the first hundred units the older ones are fetched on demand.
    for i in $(seq 1 105); do df_mf metarecord add "note:string=bulk$i" >/dev/null; done
    run view:refresh log
    assert "log panel: only the newest hundred are listed" until_ok 10 \
        webview text '#status-line' '100 units'
    assert "log panel: older ones are asked for" until_ok 5 click '#show-more'
    assert "log panel: the window widened to every unit" until_ok 10 webview text '#status-line' '112 units'
}

# wear_pending — what the repository's store has pending a fold, in bytes. The
# read says it is not activity (X-Metafolder-Activity), or it would hold the fold.
wear_pending() {
    curl -sf -H "Authorization: Bearer $(cat "$XDG_RUNTIME_DIR/metafolder/daemon.token")" \
        -H "X-Metafolder-Activity: off" "http://127.0.0.1:$DF_PORT/repos/$DF_REPO/wear" |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["pending_bytes"])'
}

nothing_pending() { [ "$(wear_pending)" = 0 ]; }

# The GUI reports the user's keys (doc "Folding in idle time"): the idle fold of
# what a write to many records left pending waits while the user works, and goes
# thirty seconds after the last key.
scenario_activity() {
    needs_keyboard activity || return 0
    new_repo activity
    for i in $(seq 1 30); do df_mf metarecord add note:string=x >/dev/null; done
    df_mf metarecord -q 'note = "x"' field set tag:string=t
    assert "activity: a write to many records leaves lists pending" test "$(wear_pending)" -gt 0
    # Forty seconds of keys, one every three: past the thirty an idle repository
    # would have folded in, nothing has.
    for _ in $(seq 1 14); do keys shift; sleep 3; done
    assert "activity: the user's keys hold the fold back" test "$(wear_pending)" -gt 0
    # Then nothing: the fold comes thirty seconds after the last key, and not before.
    sleep 15
    assert "activity: not yet, fifteen seconds after the last key" test "$(wear_pending)" -gt 0
    assert "activity: folded once the user stopped" until_ok 40 nothing_pending
}

# live_count — how many metarecords hold note=m.
live_count() { df_mf metarecord -q 'note = "m"' get 2>/dev/null | wc -l; }

# fold_now — POST /repos/:repo/fold: what is pending is folded into the store.
fold_now() {
    curl -sf -X POST -H "Authorization: Bearer $(cat "$XDG_RUNTIME_DIR/metafolder/daemon.token")" \
        -H "X-Metafolder-Activity: off" "http://127.0.0.1:$DF_PORT/repos/$DF_REPO/fold" >/dev/null
}

# A deletion of many metarecords (doc "Mass operations in the log", doc "Deleting
# a metarecord in the store") is one log context: undone and redone from the GUI, before
# the fold writes it in and after.
scenario_mass_delete() {
    new_repo mass-delete
    local i keep
    for i in $(seq 1 30); do df_mf metarecord add note:string=m "n:string=v$i" >/dev/null; done
    keep=$(df_mf metarecord -q 'n = "v7"' get)
    assert_eq "mass delete: the records exist" 30 "$(live_count)"

    df_mf metarecord -q 'note = "m"' delete --force </dev/null >/dev/null
    assert_eq "mass delete: all gone" 0 "$(live_count)"
    # In bulk, past the threshold: what follows is the case before the fold.
    assert "mass delete: written in bulk, pending a fold" test "$(wear_pending)" -gt 0
    run log:undo
    command_ok "mass delete: log:undo runs"
    status_is "mass delete: the undo takes the whole log context back" info "Undid log context * (30 operations)*"
    assert_eq "mass delete: the records are back" 30 "$(live_count)"
    assert "mass delete: with their fields" field_is "$keep" n v7
    run log:redo
    status_is "mass delete: the redo deletes them again" info "Redid log context * (30 operations)*"
    assert_eq "mass delete: gone again" 0 "$(live_count)"

    # After the fold: the same log context, undone once the store has written it in.
    fold_now
    run log:undo
    status_is "mass delete: undone after the fold" info "Undid log context * (30 operations)*"
    assert_eq "mass delete: back after the fold" 30 "$(live_count)"
    assert "mass delete: fields intact after the fold" field_is "$keep" n v7
    run log:redo
    assert_eq "mass delete: redone after the fold" 0 "$(live_count)"
    fold_now
    run log:undo
    assert_eq "mass delete: undone again, both folded" 30 "$(live_count)"

    # The log panel lists it as one row with the undo on top.
    show_panel left log view:refresh log
    assert "mass delete: the log shows the undo of the deletion" until_ok 10 \
        webview text '#rows tr' '#41 log:undo' '.badge.revert' 'undo of #36'
}

scenario_duplicates() {
    new_repo dup
    printf 'same bytes\n' >"$REPO_DIR/a.txt"
    printf 'same bytes\n' >"$REPO_DIR/b.txt"
    printf 'other\n' >"$REPO_DIR/c.txt"
    for f in a b c; do record "$REPO_DIR/$f.txt" >/dev/null; done

    run mf:duplicate scan
    command_ok "duplicate scan: the command resolves"
    status_is "duplicate scan: one group of two" info "Duplicates: 1 groups, 2 files, 11B reclaimable."
    # Not --last 1: the repository's watcher may report its start after the scan.
    assert_contains "duplicate scan: the detail is in the log" \
        "$(mfg messages --workspace "$WS" --last 5)" '"groups": 1'
}

# mf:duplicate keep|trash (doc "Deleting duplicate copies"): the rule is built
# in the metarecord list — a copy's folder, as `b g s` lists it — and kept by
# what the list shows; then a checked copy is trashed where a twin is elsewhere.
scenario_duplicate_keep() {
    new_repo dup-keep
    mkdir -p "$REPO_DIR/keep" "$REPO_DIR/other" "$REPO_DIR/third"
    printf 'the a bytes\n' >"$REPO_DIR/keep/a.txt"
    printf 'the a bytes\n' >"$REPO_DIR/other/a.txt"
    printf 'the b bytes\n' >"$REPO_DIR/other/b.txt"
    printf 'the b bytes\n' >"$REPO_DIR/third/b.txt"
    local kept b f
    for f in keep other third; do record "$REPO_DIR/$f" >/dev/null; done
    kept=$(record "$REPO_DIR/keep/a.txt")
    for f in other/a.txt third/b.txt; do record "$REPO_DIR/$f" >/dev/null; done
    b=$(record "$REPO_DIR/other/b.txt")
    run mf:duplicate scan
    status_is "duplicate keep: two groups found" info "Duplicates: 2 groups, 4 files, *"

    show_panel left metarecord-list view:refresh metarecord-list
    run view:refresh metarecord-list
    run workspace:send "$WS" selected_metarecord "{\"uuid\":\"$kept\",\"repo\":\"$DF_REPO\"}"
    run metarecord-list:folder here
    until_ok 5 query_is 'mfr_path -> "/keep"' || die "duplicate keep: the list never showed /keep"

    answering no mf:duplicate keep query
    assert_contains "duplicate keep: names the copy" "$LAST_QUESTIONS" "/other/a.txt"
    assert_contains "duplicate keep: counts the groups" "$LAST_QUESTIONS" "in 1 group,"
    assert_not "duplicate keep: not the other group" grep -q b.txt <<<"$LAST_QUESTIONS"
    assert "duplicate keep: refused, the copy stays" test -e "$REPO_DIR/other/a.txt"

    answering yes mf:duplicate keep query
    command_ok "duplicate keep: the command resolves"
    status_is "duplicate keep: says so" info "Trashed 1 duplicate copy"
    assert_not "duplicate keep: the twin is gone" test -e "$REPO_DIR/other/a.txt"
    assert "duplicate keep: the kept copy stays" test -e "$REPO_DIR/keep/a.txt"
    assert "duplicate keep: the other group is whole" \
        test -e "$REPO_DIR/other/b.txt" -a -e "$REPO_DIR/third/b.txt"

    run mf:duplicate keep query
    status_is "duplicate keep: then nothing is left to trash" info "No duplicate copy to trash"

    run workspace:send "$WS" selected_metarecords "[\"$b\"]"
    answering yes mf:duplicate trash selection
    status_is "duplicate trash: the checked copy" info "Trashed 1 duplicate copy"
    assert_not "duplicate trash: it is gone" test -e "$REPO_DIR/other/b.txt"
    assert "duplicate trash: its twin stays" test -e "$REPO_DIR/third/b.txt"
}

# duplicates:keep walk (doc "Deleting duplicate copies"): each group in turn
# asks which copy to keep in the command input, trashes the others without a
# dialog, and asks about the next; skip leaves a group whole.
scenario_duplicate_walk() {
    needs_keyboard duplicate-walk || return 0
    new_repo dup-walk
    mkdir -p "$REPO_DIR/keep" "$REPO_DIR/other"
    # The larger group first: the panel walks worst reclaimable first.
    printf 'the a bytes, the longer ones\n' >"$REPO_DIR/keep/a.txt"
    printf 'the a bytes, the longer ones\n' >"$REPO_DIR/other/a.txt"
    printf 'the b bytes\n' >"$REPO_DIR/keep/b.txt"
    printf 'the b bytes\n' >"$REPO_DIR/other/b.txt"
    local f
    for f in keep other keep/a.txt other/a.txt keep/b.txt other/b.txt; do
        record "$REPO_DIR/$f" >/dev/null
    done
    run mf:duplicate scan
    status_is "duplicate walk: two groups found" info "Duplicates: 2 groups, 4 files, *"

    show_panel left duplicates view:refresh duplicates
    command_line
    typed "duplicates:keep walk"
    keys Return
    answer "/keep/a.txt"
    assert_contains "duplicate walk: the first group asked" \
        "$(webview text '.command-input .prompt')" "group 1 of 2"
    keys Return
    assert "duplicate walk: its other copy is trashed" \
        until_ok 10 test ! -e "$REPO_DIR/other/a.txt"
    assert "duplicate walk: the copy named stays" test -e "$REPO_DIR/keep/a.txt"
    answer "skip"
    assert_contains "duplicate walk: then the next group" \
        "$(webview text '.command-input .prompt')" "group 1 of 1"
    keys Return
    assert "duplicate walk: ends after the last group" until_ok 10 no_question
    status_is "duplicate walk: says so" info "Duplicates: every group walked"
    assert "duplicate walk: a skipped group is whole" \
        test -e "$REPO_DIR/keep/b.txt" -a -e "$REPO_DIR/other/b.txt"
}

scenario_orphans() {
    new_repo orphan
    printf 'x\n' >"$REPO_DIR/gone.txt"
    record "$REPO_DIR/gone.txt" >/dev/null
    # Nothing watches this repository (the fixture turns mf_watch off), so the
    # deletion goes unrecorded: exactly an orphan.
    rm "$REPO_DIR/gone.txt"

    run orphan:detect
    status_is "orphan detect: marks the orphan" info \
        "1 orphaned metarecord marked orphan = true (1 new, 0 no longer orphaned)."

    answering no orphan:delete
    assert_contains "orphan delete: asks first" "$LAST_QUESTIONS" \
        "Delete 1 metarecord marked orphan = true?"
    status_is "orphan delete refused: nothing deleted" info "e2e: before *"

    answering yes orphan:delete
    status_is "orphan delete: deletes the marked set" info \
        "Deleted 1 orphaned metarecord — undo takes them back."

    printf 'x\n' >"$REPO_DIR/gone.txt"
    run orphan:detect
    status_is "orphan detect: the file is back" info \
        "No orphans — every tracked metarecord has its file."
}

# Editing a text file in the viewer (doc "Editing a text file"), down to the keys:
# Ctrl+S is the field's while it has the keyboard, the workspace's elsewhere.
scenario_edit_text() {
    new_repo edit-text
    printf 'one\n' >"$REPO_DIR/f.txt"
    : >"$REPO_DIR/empty.txt"
    show_panel left viewer viewer:save
    select_path "$REPO_DIR/f.txt"

    run viewer:save
    command_ok "edit-text: nothing to save is no error"
    assert_eq "edit-text: the file is untouched" "one" "$(cat "$REPO_DIR/f.txt")"

    needs_keyboard edit-text || return 0
    # The panel reads the file after the selection moves: the field shows it first.
    until_ok 10 reads one '[data-mf-focus="viewer-text"]'
    run viewer:focus text
    command_ok "edit-text: viewer:focus text runs"
    assert "edit-text: the field takes the focus" until_ok 10 focused '[data-mf-focus="viewer-text"]'
    keys ctrl+e
    typed "two"
    keys ctrl+s
    assert "edit-text: Ctrl+S in the field saves the file" until_ok 5 grep -q two "$REPO_DIR/f.txt"

    # file:new makes empty files: they must open for editing too.
    select_path "$REPO_DIR/empty.txt"
    until_ok 10 reads "" '[data-mf-focus="viewer-text"]'
    run viewer:focus text
    assert "edit-text: the empty file's field takes the focus" until_ok 10 focused '[data-mf-focus="viewer-text"]'
    typed "new"
    keys ctrl+s
    assert "edit-text: an empty file can be edited" until_ok 5 grep -q new "$REPO_DIR/empty.txt"

    # Ctrl+U in this field puts the selection in capitals, instead of emptying it.
    keys shift+Home ctrl+u ctrl+s
    assert "edit-text: Ctrl+U puts the selection in capitals" until_ok 5 grep -q NEW "$REPO_DIR/empty.txt"

    # An edit in progress (doc "Edits in progress"): closing asks.
    typed "x"
    answering no workspace:close
    assert_contains "edit-text: closing the workspace asks" "$LAST_QUESTIONS" "empty.txt"
    answering no quit
    assert_contains "edit-text: quitting asks" "$LAST_QUESTIONS" "empty.txt"
    assert "edit-text: refused, the GUI is still there" mfg status-bar
    run viewer:reload
    run workspace:close
    command_ok "edit-text: with nothing to lose, closing asks nothing"
}

# The viewer's path bar (doc "viewer panel"): the path shown, back and forward
# through what the panel showed — its history, for Ctrl+P / Ctrl+N —, up a level
# with the generic cursor:parent, and back to the selection.
scenario_viewer_nav() {
    new_repo viewer-nav
    printf 'a\n' >"$REPO_DIR/a.txt"
    printf 'b\n' >"$REPO_DIR/b.txt"
    show_panel left viewer viewer:save
    select_path "$REPO_DIR/a.txt"
    select_path "$REPO_DIR/b.txt"

    needs_clicks viewer-nav || return 0
    local bar='#path-bar .path-line > span'
    assert "viewer-nav: the path bar shows the file" until_ok 10 reads "$REPO_DIR/b.txt" "$bar"
    assert "viewer-nav: ← goes back to the file before" \
        until_ok 10 click '#path-bar button[data-nav="back"]'
    assert "viewer-nav: ...which is shown" until_ok 10 reads "$REPO_DIR/a.txt" "$bar"
    run viewer:open selection
    command_ok "viewer-nav: viewer:open selection runs"
    assert "viewer-nav: back on the selection" until_ok 10 reads "$REPO_DIR/b.txt" "$bar"
    run cursor:parent viewer
    command_ok "viewer-nav: cursor:parent viewer runs"
    assert "viewer-nav: up to the folder" until_ok 10 reads "$REPO_DIR" "$bar"

    needs_keyboard viewer-nav || return 0
    run panel:focus left
    leave_fields
    keys ctrl+p
    assert "viewer-nav: Ctrl+P walks the panel's history back" \
        until_ok 10 reads "$REPO_DIR/b.txt" "$bar"
    keys ctrl+n
    assert "viewer-nav: Ctrl+N walks it forward" until_ok 10 reads "$REPO_DIR" "$bar"
}

scenario_trash() {
    new_repo trash
    printf 'x\n' >"$REPO_DIR/f.txt"
    record "$REPO_DIR/f.txt" >/dev/null
    select_path "$REPO_DIR/f.txt"

    # file:trash (doc "File commands"): the viewer designates the file it
    # shows, and the trashing asks first (doc "Confirming a trashing").
    answering no file:trash viewer
    assert_contains "trash: asks first" "$LAST_QUESTIONS" 'Send "f.txt" to the trash?'
    assert "trash: refused, the file stays" test -e "$REPO_DIR/f.txt"
    answering yes file:trash viewer
    command_ok "trash: file:trash runs"
    status_is "trash: trashes the file" info "Trashed f.txt — restore it from the trash panel"
    assert_not "trash: the file is gone" test -e "$REPO_DIR/f.txt"

    show_panel left trash view:refresh trash
    run cursor:first trash
    run trash:restore
    status_is "trash restore: says where" info "Restored $REPO_DIR/f.txt"
    assert "trash restore: the file is back" test -e "$REPO_DIR/f.txt"
}

has_record() { df_mf metarecord -i "$1" get >/dev/null 2>&1; }

# Delete (doc "Deleting an item"): `item:delete` — a file goes to the trash
# with its metarecord, once the question is answered (doc "Confirming a
# trashing"); a metarecord without a file is deleted.
scenario_remove() {
    new_repo remove
    printf 'x\n' >"$REPO_DIR/f.txt"
    local f
    f=$(record "$REPO_DIR/f.txt")
    select_path "$REPO_DIR/f.txt"
    answering yes item:delete
    assert_contains "remove: asks first" "$LAST_QUESTIONS" 'Send "f.txt" to the trash?'
    command_ok "remove: item:delete runs"
    assert "remove: the file is trashed" until_ok 10 test ! -e "$REPO_DIR/f.txt"
    assert_not "remove: its metarecord went with it" has_record "$f"
}

# The per-record field keys work wherever a metarecord is selected, the file
# panel included — not only in the list and the detail.
scenario_field_keys() {
    needs_keyboard field-keys || return 0
    new_repo field-keys
    printf 'x\n' >"$REPO_DIR/f.txt"
    local f
    f=$(record "$REPO_DIR/f.txt")
    select_path "$REPO_DIR/f.txt"
    assert "field keys: the viewer shows it" until_ok 10 selected_is "$f"
    leave_fields
    keys m a
    answer "e2e_tag"
    keys Return
    answer "string"
    keys Return
    answer "from-the-file-panel"
    keys Return
    assert "field keys: m a adds a field from the viewer panel" \
        until_ok 10 field_is "$f" e2e_tag from-the-file-panel
}
field_is() { [ "$(df_mf metarecord -i "$1" field get "$2" 2>/dev/null)" = "$3" ]; }
selected_is() { [[ "$(ws_var selected_metarecord)" == *"$1"* ]]; }

scenario_reconcile() {
    new_repo reconcile
    mkdir -p "$REPO_DIR/sub"
    printf 'a\n' >"$REPO_DIR/a.txt"
    printf 'b\n' >"$REPO_DIR/sub/b.txt"
    # Eligible for the walk; the watcher, placed after the files exist, hears
    # nothing of them — finding them is the reconcile's job.
    df_mf metarecord -i "$DF_ROOT" field set mf_watch:bool=true >/dev/null

    run reconcile:run
    command_ok "reconcile: the command resolves"
    status_is "reconcile: creates the new files' records" info \
        "Reconcile: 3 created, 0 moved, 0 candidates."

    run reconcile:run
    status_is "reconcile again: nothing new" info "Reconcile: 0 created, 0 moved, 0 candidates."
    df_mf metarecord -i "$DF_ROOT" field set mf_watch:bool=false >/dev/null
}

scenario_ignore() {
    new_repo ignore
    mkdir -p "$REPO_DIR/kept" "$REPO_DIR/fresh"
    local root_count kept fresh
    root_count=$(ignore_count "$DF_ROOT")
    kept=$(record "$REPO_DIR/kept")
    fresh=$(record "$REPO_DIR/fresh")

    select_path "$REPO_DIR"
    run ignore:list
    assert_contains "ignore list: the presets" "$(mfg messages --workspace "$WS")" "Ignore presets:"
    assert_contains "ignore list: the root's own set" "$(mfg messages --workspace "$WS")" \
        "Patterns of / (its own):"

    # The target is the selected directory, else the root: name it anyway.
    select_path "$REPO_DIR"
    # Every shipped preset is part of the root's default set: take one out
    # and put it back.
    run ignore:remove git
    status_is "ignore remove on the root" info \
        "Ignore: git removed from / — $((root_count - 1)) pattern(s)"
    run ignore:add git
    status_is "ignore add on the root" info "Ignore: git applied to / — $root_count pattern(s)"

    # A directory inheriting the root's set: adding to it asks whether to copy
    # the inherited patterns first, or the new set would shadow them.
    select_path "$REPO_DIR/kept"
    answering yes ignore:add git
    assert_contains "ignore add under the root: asks about the inherited set" \
        "$LAST_QUESTIONS" "/kept has no ignore patterns of its own"
    status_is "ignore add, inherited set copied" info \
        "Ignore: git applied to /kept — $root_count pattern(s)"
    assert_eq "ignore add, inherited set copied: written" "$root_count" "$(ignore_count "$kept")"

    select_path "$REPO_DIR/fresh"
    answering no ignore:add git
    status_is "ignore add, starting empty" info "Ignore: git applied to /fresh — 1 pattern(s)"
    assert_eq "ignore add, starting empty: written" "1" "$(ignore_count "$fresh")"
}

scenario_sync() {
    new_repo sync-b
    local b=$DF_REPO b_dir=$REPO_DIR
    new_repo sync-a
    local a=$DF_REPO intents="$WORK/sync-intents.toml"
    printf 'world\n' >"$REPO_DIR/hello.txt"
    record "$REPO_DIR/hello.txt" >/dev/null
    printf "[[intents]]\nrepo = '%s'\nquery = 'mfr_type = \"file\"'\n" "$a" >"$intents"

    # The pair is named, not left to the toolbar's defaults: B would be
    # whichever other repository the daemon lists first.
    show_panel left sync "sync:pair $a $b"
    run sync:pair "$a" "$b"
    status_is "sync pair: says which" info "Sync: sync-a ⇄ sync-b"

    run sync:status
    status_is "sync status: no link yet" info "Sync status: 0 links"

    # A file B lacks: create-link, sync, copy and chmod (doc "The sync plan").
    run sync:plan "$intents"
    status_is "sync plan: one file to create in B" info "Plan: 4 operation(s)"
    assert "sync plan: the intents file joins its history" \
        until_ok 10 grep -qxF "$intents" "$REPO_DIR/.metafolder/gui/history/sync.intents"

    answering no sync:run
    assert_eq "sync run: asks first" "Run the sync plan for sync-a ⇄ sync-b?" "$LAST_QUESTIONS"
    assert_not "sync run refused: nothing copied" test -e "$b_dir/hello.txt"

    answering yes sync:run
    status_is "sync run: carries the plan out" info "Ran: 4 done, 0 skipped"
    assert_eq "sync run: the file is in B" "world" "$(cat "$b_dir/hello.txt" 2>/dev/null)"

    run sync:status
    status_is "sync status: the link is in sync" info "Sync status: 1 link (1 in_sync)"
}

scenario_repos() {
    new_repo repos-host
    local dir="$WORK/repos/created" uuid root
    mkdir -p "$dir"
    show_panel left repos view:refresh repos

    # The workspace has its repository: the new one is announced, not adopted.
    run repos:init "$dir" made
    command_ok "repos init: the command resolves"
    status_is "repos init: announces the repository" info "Repository ready: *"
    uuid=$(repo_named made)
    assert "repos init: the daemon holds it, under its name" test -n "$uuid"
    root=$(df_mf -u "$uuid" metarecord get | head -1)
    assert "repos init: the default ignore preset is on its root" \
        test "$(df_mf -u "$uuid" metarecord -i "$root" field get mf_ignore | grep -c .)" -gt 0

    run repos:init "$dir" again
    assert_eq "repos init on a repository: fails" "1" "$LAST_RC"
    assert_contains "repos init on a repository: says why" "$LAST_ERR" "already"

    run repos:unload made
    status_is "repos unload: says so" info "repository unloaded"
    assert_eq "repos unload: the daemon let it go" "" "$(repo_named made)"
}

scenario_list() {
    new_repo list
    df_mf metarecord add note:string=hello >/dev/null
    df_mf metarecord add note:string=bye >/dev/null

    # The list reads its query from the workspace when it mounts: a simplified
    # text, expanded then parsed by the GUI backend.
    run workspace:send "$WS" metarecord-list:query note=hello
    command_ok "list: the query is sent to the workspace"
    show_panel left metarecord-list view:refresh metarecord-list
    assert_eq "list: the simplified query is expanded" 'note = "hello"' "$(mfg query)"

    run workspace:send "$WS" metarecord-list:query 'note = = ='
    run view:refresh metarecord-list
    assert_eq "list: an invalid query is not run" 'note = "hello"' "$(mfg query)"
}

# query_is <dsl> — the metarecord list runs <dsl> (`mf gui query`).
query_is() { [ "$(mfg query)" = "$1" ]; }

# `tag:query` and `tag:unquery` write the normal query; the list follows it and
# runs it, beside what the simplified query holds.
scenario_tag_query() {
    new_repo tag-query
    local music='tag -> (path =>* "music")' sport='tag -> (path =>* "sport")'
    run workspace:send "$WS" metarecord-list:normal-query '""'
    run workspace:send "$WS" metarecord-list:query '#=expanded'
    show_panel left metarecord-list view:refresh metarecord-list
    assert_eq "tag query: the simplified form does not test the schema" \
        'tag -> (path =>* "expanded")' "$(mfg query)"
    run workspace:send "$WS" metarecord-list:query '""'
    until_ok 5 query_is '' || die "tag query: the list never emptied"

    run tag:query tag music
    command_ok "tag query: adds a filter"
    until_ok 5 query_is "$music"
    assert_eq "tag query: the list runs it" "$music" "$(mfg query)"
    run tag:query tag music
    command_ok "tag query: the same tag again is no error"
    run tag:query tag sport
    until_ok 5 query_is "$music AND $sport"
    assert_eq "tag query: the same tag is added once" "$music AND $sport" "$(mfg query)"
    run tag:unquery tag music
    command_ok "tag unquery: removes a filter"
    until_ok 5 query_is "$sport"
    assert_eq "tag unquery: the list runs the rest" "$sport" "$(mfg query)"

    # In `and` mode a command adds to the normal query, the folder in place of
    # the one listed already.
    mkdir -p "$REPO_DIR/a" "$REPO_DIR/b"
    local a b
    a=$(record "$REPO_DIR/a")
    b=$(record "$REPO_DIR/b")
    run workspace:send "$WS" selected_metarecord "{\"uuid\":\"$a\",\"repo\":\"$DF_REPO\"}"
    run metarecord-list:folder here and
    until_ok 5 query_is "$sport AND mfr_path -> \"/a\""
    assert_eq "folder and: the tag stays" "$sport AND mfr_path -> \"/a\"" "$(mfg query)"
    run view:refresh metarecord-list
    run workspace:send "$WS" selected_metarecord "{\"uuid\":\"$b\",\"repo\":\"$DF_REPO\"}"
    run metarecord-list:folder here and
    until_ok 5 query_is "$sport AND mfr_path -> \"/b\""
    assert_eq "folder and: the new folder replaces the old" "$sport AND mfr_path -> \"/b\"" "$(mfg query)"
}

# metarecord-list:folder lands its query in two variables the list follows
# together (the simplified query emptied, the normal DSL). Written one after
# another, a list could read between the two, run its old query and write it
# back over the new one — "the command does nothing", once in a few tries. So:
# many tries, each from a list running its simplified query.
scenario_folder_list() {
    new_repo folder-list
    mkdir -p "$REPO_DIR/a" "$REPO_DIR/b"
    touch "$REPO_DIR/a/x" "$REPO_DIR/b/y"
    local dir x y
    for dir in a b; do record "$REPO_DIR/$dir" >/dev/null; done
    x=$(record "$REPO_DIR/a/x")
    y=$(record "$REPO_DIR/b/y")
    run workspace:send "$WS" metarecord-list:query note=hello
    show_panel left metarecord-list view:refresh metarecord-list

    # The selection is written, not clicked: the list must stay on screen, or
    # it only reads its variables once it is back, every write long done.
    local i missed=0 uuid
    for i in $(seq 1 20); do
        if [ $((i % 2)) = 0 ]; then dir=a uuid=$x; else dir=b uuid=$y; fi
        # Back to a list running the simplified query alone.
        run workspace:send "$WS" metarecord-list:normal-query '""'
        run workspace:send "$WS" metarecord-list:query note=hello
        until_ok 5 query_is 'note = "hello"' || die "folder list: the list never went back"
        # Settled: a run still in flight publishes its cursor as the selection,
        # over the one written next.
        run view:refresh metarecord-list
        run workspace:send "$WS" selected_metarecord "{\"uuid\":\"$uuid\",\"repo\":\"$DF_REPO\"}"
        run metarecord-list:folder here
        if ! until_ok 5 query_is "mfr_path -> \"/$dir\""; then
            missed=$((missed + 1))
            printf '       try %s: the list runs %s\n' "$i" "$(mfg query)"
        fi
    done
    assert_eq "folder list: every try lists the folder" 0 "$missed"
}

# The folder-list race, from a panel's command (doc "Command transactions"):
# the handler writes the list's two query variables one `set` after another,
# through the API of its run. The run's transaction delivers them at once, so
# the list never runs the half-written state.
scenario_panel_txn() {
    new_repo panel-txn
    mkdir -p "$REPO_DIR/a" "$REPO_DIR/b"
    touch "$REPO_DIR/a/x" "$REPO_DIR/b/y"
    local dir
    for dir in a b; do record "$REPO_DIR/$dir" >/dev/null; done
    record "$REPO_DIR/a/x" >/dev/null
    record "$REPO_DIR/b/y" >/dev/null
    # Mounted once, then hidden: its commands run on the hidden instance.
    show_panel left e2e-keys e2e-keys:ping
    run workspace:send "$WS" metarecord-list:query note=hello
    show_panel left metarecord-list view:refresh metarecord-list

    local i missed=0
    for i in $(seq 1 20); do
        if [ $((i % 2)) = 0 ]; then dir=a; else dir=b; fi
        run workspace:send "$WS" metarecord-list:normal-query '""'
        run workspace:send "$WS" metarecord-list:query note=hello
        until_ok 5 query_is 'note = "hello"' || die "panel txn: the list never went back"
        run view:refresh metarecord-list
        run e2e-keys:list "$dir"
        if ! until_ok 5 query_is "mfr_path -> \"/$dir\""; then
            missed=$((missed + 1))
            printf '       try %s: the list runs %s\n' "$i" "$(mfg query)"
        fi
    done
    assert_eq "panel txn: every try lists the folder" 0 "$missed"
}

# file-manager:reveal, the same race over the file manager's location: opening
# the folder of a half-written one (the new dir, the old cursor) writes
# `cursor = null` over the cursor still to come — the folder opens, the file is
# not highlighted. The panel stays on screen, as in folder-list.
scenario_reveal() {
    new_repo reveal
    mkdir -p "$REPO_DIR/a" "$REPO_DIR/b"
    touch "$REPO_DIR/a/x" "$REPO_DIR/b/y"
    show_panel left file-manager view:refresh file-manager

    local i missed=0 dir file
    for i in $(seq 1 20); do
        if [ $((i % 2)) = 0 ]; then dir=a file=x; else dir=b file=y; fi
        run workspace:send "$WS" selected_paths "[\"$REPO_DIR/$dir/$file\"]"
        run file-manager:reveal here
        if ! until_ok 5 fm_at "/$dir" "$file"; then
            missed=$((missed + 1))
            printf '       try %s: at %s, cursor %s\n' "$i" \
                "$(ws_var file-manager:dir)" "$(ws_var file-manager:cursor)"
        fi
    done
    assert_eq "reveal: every try highlights the file" 0 "$missed"
}

scenario_layout() {
    new_repo layout
    local n0 forked
    n0=$(ws_count)

    run workspace:rename Renamed tab
    assert_eq "workspace rename" "Renamed tab" \
        "$(gui_status "next(w['name'] for w in s['workspaces'] if w['id'] == '$WS')")"

    run workspace:fork
    assert_eq "workspace fork: a new tab" $((n0 + 1)) "$(ws_count)"
    forked=$(gui_status "s['workspaces'][-1]['id']")
    assert_eq "workspace fork: on the same repository" "$DF_REPO" \
        "$(gui_status "s['workspaces'][-1]['active_repo']")"

    run workspace:new self-repo
    assert_eq "workspace new: a new tab" $((n0 + 2)) "$(ws_count)"

    run workspace:goto 1
    assert_eq "workspace goto 1" "$(gui_status "s['workspaces'][0]['id']")" "$(slot_ws left)"
    run workspace:next
    assert_eq "workspace next" "$(gui_status "s['workspaces'][1]['id']")" "$(slot_ws left)"
    run workspace:prev
    assert_eq "workspace prev" "$(gui_status "s['workspaces'][0]['id']")" "$(slot_ws left)"

    mfg layout left "$WS" >/dev/null
    run workspace:goto nope
    status_is "workspace goto: a non-number is refused" error 'not a workspace number: "nope"'
    run panel:split
    assert_not "panel split: the right slot shows" test "$(slot_ws right)" = None
    run panel:focus right
    assert_eq "panel focus right" True "$(gui_status "s['layout']['right']['focused']")"
    run panel:focus next
    assert_eq "panel focus next: back left" True "$(gui_status "s['layout']['left']['focused']")"
    run panel:focus up
    status_is "panel focus: an unknown slot is refused" error 'unknown slot: "up"*'

    local right_before
    right_before=$(slot_ws right)
    run workspace:next slot
    assert_eq "workspace next slot: the other slot stays" "$right_before" "$(slot_ws right)"
    run workspace:prev slot
    assert_eq "workspace prev slot: back" "$WS" "$(slot_ws left)"

    mfg view right help >/dev/null
    run panel:swap
    assert_eq "panel swap: the types change sides" "help message" \
        "$(gui_status "s['layout']['left']['panel_type'] + ' ' + s['layout']['right']['panel_type']")"
    run panel:swap

    run panel:toggle split
    assert_eq "panel toggle split: hides the right slot" None "$(slot_ws right)"
    run panel:toggle split
    assert_not "panel toggle split: shows it again" test "$(slot_ws right)" = None
    run panel:toggle sideways
    status_is "panel toggle: an unknown flag is refused" error 'unknown flag: "sideways"*'
    run panel:unsplit
    assert_eq "panel unsplit" None "$(slot_ws right)"
    run panel:toggle fullscreen
    command_ok "panel toggle fullscreen: on"
    run panel:toggle fullscreen
    command_ok "panel toggle fullscreen: off"

    mfg message --workspace "$WS" "e2e: to be cleared" >/dev/null
    run message:clear
    assert_not "message clear: the log is emptied" \
        grep -q "to be cleared" <<<"$(mfg messages --workspace "$WS")"
    run shell:clear
    command_ok "shell clear"

    run config:reload keybindings
    status_is "config reload keybindings: reports" info "reloaded keybindings"
    run config:reload all
    status_is "config reload all: reports" info \
        "reloaded keybindings, style, grammar, commands"
    run config:reload nothing
    status_is "config reload: an unknown target is refused" error 'unknown reload target: "nothing"*'
    run daemon:set-url "http://127.0.0.1:$DF_PORT"
    command_ok "daemon set-url: the same daemon"
    assert_eq "daemon set-url: still connected" True "$(gui_status "s['daemon_connected']")"

    mfg layout left "$forked" >/dev/null
    run workspace:close
    assert_eq "workspace close: the tab goes" $((n0 + 1)) "$(ws_count)"
    mfg layout left "$WS" >/dev/null
}

# until_ok <seconds> <command…> — polls until the command succeeds. Each second
# named is three: a wait that holds ends as soon as it holds, and the time goes only
# to one that fails, while late in the suite on a loaded machine a panel takes that
# long. The tries are counted, not timed: the command itself may take a while.
until_ok() {
    local tries=$(($1 * 12))
    shift
    for _ in $(seq 1 "$tries"); do
        "$@" && return 0
        sleep 0.25
    done
    return 1
}

# says <text> — the last status message of the scenario's workspace is <text>.
says() { [ "$(mfg status-bar --workspace "$WS")" = "info"$'\t'"$1" ]; }

asking() { [ "$(gui_status "s['input_wait_active']")" = True ]; }
not_asking() { ! asking; }

scenario_script() {
    new_repo script
    local runner

    # script:run resolves when the script ends: it runs beside the scenario,
    # which answers its question meanwhile.
    mfg command --timeout-ms 60000 script:run e2e-ask >/dev/null 2>&1 &
    runner=$!
    assert "script run: the script asks" until_ok 20 asking

    run script-keys:toggle
    status_is "script keys toggle: off" info "script keys disabled"
    run script-keys:toggle
    status_is "script keys toggle: on again" info "script keys enabled"

    run answer:send y
    wait "$runner"
    assert_eq "script run: resolves once the script ends" 0 "$?"
    # Its message may land just after the run resolves: waited for, not assumed.
    until_ok 10 says "e2e-ask: got y"
    status_is "script run: the script got the answer" info "e2e-ask: got y"

    mfg command --timeout-ms 60000 script:run e2e-ask >/dev/null 2>&1 &
    runner=$!
    assert "script run again: the script asks" until_ok 20 asking
    run script:stop
    wait "$runner"
    assert "script stop: the question is withdrawn" until_ok 10 not_asking
    assert_not "script stop: no answer was given" \
        grep -q "e2e-ask: got" <<<"$(mfg status-bar --workspace "$WS")"

    run script:run no-such-script
    status_is "script run: an unknown script is refused" error \
        'no installed script matches "no-such-script" (mf script lists them*'
}

# Escape gives a script's keys back, Shift+Escape stops it (doc "Script
# sessions"); and the question bar, once shown, stays when the question goes,
# so the panels keep their size (doc "Status bar and task bar").
scenario_script_escape() {
    needs_keyboard script-escape || return 0
    new_repo script-escape
    local runner before
    show_panel left metarecord-list view:refresh metarecord-list
    leave_fields
    before=$(webview bounds '[data-slot-body=left]')

    mfg command --timeout-ms 60000 script:run e2e-ask >/dev/null 2>&1 &
    runner=$!
    assert "script escape: the script asks" until_ok 20 asking
    assert "script escape: the question bar is shown" until_ok 10 shows '.input-wait'
    assert_eq "script escape: the panel keeps its size under the question" \
        "$before" "$(webview bounds '[data-slot-body=left]')"

    keys Escape
    assert "script escape: Escape gives the keys back" \
        until_ok 10 says "script keys disabled"
    assert "script escape: the script still asks" asking

    run script-keys:toggle
    keys shift+Escape
    assert "script escape: Shift+Escape stops the script" until_ok 10 not_asking
    wait "$runner"
    assert_not "script escape: no answer was given" \
        grep -q "e2e-ask: got" <<<"$(mfg status-bar --workspace "$WS")"
    assert_eq "script escape: the panel has its size back, unchanged" \
        "$before" "$(webview bounds '[data-slot-body=left]')"
}

# Between two questions of a script, nothing moves the panels: neither the
# question bar nor the task bar change height, whatever the length of the
# question (doc "Status bar and task bar"). Only the first question may show the
# bar.
scenario_script_sizes() {
    needs_clicks script-sizes || return 0
    new_repo script-sizes
    local runner sizes i
    show_panel left metarecord-list view:refresh metarecord-list

    mfg command --timeout-ms 60000 script:run e2e-ask-many >/dev/null 2>&1 &
    runner=$!
    assert "script sizes: the script asks" until_ok 20 asking
    assert "script sizes: the question bar is shown" until_ok 10 shows '.input-wait'
    webview watch-size '[data-slot-body=left]' >/dev/null || die "watch-size"
    for i in 1 2 3 4; do
        until_ok 20 asking || break
        run answer:send y
        until_ok 10 says "e2e-ask-many: $i got y" || break
    done
    wait "$runner"
    assert_eq "script sizes: the script answered every question" \
        "info"$'\t'"e2e-ask-many: 4 got y" "$(mfg status-bar --workspace "$WS")"
    sizes=$(webview sizes '[data-slot-body=left]')
    assert_eq "script sizes: the panel kept one height throughout" "${sizes%% *}" "$sizes"
}

# In the keybindings form, Enter on a suggestion highlighted in the command's
# drop-down fills the field and keeps it; Enter again leaves it (doc "Keybindings").
scenario_keybindings_pick() {
    needs_keyboard keybindings-pick || return 0
    new_repo keybindings-pick
    run panel:open here keybindings
    command_ok "keybindings pick: panel open"
    run keybindings:focus key
    keys Tab
    assert "keybindings pick: the command field has the focus" until_ok 10 focused '#command'
    typed "status:cle"
    keys Down Return
    assert "keybindings pick: Enter fills the field with the suggestion" \
        until_ok 10 reads "status:clear" '#command'
    assert "keybindings pick: and keeps the focus there" focused '#command'
    keys Return
    assert "keybindings pick: Enter again leaves the field" until_ok 10 no_field
}

# A question belongs to the workspace it is asked in, one per workspace (doc
# "Script sessions"): two scripts wait side by side, and answer:send answers
# the question of the workspace on screen.
scenario_script_workspaces() {
    new_repo questions
    local first=$WS second a b

    mfg command --timeout-ms 60000 script:run e2e-ask >/dev/null 2>&1 &
    a=$!
    assert "two questions: the first script asks" until_ok 20 asking

    second=$(mfg workspace new --repo "$DF_REPO" --left message) || die "workspace new"
    mfg layout left "$second" >/dev/null || die "layout left $second"
    mfg command --timeout-ms 60000 script:run e2e-ask >/dev/null 2>&1 &
    b=$!
    # Refused, the second script would say "no answer" at once: its answer
    # below is the proof that it waits.
    sleep 1

    WS=$second
    run answer:send n
    wait "$b"
    until_ok 10 says "e2e-ask: got n"
    status_is "two questions: the second workspace's question got the answer" info \
        "e2e-ask: got n"
    assert "two questions: the first is still waiting" asking

    mfg layout left "$first" >/dev/null || die "layout left $first"
    WS=$first
    run answer:send y
    wait "$a"
    until_ok 10 says "e2e-ask: got y"
    status_is "two questions: back in the first workspace, its own question" info \
        "e2e-ask: got y"
}

scenario_errors() {
    new_repo errors

    run nope:nope
    assert_eq "unknown command: fails" "1" "$LAST_RC"
    assert_contains "unknown command: says so" "$LAST_ERR" "unknown command"

    run item:delete
    status_is "delete with nothing selected: refused" error "nothing is selected"

    show_panel left sync sync:status
    run sync:pair errors nowhere
    assert_contains "sync pair: an unknown repository is refused" "$LAST_ERR" \
        'no loaded repository named "nowhere"'
}

# picking [<name>] — a value picker is open (its workspace is named after the
# pick: 'Pick a repository' by default).
picking() {
    [ "$(gui_status "any(w['name'] == '${1:-Pick a repository}' for w in s['workspaces'])")" = True ]
}

# picker_slot [<name>] — the slot showing the picker.
picker_slot() {
    gui_status "next(k for k in ('left', 'right') if s['layout'][k] and next(
        w['name'] for w in s['workspaces'] if w['id'] == s['layout'][k]['workspace_id'])
        == '${1:-Pick a repository}')"
}
not_picking() { ! picking "$@"; }

scenario_picker() {
    new_repo picker
    local picked="$WORK/repos/picked" uuid runner
    mkdir -p "$picked"
    uuid=$(df_mf repo init --name picked "$picked" | head -n 1)
    df_mf -u "$uuid" repo unload >/dev/null
    show_panel left repos view:refresh repos

    # repos:load resolves once the pick does: it runs beside the scenario.
    mfg command --timeout-ms 60000 repos:load on-disk >/dev/null 2>&1 &
    runner=$!
    assert "picker: repos load opens one" until_ok 10 picking
    run pick:cancel
    wait "$runner"
    assert_not "pick cancel: the picker closes" picking
    assert_eq "pick cancel: nothing is loaded" "" "$(repo_named picked)"

    mfg command --timeout-ms 60000 repos:load on-disk >/dev/null 2>&1 &
    runner=$!
    assert "picker: opens again" until_ok 10 picking
    # The picker's selection is what its panel shows: the folder, here.
    mfg view "$(picker_slot)" viewer --path "$picked" >/dev/null || die "view viewer $picked"
    run pick:confirm
    wait "$runner"
    assert_not "pick confirm: the picker closes" picking
    assert_eq "pick confirm: the picked folder is loaded" "$uuid" "$(repo_named picked)"
    # Unloaded once its load has finished (refused while it warms up).
    until_ok 30 df_mf -u "$uuid" repo unload >/dev/null 2>&1
}

scenario_refs() {
    new_repo refs
    local file="$REPO_DIR/a.txt" a bob
    echo a >"$file"
    a=$(record "$file")
    bob=$(df_mf metarecord add name:string=bob)
    select_path "$file"
    show_panel left metarecord-detail metarecord:cancel

    run metarecord:field add friend ref "$bob"
    assert_eq "ref: a uuid is taken as it is" "$bob" "$(df_mf metarecord -i "$a" field get friend)"
    # The shipped '*' rule of [ref-seeds] names a target by its name too.
    run metarecord:field add buddy ref bob
    assert_eq "ref: a seed label is resolved to its uuid" "$bob" \
        "$(df_mf metarecord -i "$a" field get buddy)"
}

# A tag of several parents (doc "Hierarchy references"): a second parent is
# added from the detail panel by typing the parent's path — the node keeps its
# name — and the node then answers under both.
scenario_hierarchy() {
    new_repo hierarchy
    local maraton
    df_mf metarecord add mf_schema:string=tag path:hierarchy_ref=/sport >/dev/null
    df_mf metarecord add mf_schema:string=tag path:hierarchy_ref=/évènement >/dev/null
    show_panel left metarecord-detail metarecord:cancel

    # Made in the panel, which selects it; each parent typed by its path.
    run metarecord:create tag
    command_ok "hierarchy: a tag is created"
    run metarecord:field set path hierarchy_ref sport/maraton
    command_ok "hierarchy: placed under a first parent"
    # The field's type is settled now, and the node's name: the parent alone.
    run metarecord:field add path évènement
    command_ok "hierarchy: a second parent is added by its path"
    maraton=$(df_mf metarecord -q 'path = "évènement/maraton"' get)
    assert_eq "hierarchy: the node has both parents" \
        "$(printf 'sport/maraton\névènement/maraton')" \
        "$(df_mf metarecord -i "$maraton" get --resolve-tree path --tsv | cut -f2 | LC_ALL=C sort)"
    assert_eq "hierarchy: it is below either parent" "$maraton" \
        "$(df_mf metarecord -q 'path ->* "évènement"' get)"
    assert_eq "hierarchy: and below the other" "$maraton" "$(df_mf metarecord -q 'path ->* "sport"' get)"
    run metarecord:field add path nowhere
    assert "hierarchy: a parent that does not exist is refused" [ "$LAST_RC" != 0 ]
}

# The same with the mouse (doc "metarecord-detail panel"): the + of the field
# opens the add form on it, and the new parent alone is typed, by its path.
scenario_hierarchy_form() {
    needs_clicks hierarchy-form || return 0
    needs_keyboard hierarchy-form || return 0
    new_repo hierarchy-form
    local maraton
    df_mf metarecord add mf_schema:string=tag path:hierarchy_ref=/sport >/dev/null
    df_mf metarecord add mf_schema:string=tag path:hierarchy_ref=/évènement >/dev/null
    show_panel left metarecord-detail metarecord:cancel
    run metarecord:create tag
    run metarecord:field set path hierarchy_ref sport/maraton
    command_ok "hierarchy form: placed under a first parent"
    maraton=$(df_mf metarecord -q 'path = "sport/maraton"' get)

    assert "hierarchy form: the field's + is clicked" \
        until_ok 10 click 'button.add-value[title*=path]'
    assert "hierarchy form: the form is on that field" until_ok 10 reads path '#add-name'
    # The value input has the focus; the node has its name, so the parent alone.
    typed "évènement"
    assert "hierarchy form: added" click '#add-append'
    assert "hierarchy form: the node has both parents" until_ok 10 paths_are "$maraton" \
        "$(printf 'sport/maraton\névènement/maraton')"
    # Shown as one field: the name once, a line per parent.
    assert "hierarchy form: the node's name is shown once" \
        until_ok 10 shows '#field-rows td.name[rowspan="2"]' maraton
    assert "hierarchy form: a line names the new parent" \
        until_ok 10 shows '#field-rows td.value' évènement
}
# paths_are <uuid> <paths> — the node's paths, one a line, sorted.
paths_are() {
    [ "$(df_mf metarecord -i "$1" get --resolve-tree path --tsv | cut -f2 | LC_ALL=C sort)" = "$2" ]
}

scenario_prompt() {
    needs_keyboard prompt || return 0
    new_repo prompt
    local runner

    mfg prompt "e2e: name?" >"$WORK/prompt.out" 2>&1 &
    runner=$!
    assert "prompt: asks in the command input" until_ok 10 asking
    typed "typed answer"
    keys Return
    wait "$runner"
    assert_eq "prompt: enter confirms" 0 "$?"
    assert_eq "prompt: the typed text is the answer" "typed answer" "$(cat "$WORK/prompt.out")"

    mfg prompt "e2e: name?" >"$WORK/prompt.out" 2>&1 &
    runner=$!
    assert "prompt: asks again" until_ok 10 asking
    typed "abandoned"
    keys Escape
    wait "$runner"
    assert_eq "prompt: escape cancels" 1 "$?"
    assert_contains "prompt: the script is told" "$(cat "$WORK/prompt.out")" "cancel"
}

# ws_name — the name of the scenario's workspace.
ws_name() { gui_status "next(w['name'] for w in s['workspaces'] if w['id'] == '$WS')"; }
named() { [ "$(ws_name)" = "$1" ]; }

scenario_history() {
    needs_keyboard history || return 0
    new_repo history
    local file="$REPO_DIR/.metafolder/gui/history/shell.command"

    command_line
    typed "workspace:rename Typed name"
    keys Return
    assert "history: the typed command runs" until_ok 10 named "Typed name"
    assert "history: and is kept for the repository" \
        grep -qx "workspace:rename Typed name" "$file"

    run workspace:rename Other
    # ctrl+p reads the history before it recalls: return waits for the line to
    # show it. Typed first, `status:clear` is what return runs if the recall
    # fails — a failure that changes nothing, where an empty line would run
    # whatever the completion list offers first.
    command_line
    typed "status:clear"
    keys ctrl+p
    until_ok 10 reads "workspace:rename Typed name" "$COMMAND_LINE"
    keys Return
    assert "history: ctrl+p recalls it" until_ok 10 named "Typed name"

    # A panel's zone, by its name from the command line, then by its keys.
    needs_clicks history-zone || return 0
    printf 'older finder query\nold finder query\n' >"$REPO_DIR/.metafolder/gui/history/metarecord-list.finder"
    show_panel left metarecord-list view:refresh metarecord-list
    run history:search finder
    assert "history: history:search finder opens its search" \
        until_ok 10 shows .mf-history-item "old finder query"
    # Escape in the search box leaves the field too (editing:unfocus).
    keys Escape
    run metarecord-list:focus finder
    keys ctrl+p
    assert "history: ctrl+p in the finder recalls its entry" \
        until_ok 10 reads "old finder query" "#finder-input"
    keys ctrl+r
    assert "history: ctrl+r in the finder opens its search" \
        until_ok 10 shows .mf-history-item "old finder query"

    # Outside any field, the keys walk the list's searches, none taking the
    # focus: a step puts every zone back at once (doc "Input history").
    local searches="$REPO_DIR/.metafolder/gui/history/metarecord-list.searches"
    printf '%s\n' '{"finder":"older finder query","simplified":"","normal":"mfr_type = \"dir\""}' >"$searches"
    keys Escape
    keys ctrl+p
    assert "history: ctrl+p outside a field puts the search's finder back" \
        until_ok 10 reads "older finder query" "#finder-input"
    assert "history: and its normal query, in the same step" \
        until_ok 10 reads 'mfr_type = "dir"' "#normal-input"
    keys ctrl+n
    assert "history: ctrl+n outside a field walks back" \
        until_ok 10 reads "old finder query" "#finder-input"
    assert "history: to every zone as it was" until_ok 10 reads "" "#normal-input"
    # The same by the ← and → of the finder bar.
    if needs_clicks history; then
        assert "history: ← walks the searches back" \
            until_ok 10 click '#finder-bar button[data-nav="back"]'
        assert "history: ...to the search before" \
            until_ok 10 reads "older finder query" "#finder-input"
        assert "history: → walks them forward" \
            until_ok 10 click '#finder-bar button[data-nav="forward"]'
        assert "history: ...to the zones as they were" \
            until_ok 10 reads "old finder query" "#finder-input"
    fi
    # Applying records the search.
    run metarecord-list:focus finder
    keys ctrl+p
    until_ok 10 reads "older finder query" "#finder-input"
    keys Return
    assert "history: applying records the search" \
        until_ok 10 bash -c "[ \"\$(wc -l <'$searches')\" = 2 ]"

    # The normal query records what is typed in it.
    run metarecord-list:focus normal
    typed 'mfr_type = "file"'
    keys Return
    assert "history: applying the normal query records it" \
        until_ok 10 grep -qx 'mfr_type = "file"' "$REPO_DIR/.metafolder/gui/history/metarecord-list.normal"
    run metarecord-list:focus normal clear
    keys ctrl+p
    assert "history: ctrl+p in the normal query recalls it" \
        until_ok 10 reads 'mfr_type = "file"' "#normal-input"

    # The columns record what they show once applied.
    run metarecord-list:focus columns clear
    typed 'label,  mfr_type'
    keys Return
    assert "history: applying the columns records them" \
        until_ok 10 grep -qx 'label mfr_type' "$REPO_DIR/.metafolder/gui/history/metarecord-list.columns"

    # The help panel's box: Enter records, the keys recall.
    show_panel left help help:focus search
    typed 'trash'
    keys Return
    assert "history: applying the help search records it" \
        until_ok 10 grep -qx trash "$REPO_DIR/.metafolder/gui/history/help.search"
    run help:focus search clear
    keys ctrl+p
    assert "history: ctrl+p in the help search recalls it" \
        until_ok 10 reads trash "#help-search"

    # The find bar's history is the shell's: Enter records, the keys recall.
    keys ctrl+f
    typed 'trash'
    keys Return
    assert "history: stepping in the find bar records the needle" \
        until_ok 10 grep -qx trash "$REPO_DIR/.metafolder/gui/history/shell.find"
    keys BackSpace BackSpace BackSpace BackSpace BackSpace
    keys ctrl+p
    assert "history: ctrl+p in the find bar recalls it" \
        until_ok 10 reads trash ".find-bar input"
    keys Escape

    # The filters run as they are typed: Enter records and leaves them.
    show_panel left config config:focus filter
    typed 'keys'
    keys Return
    assert "history: validating the config filter records it" \
        until_ok 10 grep -qx keys "$REPO_DIR/.metafolder/gui/history/config.filter"
    run config:focus filter
    keys BackSpace BackSpace BackSpace BackSpace ctrl+p
    assert "history: ctrl+p in the config filter recalls it" \
        until_ok 10 reads keys "#file-filter"

    show_panel left keybindings-variables keybindings-variables:focus filter
    typed 'go'
    keys Return
    assert "history: validating the variables filter records it" \
        until_ok 10 grep -qx go "$REPO_DIR/.metafolder/gui/history/keybindings-variables.filter"

    show_panel left keybindings keybindings:focus key
    typed 'ctrl'
    keys Return
    assert "history: validating the key filter records it" \
        until_ok 10 grep -qx ctrl "$REPO_DIR/.metafolder/gui/history/keybindings.key"
    run keybindings:focus key
    keys BackSpace BackSpace BackSpace BackSpace ctrl+p
    assert "history: ctrl+p in the key filter recalls it" \
        until_ok 10 reads ctrl "#source"
}

# Macros (doc "Macros"): F3 records what the keyboard runs, `macro:run`
# replays it, ctrl+g marks a question to ask again, `macro:save` writes the
# macro into macros.js as a user command, loaded at once.
scenario_macro() {
    needs_keyboard macro || return 0
    new_repo macro
    local file="$CONFIG_HOME/metafolder/gui/macros.js"
    local RECORDING="recording a macro: macro:toggle-recording again to stop"

    keys Escape F3
    until_ok 10 says "$RECORDING"
    command_line
    typed "workspace:rename Recorded"
    keys Return
    assert "macro: the typed command runs while recording" until_ok 10 named "Recorded"
    keys Escape F3
    until_ok 10 says "macro recorded: 1 command"
    status_is "macro: stopping keeps one command" info "macro recorded: 1 command"

    run workspace:rename Other
    run macro:run
    command_ok "macro: macro:run runs"
    assert_eq "macro: the macro renamed the workspace again" "Recorded" "$(ws_name)"

    run macro:save e2e-rename
    command_ok "macro: macro:save saves"
    assert "macro: the entry is in macros.js" \
        grep -q "await mf.invoke(\['workspace:rename', 'Recorded'\]);" "$file"
    run workspace:rename Other
    run user:e2e-rename
    command_ok "macro: the saved macro is a command"
    assert_eq "macro: the saved macro runs" "Recorded" "$(ws_name)"
    run macro:save e2e-rename
    assert_eq "macro: a name taken is refused" "1" "$LAST_RC"

    # Marked with ctrl+g, the new name is asked at each run.
    keys Escape F3
    until_ok 10 says "$RECORDING"
    command_line
    typed "workspace:rename"
    keys Return
    # The question opens in the command input, which takes the keys.
    assert "macro: the rename asks" until_ok 10 question_open
    keys ctrl+g ctrl+a ctrl+k
    typed "First"
    keys Return
    assert "macro: the marked rename ran" until_ok 10 named "First"
    keys Escape F3
    until_ok 10 says "macro recorded: 1 command"
    mfg command --timeout-ms 20000 macro:run >/dev/null 2>&1 &
    local runner=$!
    assert "macro: the run asks" until_ok 10 question_open
    keys ctrl+a ctrl+k
    typed "Second"
    keys Return
    wait "$runner"
    assert_eq "macro: the run took the new answer" "Second" "$(ws_name)"
}
# saving <check…> — ctrl+s, pressed again until the check holds: the form saves
# nothing until its own check of what was typed has answered, which leaves no trace.
saving() { "$@" && return 0; keys ctrl+s; "$@"; }
# bound <combo> — keybindings.toml has an entry for the combo.
bound() { grep -q "^\"$1\" =" "$CONFIG_HOME/metafolder/gui/keybindings.toml"; }
unbound() { ! bound "$1"; }

scenario_keybindings() {
    needs_keyboard keybindings || return 0
    new_repo keybindings
    local file="$CONFIG_HOME/metafolder/gui/keybindings.toml"

    run panel:open here keybindings
    command_ok "keybindings: panel open"
    run keybindings:focus key
    # The key field has the focus; tab goes to the command. Enter only leaves
    # it, like a filter's; ctrl+s saves.
    typed "ctrl+alt+u"
    keys Tab
    typed "status:clear"
    keys Return
    sleep 1
    assert_not "keybindings: Enter does not write the binding" grep -q '"ctrl+alt+u"' "$file"
    assert "keybindings: ctrl+s writes the binding" \
        until_ok 10 saving grep -qx '"ctrl+alt+u" = { command = "status:clear" }' "$file"
    # A row's checkbox: Save appears once changed, and writes it.
    if needs_clicks keybindings; then
        assert "keybindings: a row's text-input checkbox changes" \
            until_ok 10 click '#bindings tr' ctrl+alt+u input.text-input
        assert "keybindings: a changed row has a Save" \
            until_ok 10 shows '#bindings tr' ctrl+alt+u button Save
        # Disabled until the row's check has answered: a click then does nothing.
        until_ok 10 click '#bindings tr' ctrl+alt+u 'button:not(:disabled)' Save
        assert "keybindings: Save writes the row" \
            until_ok 10 grep -q '^"ctrl+alt+u" = .*text-input = true' "$file"
        # A row's drop-down, by the keyboard: the form narrowed to the row, tab
        # goes through the form to the row's key, then its `when`.
        run keybindings:focus key
        typed "ctrl+alt+u"
        keys Tab Tab Tab Tab Tab Tab Tab
        typed "log"
        keys Return
        assert "keybindings: a row's when is chosen by the keyboard" \
            until_ok 10 grep -q '^"ctrl+alt+u" = .*when = "log"' "$file"
        assert "keybindings: Clear empties the form" until_ok 10 click '#clear'
    fi
    # The form is empty again, the focus back on the key field. A key bound
    # in the same place is refused — "!" opens the command input — and so is
    # a command nobody registered: nothing is written.
    typed "!"
    keys Tab
    typed "status:clear"
    keys ctrl+s
    sleep 1
    assert "keybindings: a key bound already keeps its command" \
        grep -qx '"!" = { command = "command-input:focus bash" }' "$file"
    # The refused form stays as it was; a field reached with tab has its text
    # selected, so typing replaces it.
    keys shift+Tab
    typed "ctrl+alt+j"
    keys Tab
    typed "status:nothing"
    keys ctrl+s
    sleep 1
    assert_not "keybindings: an unknown command is not saved" grep -q '"ctrl+alt+j"' "$file"
    leave_fields

    show_panel left e2e-keys e2e-keys:ping
    mfg message --workspace "$WS" "e2e: before ctrl+alt+y" >/dev/null
    keys ctrl+alt+y
    assert "keybindings: a key a panel suggested runs its command" \
        until_ok 10 says "e2e: pinged"
}

# running <pid> — the process has not exited.
running() { kill -0 "$1" 2>/dev/null; }

# The fields that filter or search: Enter validates and leaves, Shift+Enter
# validates and stays (doc "Keybindings"). A key typed afterwards shows which.
scenario_validate_keys() {
    needs_keyboard validate-keys || return 0
    needs_clicks validate-keys || return 0
    new_repo validate-keys
    df_mf metarecord add note:string=hello >/dev/null
    show_panel left metarecord-list view:refresh metarecord-list

    run metarecord-list:focus simplified
    typed "note=hello"
    keys Return
    assert "validate: Enter applies the simplified query" \
        until_ok 10 query_is 'note = "hello"'
    until_ok 10 no_field
    typed "z"
    assert "validate: Enter has left the field" reads "note=hello" '#query-input'

    run metarecord-list:focus normal
    typed 'note = "bye"'
    keys shift+Return
    assert "validate: Shift+Enter applies the normal query" \
        until_ok 10 query_is '(note = "hello") AND (note = "bye")'
    typed " "
    assert "validate: Shift+Enter has kept the field" reads 'note = "bye" ' '#normal-input'
    keys Escape

    run panel:open here config
    run config:focus filter
    typed "cli"
    keys Return
    until_ok 10 no_field
    typed "z"
    assert "validate: Enter leaves a filter" reads "cli" '#file-filter'
}

scenario_open_with() {
    needs_keyboard open-with || return 0
    new_repo open-with
    local file="$REPO_DIR/a.txt" runner tries=0
    echo a >"$file"
    record "$file" >/dev/null
    select_path "$file"

    # Without a program, it is asked in the command input, completing over the
    # configured `open-with` list. The prompt leaves no trace to wait on, so
    # escape is pressed until the command ends: harmless before the prompt
    # opens (no binding), it cancels the prompt once it is there.
    mfg command --timeout-ms 60000 file:open-with >/dev/null 2>&1 &
    runner=$!
    while running "$runner" && [ "$tries" -lt 40 ]; do
        keys Escape
        sleep 0.25
        tries=$((tries + 1))
    done
    assert_not "open with: escape cancels the program prompt" running "$runner"
    wait "$runner"
    assert_not "open with: a cancelled prompt runs nothing" test -e "$WORK/opened"

    # With one, it runs on the selection.
    # shellcheck disable=SC2016 # $1 is the script's own argument
    printf '#!/bin/sh\necho "$1" >"%s"\n' "$WORK/opened" >"$WORK/e2e-open"
    chmod +x "$WORK/e2e-open"
    run file:open-with "$WORK/e2e-open"
    command_ok "open with: a program given runs"
    assert "open with: the program runs" until_ok 10 test -s "$WORK/opened"
    assert_eq "open with: on the selected file" "$file" "$(cat "$WORK/opened" 2>/dev/null)"
}

scenario_context_menu() {
    needs_clicks context-menu || return 0
    needs_keyboard context-menu || return 0
    new_repo context-menu
    touch "$REPO_DIR/alpha.txt" "$REPO_DIR/beta.txt"
    show_panel left file-manager view:refresh file-manager
    until_ok 10 shows span.name alpha.txt

    # Selected by a real drag: a script cannot select inside a shadow root
    # (Selection.addRange ignores such a range). The name's element is wider than
    # its text, so the drag and the click stay at its left end.
    local left top bottom
    read -r left top _ bottom < <(webview bounds span.name alpha.txt)
    local y=$(((top + bottom) / 2))
    drag "$left" "$y" "$((left + 200))" "$y"

    # The real right button on the selected text: Copy, and nothing else. This
    # goes through the real getComposedRanges, across the panel's shadow root.
    right_click_at "$((left + 10))" "$y"
    assert "context menu: selected text offers only Copy" until_ok 5 reads Copy .mf-menu
    keys Escape

    # Text selected on another row is not what was clicked: the row's own menu,
    # with the keys of this panel.
    webview contextmenu span.name beta.txt >/dev/null
    local menu
    menu=$(webview text .mf-menu)
    assert "context menu: the row's own entries" grep -qF "Rename…F2" <<<"$menu"
    assert "context menu: Ctrl+c beside the file's Copy" grep -qF "CopyCtrl+c" <<<"$menu"
    assert "context menu: no Text section" not_grep "Text" "$menu"
    assert "context menu: no opening of the row" not_grep "Open in panel" "$menu"
    # Left open it would take the next scenario's keys.
    keys Escape
}
not_grep() { ! grep -qF "$1" <<<"$2"; }

scenario_shell_line() {
    needs_keyboard shell-line || return 0
    new_repo shell-line
    local out="$WORK/shell-line.out" cut="$WORK/shell-line-cut.out"

    # The line at the bottom of the shell panel runs what is typed in it, and
    # keeps the keyboard for the next one (doc "shell panel").
    run panel:open here shell
    run shell:focus line
    command_ok "shell line: focus reaches the panel's line"
    typed "echo typed-in-panel > $out"
    keys Return
    assert "shell line: Enter runs the line" until_ok 10 grep -qx typed-in-panel "$out"

    # ctrl+k (editing:clear-line-end) drops what follows the caret: without
    # it, echo would also print the trailing word. Typed without leaving the
    # field — the line still has the keyboard after the run.
    typed "echo kept > $cut dropped"
    keys Left Left Left Left Left Left Left Left ctrl+k Return
    assert "shell line: still focused, ctrl+k cuts the end" until_ok 10 grep -qx kept "$cut"
}

# shell_pwd_is <dir> — a `!pwd` run now prints <dir>. Each line runs in the
# background, so a `cd` is in force only once its line is over: asked again
# until then (until_ok).
shell_pwd_is() {
    local out="$WORK/shell-cwd.out"
    rm -f "$out"
    mfg command "!pwd > $out" >/dev/null 2>&1 || return 1
    for _ in $(seq 1 20); do [ -s "$out" ] && break; sleep 0.1; done
    grep -qx "$1" "$out"
}

scenario_shell_cwd() {
    new_repo shell-cwd
    mkdir -p "$REPO_DIR/sub/deep"
    echo x >"$REPO_DIR/sub/file.txt"

    # A line runs in the selection's folder; a `cd` carries over to the next
    # line, until the selection changes (doc "shell panel").
    select_path "$REPO_DIR/sub/file.txt"
    assert "shell cwd: a line runs in the selected file's folder" \
        until_ok 10 shell_pwd_is "$REPO_DIR/sub"
    run "!cd deep"
    assert "shell cwd: a cd carries over to the next line" \
        until_ok 10 shell_pwd_is "$REPO_DIR/sub/deep"
    select_path "$REPO_DIR/sub"
    assert "shell cwd: selecting something else moves the shell there" \
        until_ok 10 shell_pwd_is "$REPO_DIR/sub"
}

# in_memory_of <name> — the repository's `in_memory` bytes, from GET /repos.
in_memory_of() {
    df_mf repo list | python3 -c 'import json, sys
r = next((r for r in json.load(sys.stdin) if r["name"] == sys.argv[1]), {})
print((r.get("in_memory") or {}).get("bytes", 0))' "$1"
}
held() { [ "$(in_memory_of "$1")" -gt 0 ]; }
not_held() { ! held "$1"; }

scenario_repos_memory() {
    needs_keyboard repos-memory || return 0
    needs_clicks repos-memory || return 0
    new_repo repos-memory-host
    local dir="$WORK/repos/held"
    mkdir -p "$dir"
    df_mf repo init --name held "$dir" >/dev/null
    # -u: the fixture exports METAFOLDER_REPO, which -n would contradict. Refused
    # while it warms up; still loaded, Load in memory would change nothing.
    local held_uuid
    held_uuid=$(repo_named held)
    assert "repos memory: the new repository is let go of" \
        until_ok 30 df_mf -u "$held_uuid" repo unload
    show_panel left repos view:refresh repos

    # The load form's own button loads it with its store held in memory (doc
    # "Holding a repository in memory").
    assert "repos memory: the load form opens" until_ok 10 click '#show-load'
    assert "repos memory: its root field takes the keyboard" until_ok 10 click '#load-root'
    assert "repos memory: the field holds the focus" until_ok 10 focused '#load-root'
    typed "$dir"
    assert "repos memory: Load in memory is clicked" until_ok 10 click '#load-memory'
    assert "repos memory: the daemon holds the store in memory" until_ok 10 held held
    assert "repos memory: its row says so" until_ok 10 shows '#repo-list .memory'

    # A row's own button lets go of it, without unloading it.
    assert "repos memory: a row's button lets go of the store" \
        until_ok 10 click '#repo-list li:has(.memory) .repo-memory:not([disabled])'
    assert "repos memory: the daemon no longer holds it" until_ok 10 not_held held
}

# has_ws <id> — the GUI holds that workspace.
has_ws() { [ "$(gui_status "any(w['id'] == '$1' for w in s['workspaces'])")" = True ]; }
lacks_ws() { ! has_ws "$1"; }

# focused_shows <ws> — the focused slot is shown and shows that workspace.
focused_shows() {
    [ "$(gui_status "next(v['workspace_id'] for v in s['layout'].values() if v and v['focused'])")" = "$1" ]
}

# Closing a workspace moves the window to the tab before it, which comes back
# with as many panels as it was left with, and the keys stay on a shown slot.
scenario_close_layout() {
    new_repo close-layout
    local single split
    single=$WS
    run panel:unsplit
    run workspace:new self-repo
    split=$(slot_ws left)
    run panel:split
    run panel:focus right
    run workspace:close
    assert "close layout: the closed workspace goes" lacks_ws "$split"
    assert_eq "close layout: the previous workspace comes back with one panel" \
        "None $single" "$(slot_ws left) $(slot_ws right)"
    assert "close layout: the focus is on the shown slot" focused_shows "$single"

    run panel:split
    run workspace:new self-repo
    split=$(slot_ws left)
    run workspace:close
    assert_eq "close layout: a split one comes back split" \
        "$single $single" "$(slot_ws left) $(slot_ws right)"
    # Leave the window as the next scenario expects it: one panel, on the left.
    run panel:focus left
    run panel:unsplit
}

scenario_tab_close() {
    needs_clicks tab-close || return 0
    new_repo tab-close
    local n0 doomed
    run workspace:fork
    doomed=$(gui_status "s['workspaces'][-1]['id']")
    mfg layout left "$doomed" >/dev/null
    run workspace:rename Doomed tab
    mfg layout left "$WS" >/dev/null
    n0=$(ws_count)

    assert "tab close: its button is clicked" until_ok 10 click '.tab-bar .tab' 'Doomed tab' '.close'
    assert "tab close: the workspace goes" until_ok 10 lacks_ws "$doomed"
    assert_eq "tab close: only that one" $((n0 - 1)) "$(ws_count)"
    assert_eq "tab close: the shown one stays" "$WS" "$(slot_ws left)"
}

# field_is <uuid> <field> <value> — the daemon holds that value.
field_is() { [ "$(df_mf metarecord -i "$1" field get "$2" 2>/dev/null)" = "$3" ]; }

scenario_pick_button() {
    needs_clicks pick-button || return 0
    new_repo pick-button
    local a b c f
    for f in a b c; do echo "$f" >"$REPO_DIR/$f.txt"; done
    a=$(record "$REPO_DIR/a.txt")
    b=$(record "$REPO_DIR/b.txt")
    c=$(record "$REPO_DIR/c.txt")
    df_mf metarecord -i "$a" field set "friend:ref=$b" >/dev/null
    select_path "$REPO_DIR/a.txt"
    show_panel left metarecord-detail metarecord:cancel

    # The row's Edit opens its inline editor, whose ref widget has the button.
    assert "pick button: the field is edited" until_ok 10 click '#field-rows tr' friend button Edit
    assert "pick button: is clicked" until_ok 10 click '#field-rows tr' friend .pick-btn
    assert "pick button: opens a picker" until_ok 10 picking "Pick: friend"
    # The picker shows a metarecord list, which selects its first row once
    # loaded: a selection made before would be overwritten by it.
    assert "pick button: the picker's list has selected a row" \
        until_ok 10 shows 'tr.row.cursor, .card.cursor'
    mfg view "$(picker_slot "Pick: friend")" viewer --path "$REPO_DIR/c.txt" >/dev/null \
        || die "view viewer c.txt"
    run pick:confirm
    assert "pick button: the picker closes" until_ok 10 not_picking "Pick: friend"
    # The pick's result reaches the editor after the command resolves.
    assert "pick button: the editor holds the pick" \
        until_ok 10 reads "$c" '#field-rows tr' friend input
    assert "pick button: the edit is confirmed" until_ok 10 click '#field-rows tr' friend button OK
    assert "pick button: the picked metarecord is written" until_ok 10 field_is "$a" friend "$c"
}

# right_is <panel type> — the right slot shows that panel.
right_is() { [ "$(gui_status "(s['layout']['right'] or {}).get('panel_type')")" = "$1" ]; }

scenario_config_files() {
    needs_clicks config-files || return 0
    new_repo config-files
    local map="$REPO_DIR/.metafolder/config/metadata-map.toml"
    run panel:open here config

    # The repository's own files are listed beside the global ones.
    assert "config files: the repository's files are listed" \
        until_ok 10 shows '#files tr' "$map"
    assert "config files: the global ones too" shows '#files tr' 'cli/config.toml'
    # Show previews the file beside, as the selection.
    assert "config files: Show is clicked" click '#files tr' "$map" button Show
    assert "config files: the viewer panel opens beside" \
        until_ok 10 right_is viewer
    assert_eq "config files: the file is the selection" "[\"$map\"]" "$(ws_var selected_paths)"
}

scenario_suggested_key() {
    needs_keyboard suggested-key || return 0
    needs_clicks suggested-key || return 0
    new_repo suggested-key
    local file="$CONFIG_HOME/metafolder/gui/keybindings.toml"
    # The panel suggests ctrl+alt+y when it mounts.
    show_panel left e2e-keys e2e-keys:ping
    run panel:open here keybindings

    # The keybindings panel says it is suggested, and offers no Remove: it is not
    # in the file.
    assert_contains "suggested key: its row says so" \
        "$(until_ok 10 webview text '#bindings tr' ctrl+alt+y 2>/dev/null)" "suggested"
    assert_not "suggested key: no Remove" click '#bindings tr' ctrl+alt+y button Remove
    # Saved in its own place, it is written to the file, which overrides it.
    run keybindings:focus key
    typed "ctrl+alt+y"
    keys Tab
    typed "e2e-keys:ping"
    keys Tab
    typed "e2e-keys"
    assert "suggested key: saving writes it to the file" \
        until_ok 10 saving grep -q '^"ctrl+alt+y"' "$file"

    mfg message --workspace "$WS" "e2e: before ctrl+alt+y" >/dev/null
    run e2e-keys:ping
    status_is "suggested key: the command still runs" info "e2e: pinged"
}

# Last: the inspector docks into the window and may take the keyboard.
# ws_var <key> — a variable of the scenario's workspace, as JSON.
ws_var() {
    curl -sf -H "Authorization: Bearer $(cat "$XDG_RUNTIME_DIR/metafolder/gui.token")" \
        "http://127.0.0.1:$GUI_PORT/gui/workspaces/$WS/vars/$1" |
        python3 -c 'import json, sys; print(json.dumps(json.load(sys.stdin)["value"]))'
}
# fm_at <dir> [<cursor>] — the file manager shows <dir> (under the
# repository), its cursor on <cursor> — on nothing when none is given.
fm_at() {
    local cursor=null
    [ $# -gt 1 ] && cursor="\"$2\""
    [ "$(ws_var file-manager:dir)" = "\"$REPO_DIR$1\"" ] &&
        [ "$(ws_var file-manager:cursor)" = "$cursor" ]
}

# right_type — the panel type the right slot shows ("None" when hidden).
right_type() { gui_status "(s['layout']['right'] or {}).get('panel_type')"; }
# right_is <type> — for until_ok, which must re-read it on every try.
right_is() { [ "$(right_type)" = "$1" ]; }

# errs <glob> — the last status message is an error matching the glob.
errs() {
    local got
    got=$(mfg status-bar --workspace "$WS")
    # shellcheck disable=SC2053 # the right-hand side is a glob on purpose
    [[ $got == "error"$'\t'$1 ]]
}

# doc "Opening a row": Enter shows the row under the cursor in the viewer panel of
# the other slot, Shift+Enter in the detail panel — `panel:open`, which refuses
# a viewer with nothing of the selection to show.
scenario_open_tree_node() {
    needs_clicks open-tree-node || return 0
    needs_keyboard open-tree-node || return 0
    new_repo open-tree-node
    echo hi >"$REPO_DIR/song.txt"
    record "$REPO_DIR/song.txt" >/dev/null || die "record song.txt"
    show_panel left path-ref view:refresh path-ref
    until_ok 10 click li "" .mf-open-enter
    until_ok 10 shows span.name song.txt
    run panel:focus left
    until_ok 5 click li song.txt .mf-open-show
    assert "tree node: ↗ shows its file in the viewer panel" until_ok 10 right_is viewer
    run panel:focus left
    keys shift+Return
    assert "tree node: Shift+Enter shows it in the detail panel" until_ok 10 right_is metarecord-detail

    mfg view right message >/dev/null
    until_ok 5 click li song.txt .mf-open-detail
    assert "tree node: ⓘ shows it in the detail panel" until_ok 10 right_is metarecord-detail

    # The detail panel's own ↗, on the metarecord it displays: in its other slot,
    # the left one here. Enabled once the panel has resolved the file.
    until_ok 10 click '#metarecord-head' "" '.mf-open-show:not(:disabled)'
    assert "detail: ↗ shows its file in the other slot" until_ok 10 left_is viewer
}
left_is() { [ "$(gui_status "(s['layout']['left'] or {}).get('panel_type')")" = "$1" ]; }

scenario_open_viewers() {
    needs_keyboard open-viewers || return 0
    new_repo open-viewers
    echo hi >"$REPO_DIR/song.txt"
    touch "$REPO_DIR/loose.txt"
    local uuid
    uuid=$(record "$REPO_DIR/song.txt") || die "record song.txt"
    df_mf metarecord -i "$uuid" field add note:string=withfile >/dev/null || die "note"
    df_mf metarecord add note:string=nofile >/dev/null || die "nofile"

    run workspace:send "$WS" metarecord-list:query note=withfile
    show_panel left metarecord-list view:refresh metarecord-list
    run panel:focus left
    keys Return
    assert "open: Enter shows a file in the viewer panel" until_ok 10 right_is viewer
    run panel:focus left
    keys shift+Return
    assert "open: Shift+Enter shows it in the detail panel" until_ok 10 right_is metarecord-detail

    mfg view right message >/dev/null
    run workspace:send "$WS" metarecord-list:query note=nofile
    run view:refresh metarecord-list
    run panel:focus left
    keys Return
    assert "open: Enter on a metarecord without a file is refused" until_ok 10 \
        errs "no file or folder*"
    assert_eq "open: and nothing opened" message "$(right_type)"

    show_panel left file-manager view:refresh file-manager
    run cursor:find file-manager select song.txt
    run panel:focus left
    keys Return
    assert "open: Enter on a file of the file manager shows it" until_ok 10 right_is viewer
    # Selected as soon as listed, before its tracked status was read: the
    # metarecord still reaches the selection, so the detail panel opens.
    run panel:focus left
    keys shift+Return
    assert "open: Shift+Enter on a tracked file shows its metarecord" until_ok 10 \
        right_is metarecord-detail
    mfg view right message >/dev/null
    run cursor:find file-manager select loose.txt
    run panel:focus left
    keys shift+Return
    assert "open: Shift+Enter on an untracked file is refused" until_ok 10 \
        errs "no metarecord*"
    assert_eq "open: and no detail panel opened" message "$(right_type)"
}

# A grid of a video and a GIF gets their posters, kept in the repository's
# cache: drawn by the helpers, or with --decode-in-webview by the web view and
# handed back (doc "Decoding media in the web view"). The web view must not
# keep a blank one: WebKitGTK in a container without a GPU hands a canvas no
# video frame at all, and there only the GIF's poster is drawn.
scenario_posters() {
    if ! command -v ffmpeg >/dev/null; then
        printf 'SKIP posters: needs ffmpeg (to make the video and the GIF)\n'
        return 0
    fi
    # The video's poster is not counted where the web view draws: WebKitGTK
    # here hands a canvas no video frame (doc "Decoding media in the web view").
    local who=helpers least=3
    if $IN_WEBVIEW; then
        who="the web view"
        least=2
    fi
    new_repo posters
    make_pdf "$REPO_DIR/doc.pdf" 1
    ffmpeg -loglevel error -f lavfi -i testsrc=duration=2:size=160x120:rate=10 \
        -c:v libvpx -pix_fmt yuv420p "$REPO_DIR/clip.webm" || die "ffmpeg webm"
    ffmpeg -loglevel error -f lavfi -i testsrc=duration=1:size=80x60:rate=5 \
        "$REPO_DIR/anim.gif" || die "ffmpeg gif"
    local file uuid
    for file in clip.webm anim.gif doc.pdf; do
        uuid=$(record "$REPO_DIR/$file") || die "record $file"
        df_mf metarecord -i "$uuid" field add note:string=poster >/dev/null || die "note"
    done
    run workspace:send "$WS" metarecord-list:query note=poster
    show_panel left metarecord-list view:refresh metarecord-list
    run metarecord-list:set mode grid
    assert "posters: made by $who, kept in the repository" until_ok 20 \
        posters_at_least "$least" "$REPO_DIR"
    assert "posters: none of them blank" posters_at_least 0 "$REPO_DIR"
}

# Re-encoding a video (doc "Re-encoding a video"): media:reencode puts the new
# file beside the original, tied to it both ways. With E2E_REENCODE_CLIP — a
# video this machine plays badly, an AV1 4K one — the run also goes through the
# viewer's warning and its button, typing the arguments, and stops a second run
# from the task bar; without, a small clip is made and taken with `all`.
scenario_reencode() {
    needs_clicks reencode || return 0
    if ! command -v ffmpeg >/dev/null || ! command -v bwrap >/dev/null; then
        printf 'SKIP reencode: needs ffmpeg and bwrap (the re-encoding is confined)\n'
        return 0
    fi
    new_repo reencode
    mkdir -p "$REPO_DIR/films"
    local film="$REPO_DIR/films/film.webm"
    if [ -n "${E2E_REENCODE_CLIP:-}" ]; then
        ffmpeg -loglevel error -t 8 -i "$E2E_REENCODE_CLIP" -map 0 -c copy "$film" \
            || die "ffmpeg cut"
    else
        ffmpeg -loglevel error -f lavfi -i testsrc=duration=2:size=160x120:rate=10 \
            -c:v libvpx -pix_fmt yuv420p "$film" || die "ffmpeg webm"
    fi
    local uuid
    uuid=$(df_mf metarecord add --parents --path "$film") || die "record film"
    df_mf metarecord -i "$uuid" field add rating:int=4 >/dev/null || die "rating"
    show_panel left viewer view:refresh viewer
    select_path "$film"

    local made="$REPO_DIR/films/film.240p.h264.mkv"
    # Not piped into grep -q: under pipefail, grep leaving at the first match can
    # kill mfg with SIGPIPE and fail the test it passed.
    if grep -q '^slow' <<<"$(mfg media-probe "$film")"; then
        run viewer:play-pause
        assert "reencode: the warning offers it" until_ok 60 \
            shows '#media-warning button' 'Re-encode'
        if $KEYBOARD; then
            click '#media-warning button' 'Re-encode'
            assert "reencode: the button asks the codec" until_ok 10 \
                shows '.command-input .prompt' 'codec'
            typed h264
            keys Return
            assert "reencode: then the height" until_ok 10 \
                shows '.command-input .prompt' 'height'
            typed 240p
            keys Return
        else
            run media:reencode h264 240p
        fi
    else
        run media:reencode h264 240p all
    fi
    assert "reencode: the new file is made beside the original" until_ok 300 test -s "$made"
    local new=""
    reencode_recorded() { new=$(df_mf uuid "$made" 2>/dev/null) && [ -n "$new" ] \
        && [ "$(df_mf metarecord -i "$uuid" field get reencoded_as 2>/dev/null)" = "$new" ]; }
    assert "reencode: the original names its re-encoding" until_ok 60 reencode_recorded
    assert_eq "reencode: the copy names its original" "$uuid" \
        "$(df_mf metarecord -i "$new" field get reencoded_from)"
    assert_eq "reencode: the copy has the original's fields" 4 \
        "$(df_mf metarecord -i "$new" field get rating)"
    assert_eq "reencode: in h264, 240 high" "h264,240" "$(ffprobe -v error -select_streams v:0 \
        -show_entries stream=codec_name,height -of csv=p=0 "$made")"

    [ -n "${E2E_REENCODE_CLIP:-}" ] || return 0
    # A second run, stopped from the task bar: nothing of it stays.
    mfg command --timeout-ms 600000 "media:reencode vp9 keep all" >"$WORK/reencode.out" 2>&1 &
    local runner=$!
    assert "reencode: the run shows in the task bar, stoppable" until_ok 60 \
        shows '.task-bar .stop'
    click '.task-bar .stop'
    wait "$runner"
    assert "reencode: stopped, it says so" until_ok 10 shows '.status-bar' 'stopped'
    assert_eq "reencode: nothing of the stopped run is left" "" \
        "$(find "$REPO_DIR/films" -mindepth 1 -maxdepth 1 ! -name film.webm \
            ! -name film.240p.h264.mkv -printf '%f\n')"
    assert_eq "reencode: the original still names one re-encoding" "$new" \
        "$(df_mf metarecord -i "$uuid" field get reencoded_as)"
}

# A PDF's pages in the viewer (doc "Document preview"): drawn by poppler, or,
# with --decode-in-webview, by PDF.js in its sandboxed frame (doc "Decoding
# media in the web view") — the page count read, and a page turned.
scenario_pdf_pages() {
    needs_clicks pdf-pages || return 0
    if ! $IN_WEBVIEW && ! command -v pdftoppm >/dev/null; then
        printf 'SKIP pdf-pages: needs poppler (pdftoppm), or --decode-in-webview\n'
        return 0
    fi
    new_repo pdf-pages
    make_pdf "$REPO_DIR/two.pdf" 2
    record "$REPO_DIR/two.pdf" >/dev/null || die "record two.pdf"
    show_panel left viewer viewer:page first
    select_path "$REPO_DIR/two.pdf"
    # Poppler keeps the pages in the file's repository, which the GUI learns
    # once its repository list is no older than `repo-list-cache-ttl-secs`.
    assert "pdf-pages: the page count is read" until_ok 20 pdf_page_shown "1 / 2"
    local page='#viewer img[src*="/document?"]'
    $IN_WEBVIEW && page='#viewer img[src^="blob:"]'
    assert "pdf-pages: the page is a picture" until_ok 20 shows "$page"
    run viewer:page next
    assert "pdf-pages: the next page" until_ok 20 reads "2 / 2" '#page-label'
    assert "pdf-pages: still a picture" until_ok 20 shows "$page"
}

# pdf_page_shown <label> — the viewer, drawn again, shows that page of a
# document as a picture.
pdf_page_shown() {
    run view:refresh viewer
    reads "$1" '#page-label' && ! shows '#viewer .placeholder'
}

# make_pdf <file> <pages> — a PDF of that many pages, each a line of text and a
# blue band, written without any PDF tool.
make_pdf() {
    python3 - "$1" "$2" <<'PDF'
import sys
path, count = sys.argv[1], int(sys.argv[2])
objects = ["<< /Type /Catalog /Pages 2 0 R >>", None,
           "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
kids = []
for n in range(count):
    text = f"BT /F1 24 Tf 20 100 Td (Page {n + 1}) Tj ET 0 0 1 rg 20 20 160 40 re f"
    objects.append(f"<< /Length {len(text)} >>\nstream\n{text}\nendstream")
    objects.append(f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] "
                   f"/Contents {len(objects)} 0 R /Resources << /Font << /F1 3 0 R >> >> >>")
    kids.append(f"{len(objects)} 0 R")
objects[1] = f"<< /Type /Pages /Kids [{' '.join(kids)}] /Count {count} >>"
out, offsets = b"%PDF-1.4\n", []
for number, body in enumerate(objects, 1):
    offsets.append(len(out))
    out += f"{number} 0 obj\n{body}\nendobj\n".encode()
xref = len(out)
out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
out += "".join(f"{o:010d} 00000 n \n" for o in offsets).encode()
out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
open(path, "wb").write(out)
PDF
}

# posters_at_least <n> <repo> — the repository's thumbnail cache holds at least
# n posters, and none is blank (every pixel transparent, or all one colour).
posters_at_least() {
    find "$2" -path '*/thumbnails/*.png' -not -path '*/.tmp-*' -print0 2>/dev/null | python3 -c '
import struct, sys, zlib
def pixels(path):
    data = open(path, "rb").read()
    pos, chunks = 8, {}
    while pos < len(data):
        size, kind = struct.unpack(">I4s", data[pos:pos + 8])
        chunks.setdefault(kind, b"")
        chunks[kind] += data[pos + 8:pos + 8 + size]
        pos += 12 + size
    width, height, depth, colour = struct.unpack(">IIBB", chunks[b"IHDR"][:10])
    if depth != 8 or colour not in (0, 2, 4, 6):
        return None, None  # not what a canvas or ffmpeg writes: not judged
    channels = {0: 1, 2: 3, 4: 2, 6: 4}[colour]
    raw, stride, rows, prev = zlib.decompress(chunks[b"IDAT"]), width * channels, [], bytearray(width * channels)
    for y in range(height):
        kind, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = line[x - channels] if x >= channels else 0
            b, c = prev[x], prev[x - channels] if x >= channels else 0
            p = a + b - c
            pred = [0, a, b, (a + b) // 2, a if abs(p - a) <= min(abs(p - b), abs(p - c)) else (b if abs(p - b) <= abs(p - c) else c)][kind]
            line[x] = (line[x] + pred) & 255
        rows.append(line)
        prev = line
    return channels, rows
paths = [p for p in sys.stdin.read().split("\0") if p]
for path in paths:
    channels, rows = pixels(path)
    if rows is None:
        continue
    alphas = {line[x] for line in rows for x in range(channels - 1, len(line), channels)} if channels in (2, 4) else {255}
    colours = {bytes(line[x:x + channels]) for line in rows for x in range(0, len(line), channels)}
    if alphas == {0} or len(colours) < 2:
        sys.exit(1)
sys.exit(0 if len(paths) >= int(sys.argv[1]) else 1)
' "$1"
}

# doc "Jumping to an entry": `cursor:find file-manager walk` enters each directory
# named and asks again from inside; a file ends the walk, selected, and
# shift+Return stops on a directory, selected.
# The help panel's search box is a text zone like the list's (doc "help
# panel"): Enter searches and leaves it, so Backspace then goes up a topic
# instead of deleting a character; s empties it and goes back in. A page
# starts with its title.
scenario_help_keys() {
    needs_keyboard help-keys || return 0
    needs_clicks help-keys || return 0
    new_repo help-keys
    show_panel left help help:focus search
    keys ctrl+a
    typed "help panel"
    keys Return
    assert "help-keys: Enter opens the page" until_ok 10 reads "help panel" "#help-search"
    assert "help-keys: the page starts with its title" until_ok 10 reads "help panel" "#help-title"
    keys Left
    assert "help-keys: Left, out of the box, goes up to the topic" \
        until_ok 10 reads "panel" "#help-search"
    # The pages shown are the panel's history, as in a browser (doc "help
    # panel"): Ctrl+P / Ctrl+N out of the box. A page revisited is named in the
    # box by its id, as a page opened by a link is.
    keys ctrl+p
    assert "help-keys: Ctrl+P goes back to the page shown before" \
        until_ok 10 reads "help-panel" "#help-search"
    keys ctrl+n
    assert "help-keys: Ctrl+N goes forward again" \
        until_ok 10 reads "panel" "#help-search"
    # The same by the buttons before the box: ← back, ↑ up to the topic.
    assert "help-keys: ← goes back" until_ok 10 click '#help-search-line button[data-nav="back"]'
    assert "help-keys: ...to the page before" until_ok 10 reads "help-panel" "#help-search"
    assert "help-keys: ↑ goes up" until_ok 10 click '#help-search-line button[data-nav="up"]'
    assert "help-keys: ...to the topic" until_ok 10 reads "panel" "#help-search"
    # `p E`: the panel's field, edited from empty (doc "Choosing keybindings").
    keys p shift+e
    # Emptied and focused in one step: typed earlier, the letters would be keys.
    until_ok 10 focused "#help-search"
    typed "trash"
    assert "help-keys: p E empties the box and goes into it" until_ok 10 reads "trash" "#help-search"
    keys Return
    assert "help-keys: Enter leaves the box" until_ok 10 no_field
    keys p shift+e
    assert "help-keys: p E empties the box again" until_ok 10 reads "" "#help-search"
    assert "help-keys: p E goes into it again" until_ok 10 focused "#help-search"
    # `Ctrl+h k` while typing: the two keys and the key asked about stay out of the
    # box, and `h` alone is still text (doc "Keybinding variables").
    typed "ah"
    until_ok 10 reads "ah" "#help-search"
    keys ctrl+h k
    until_ok 10 says "Describe which key? (escape cancels)"
    keys q
    sleep 0.5
    assert "help-keys: Ctrl+h k in a field asks about the next key, typing nothing" \
        until_ok 10 reads "ah" "#help-search"
    typed "b"
    assert "help-keys: the field takes text again after the answer" \
        until_ok 10 reads "ahb" "#help-search"
}

# The help's cursor (doc "help panel"): over a list of results, the arrows move
# it and Enter opens the page under it; over a page, they scroll the page.
# doc "Hints": labels on the real layout, and what typing one does to each kind of
# element. jsdom lays nothing out, so where a label lands is only seen here.
scenario_hints() {
    needs_keyboard hints || return 0
    needs_clicks hints || return 0
    new_repo hints
    show_panel left help help:focus search
    keys ctrl+a
    typed "help panel"
    keys Return
    assert "hints: the page is shown" until_ok 10 reads "help panel" "#help-title"

    run panel:focus left
    keys l
    assert "hints: its key shows the labels" until_ok 10 shows ".hint-bar"
    local label_left label_top _r _b field_left field_top
    read -r label_left label_top _r _b < <(webview bounds ".hint-label" "a")
    read -r field_left field_top _r _b < <(webview bounds "#help-search")
    local gap_left=$(( ${label_left%.*} - ${field_left%.*} )) gap_top=$(( ${label_top%.*} - ${field_top%.*} ))
    assert "hints: the first label is on the search box" \
        test "${gap_left#-}" -lt 10 -a "${gap_top#-}" -lt 10
    keys Escape
    assert "hints: Escape cancels" until_ok 10 eval '! shows ".hint-bar"'

    run hints:open
    until_ok 10 shows ".hint-bar"
    keys a
    typed "x"
    assert "hints: a text zone takes the focus" until_ok 10 reads "help panelx" "#help-search"
    run help:focus search clear
    typed "#trash"
    run help:apply search
    assert "hints: a search lists results" until_ok 10 shows "#help-results"

    # A row is clickable by its style alone: labelled, and a click opens its page.
    run panel:focus left
    run hints:open
    until_ok 10 shows ".hint-bar"
    typed "d"
    assert "hints: its label clicks the row" until_ok 10 eval '! shows ".hint-bar"'
    assert "hints: which opens its page" until_ok 10 shows "#help-title"
}

scenario_help_cursor() {
    needs_keyboard help-cursor || return 0
    new_repo help-cursor
    show_panel left help help:focus search
    keys ctrl+a
    typed "#trash"
    assert "help-cursor: the search is typed" until_ok 10 reads "#trash" "#help-search"
    # Leaves the box, once its effect is visible: a Return typed would race
    # the Down after it, which the box would still take.
    run help:apply search
    keys Down
    assert "help-cursor: Down puts the cursor on the first result" \
        until_ok 10 shows "#help-results li.selected"
    local first
    first=$(webview text "#help-results li.selected" "" ".result-title")
    # The first result's title, which some page has (an empty one never matches).
    is_first() { [ -n "$first" ] && reads "$first" "$@"; }
    keys Down
    assert "help-cursor: Down again moves it to the next one" \
        until_ok 10 not_reads "$first" "#help-results li.selected" "" ".result-title"
    keys Up
    assert "help-cursor: Up moves it back" \
        until_ok 10 is_first "#help-results li.selected" "" ".result-title"
    keys Return
    assert "help-cursor: Enter opens the page under the cursor" \
        until_ok 10 is_first "#help-title"
    # A page long enough to scroll, the focus out of the box help:open puts it in.
    run help:open the-metafolder-api
    run help:apply search
    assert "help-cursor: a long page is shown" until_ok 10 shows "#help-title" "The metafolder API"
    # How far the page is scrolled; spelled out per test, as shellcheck cannot
    # parse an operator given as an argument to [ ].
    scroll_top() { webview scroll "#help-scroll" 2>/dev/null; }
    scrolled_down() { local y; y=$(scroll_top) && [ "$y" -gt 0 ]; }
    at_top() { local y; y=$(scroll_top) && [ "$y" -eq 0 ]; }
    keys Down Down
    assert "help-cursor: on a page, Down scrolls it" until_ok 10 scrolled_down
    keys Home
    assert "help-cursor: Home goes back to its top" until_ok 10 at_top
}

# + - 0 zoom the focused panel as a whole (doc "view:zoom"), and the zoom is
# the workspace's: it is still there once the panel is shown again.
scenario_zoom() {
    needs_keyboard zoom || return 0
    needs_clicks zoom || return 0
    new_repo zoom
    show_panel left metarecord-list view:refresh metarecord-list
    zoom_is() { [ "$(webview zoom "#columns-input" 2>/dev/null)" = "$1" ]; }
    assert "zoom: a panel starts at 100 %" until_ok 10 zoom_is 1
    run panel:focus left
    keys plus plus
    assert "zoom: + + zooms the list in twice" until_ok 10 zoom_is 1.21
    keys minus
    assert "zoom: - zooms it out" until_ok 10 zoom_is 1.1
    show_panel left help help:focus search
    keys Escape
    show_panel left metarecord-list view:refresh metarecord-list
    assert "zoom: kept by the workspace" until_ok 10 zoom_is 1.1
    keys 0
    assert "zoom: 0 goes back to 100 %" until_ok 10 zoom_is 1
}

# view:refresh in the panels that show one metarecord or one file: what changed
# outside the GUI (an edit on disk, a write from `mf`) reaches neither panel by
# itself — the refresh reads it again (doc "Generic panel commands").
scenario_refresh() {
    needs_clicks refresh || return 0
    new_repo refresh
    printf 'before\n' >"$REPO_DIR/f.txt"
    local f
    f=$(record "$REPO_DIR/f.txt")
    select_path "$REPO_DIR/f.txt"
    mfg layout right "$WS" >/dev/null || die "layout right $WS"
    show_panel right metarecord-detail metarecord:cancel
    assert "refresh: the viewer panel shows the text" until_ok 10 shows pre before

    printf 'after\n' >"$REPO_DIR/f.txt"
    df_mf metarecord -i "$f" field set e2e_note:string=fresh >/dev/null
    run view:refresh viewer
    command_ok "refresh: view:refresh viewer resolves"
    assert "refresh: the viewer panel reads the file again" until_ok 10 shows pre after
    run view:refresh metarecord-detail
    command_ok "refresh: view:refresh metarecord-detail resolves"
    assert "refresh: the detail reads the metarecord again" \
        until_ok 10 shows '#field-rows td.value' fresh
    mfg layout right - >/dev/null
}

# global_var <key> — a global GUI variable, as JSON.
global_var() {
    curl -sf -H "Authorization: Bearer $(cat "$XDG_RUNTIME_DIR/metafolder/gui.token")" \
        "http://127.0.0.1:$GUI_PORT/gui/vars/$1" |
        python3 -c 'import json, sys; print(json.dumps(json.load(sys.stdin)["value"]))'
}

# clipboard_is <json> — the file clipboard holds <json> (compared as values:
# the GUI does not keep the keys in order).
clipboard_is() {
    python3 -c 'import json, sys; sys.exit(json.loads(sys.argv[1]) != json.loads(sys.argv[2]))' \
        "$(global_var clipboard)" "$1"
}

# clipboard:paste (doc "clipboard:paste"): always in the folder holding the
# selection, a folder or a file alike; a folder copied onto itself lands beside itself. Run on real files:
# telling one from a folder is the listing failing.
scenario_paste() {
    new_repo paste
    mkdir -p "$REPO_DIR/d" "$REPO_DIR/e"
    touch "$REPO_DIR/d/a.txt" "$REPO_DIR/e/x.txt"

    select_path "$REPO_DIR/d/a.txt"
    run clipboard:copy viewer
    select_path "$REPO_DIR/e/x.txt"
    run clipboard:paste viewer
    command_ok "paste: on a file resolves"
    assert "paste: on a file lands beside it" until_ok 5 test -e "$REPO_DIR/e/a.txt"
    select_path "$REPO_DIR/e/x.txt"
    run clipboard:paste viewer
    assert "paste: a name taken gets a copy suffix" until_ok 5 test -e "$REPO_DIR/e/a copy.txt"
    select_path "$REPO_DIR/e"
    run clipboard:paste viewer
    assert "paste: on a folder, beside it and not inside" until_ok 5 test -e "$REPO_DIR/a.txt"

    select_path "$REPO_DIR/d"
    run clipboard:copy viewer
    run clipboard:paste viewer
    assert "paste: a folder on itself lands beside itself" until_ok 5 test -e "$REPO_DIR/d copy/a.txt"
    assert_not "paste: and not inside itself" test -e "$REPO_DIR/d/d"

    # The file manager pastes in the folder it shows.
    touch "$REPO_DIR/new.txt"
    select_path "$REPO_DIR/new.txt"
    run clipboard:cut viewer
    run workspace:send "$WS" selected_paths "[\"$REPO_DIR/d/a.txt\"]"
    show_panel left file-manager view:refresh file-manager
    run file-manager:reveal here
    until_ok 10 fm_at /d a.txt || die "paste: the file manager never reached d"
    run clipboard:paste file-manager
    assert "paste: the file manager pastes in the folder it shows" until_ok 5 \
        test -e "$REPO_DIR/d/new.txt"
    assert_not "paste: a cut moves" test -e "$REPO_DIR/new.txt"
}

# clipboard:copy / cut take the checked metarecords' files, else the row under
# the cursor's, in the metarecord list as in the file manager; clipboard:clear
# empties the clipboard.
scenario_clipboard() {
    new_repo clipboard
    mkdir -p "$REPO_DIR/d"
    touch "$REPO_DIR/d/a.txt" "$REPO_DIR/d/b.txt"
    local d a b
    d=$(record "$REPO_DIR/d")
    a=$(record "$REPO_DIR/d/a.txt")
    b=$(record "$REPO_DIR/d/b.txt")
    show_panel left metarecord-list view:refresh metarecord-list

    run workspace:send "$WS" selected_metarecords "[\"$b\",\"$a\"]"
    run clipboard:copy metarecord-list
    command_ok "clipboard: copy in the list resolves"
    assert "clipboard: the list copies every checked file" until_ok 5 clipboard_is \
        "{\"paths\": [\"$REPO_DIR/d/b.txt\", \"$REPO_DIR/d/a.txt\"], \"mode\": \"copy\"}"

    run clipboard:clear
    command_ok "clipboard: clear resolves"
    assert "clipboard: clear empties it" until_ok 5 clipboard_is null

    # Nothing checked: the row under the cursor, in the folder's list.
    run workspace:send "$WS" selected_metarecords "[]"
    run workspace:send "$WS" selected_metarecord "{\"uuid\":\"$d\",\"repo\":\"$DF_REPO\"}"
    run metarecord-list:folder here
    until_ok 5 query_is 'mfr_path -> "/d"' || die "clipboard: the list never showed the folder"
    run view:refresh metarecord-list
    run cursor:first metarecord-list
    run clipboard:cut metarecord-list
    command_ok "clipboard: cut in the list resolves"
    assert "clipboard: with nothing checked, the row under the cursor" until_ok 5 \
        python3 -c 'import json, sys
c = json.loads(sys.argv[1])
sys.exit(not (c["mode"] == "cut" and len(c["paths"]) == 1
              and c["paths"][0].startswith(sys.argv[2] + "/d/")))' \
        "$(global_var clipboard)" "$REPO_DIR"

    # The file manager takes the checked files too.
    run workspace:send "$WS" selected_metarecords "[\"$a\"]"
    show_panel left file-manager view:refresh file-manager
    run clipboard:copy file-manager
    command_ok "clipboard: copy in the file manager resolves"
    assert "clipboard: the file manager copies the checked file" until_ok 5 clipboard_is \
        "{\"paths\": [\"$REPO_DIR/d/a.txt\"], \"mode\": \"copy\"}"
    run clipboard:clear

    # A file without a metarecord is checked by its path, and copied with the
    # checked metarecords' files (doc "Cross-panel selection").
    touch "$REPO_DIR/d/c.txt"
    run workspace:send "$WS" selected_paths "[\"$REPO_DIR/d/c.txt\"]"
    run file-manager:reveal here
    until_ok 10 fm_at /d c.txt || die "clipboard: the file manager never reached d/c.txt"
    run file-manager:select toggle
    command_ok "clipboard: checking an untracked file resolves"
    assert "clipboard: the untracked file is checked by its path" until_ok 5 \
        untracked_checked "[\"$REPO_DIR/d/c.txt\"]"
    run clipboard:copy file-manager
    assert "clipboard: the file manager copies the checked file and path" until_ok 5 clipboard_is \
        "{\"paths\": [\"$REPO_DIR/d/a.txt\", \"$REPO_DIR/d/c.txt\"], \"mode\": \"copy\"}"
    run clipboard:clear

    # Recording it takes the checked paths alone; recorded, it stays checked,
    # as a metarecord.
    run file:record file-manager
    command_ok "clipboard: recording the checked path resolves"
    assert "clipboard: the recorded path leaves the checked paths" until_ok 10 untracked_checked "[]"
    assert "clipboard: and is checked as its metarecord" until_ok 10 checked_count 2
}

# untracked_checked <json> — the workspace's checked paths without a metarecord.
untracked_checked() { [ "$(ws_var selected_untracked_paths)" = "$1" ]; }
# checked_count <n> — how many metarecords the workspace has checked.
checked_count() {
    python3 -c 'import json, sys; sys.exit(len(json.loads(sys.argv[1])) != int(sys.argv[2]))' \
        "$(ws_var selected_metarecords)" "$1"
}

scenario_walk() {
    needs_keyboard walk || return 0
    new_repo walk
    mkdir -p "$REPO_DIR/a/b"
    touch "$REPO_DIR/a/b/c.txt" "$REPO_DIR/a/other.txt"
    show_panel left file-manager view:refresh file-manager

    run cursor:find file-manager walk a/
    assert "walk: a directory named is entered" until_ok 10 fm_at /a
    answer "b"
    keys Return
    assert "walk: and the question asked again inside it" until_ok 10 fm_at /a/b
    answer "c.txt"
    keys Return
    assert "walk: a file named is selected" until_ok 10 fm_at /a/b c.txt

    run cursor:parent file-manager
    run cursor:parent file-manager
    run cursor:find file-manager walk a/
    assert "walk: again from the root" until_ok 10 fm_at /a
    answer "b"
    keys shift+Return
    assert "walk: shift+return stops on the directory, selected" until_ok 10 fm_at /a b

    # The tree explorer walks the same way, over the mfr_path forest: a node
    # with children is gone into, a leaf is selected.
    { record "$REPO_DIR/a" >/dev/null && record "$REPO_DIR/a/b" >/dev/null &&
        record "$REPO_DIR/a/b/c.txt" >/dev/null; } || die "record a/b/c.txt"
    show_panel left path-ref view:refresh path-ref
    run path-ref:set field mfr_path
    run cursor:find path-ref walk /
    for name in a b; do
        answer "$name"
        keys Return
    done
    answer "c.txt"
    keys Return
    assert "walk (path-ref): a leaf named is selected" until_ok 10 tree_at /a/b/c.txt

    run cursor:root path-ref
    run cursor:find path-ref walk /
    answer "a"
    keys Return
    answer "b"
    keys shift+Return
    assert "walk (path-ref): shift+return stops on the node, selected" until_ok 10 tree_at /a/b
}

# The slideshow (doc "Slideshow"): `viewer:play query` walks what the list
# shows — the images for their time, the rest passed over — and says when it is
# done. The viewer panel must be on screen: a hidden one shows nothing, so a
# slideshow there waits.
scenario_slideshow() {
    new_repo slideshow
    # Two 1×1 PNGs and a text: two images to wait on, the rest to skip.
    for name in a b; do
        printf '\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\rIDATx\x9cc\xf8\x0f\x00\x00\x01\x01\x00\x05\x18\xd8N\0\0\0\0IEND\xaeB`\x82' \
            >"$REPO_DIR/$name.png"
        record "$REPO_DIR/$name.png" >/dev/null || die "record $name.png"
    done
    echo hello >"$REPO_DIR/c.txt"
    record "$REPO_DIR/c.txt" >/dev/null || die "record c.txt"

    show_panel left metarecord-list view:refresh metarecord-list
    # Assigned rather than split: an earlier scenario may have left the right
    # slot open, and `panel:split` would then close it.
    mfg layout right "$WS" >/dev/null || die "layout right $WS"
    mfg view right viewer >/dev/null || die "view right viewer"

    run viewer:play selection
    status_is "slideshow: an empty selection plays nothing" info \
        'No metarecords are checked — nothing to play.'

    run viewer:play query
    command_ok "slideshow: viewer:play query starts"
    assert "slideshow: the query shown is played to its end" until_ok 30 says 'Slideshow finished.'
    # The text and the root folder are passed over, never left on screen.
    assert_eq "slideshow: it ends on an image" png \
        "$(ws_var selected_paths | python3 -c 'import json, sys; print(json.load(sys.stdin)[0].rsplit(".", 1)[-1])')"

    run viewer:play stop
    status_is "slideshow: stop with none running says so" info 'No slideshow is running.'
    mfg layout right - >/dev/null
}

# tree_at <path> — the tree explorer's selected node is <path>.
tree_at() {
    [ "$(ws_var selected_path_ref | python3 -c 'import json, sys
print((json.load(sys.stdin) or {}).get("path"))')" = "$1" ]
}

pos_is() { [ "$(df_mf metarecord -i "$1" field get pos 2>/dev/null)" = "$2" ]; }

# Ordering a list by an int field (doc "Ordering a list"): `toggle order` numbers
# what has no position, `order-move` swaps, Alt+↓ is the same move, and above
# 50 positions to write it asks first.
scenario_order() {
    new_repo order
    local a b c
    a=$(df_mf metarecord add grp:string=o) || die "add a"
    b=$(df_mf metarecord add grp:string=o pos:int=1) || die "add b"
    c=$(df_mf metarecord add grp:string=o pos:int=5) || die "add c"
    run workspace:send "$WS" metarecord-list:query grp=o
    show_panel left metarecord-list view:refresh metarecord-list

    run metarecord-list:toggle order pos
    command_ok "order: on resolves"
    assert "order: on numbers the unnumbered after the largest" until_ok 10 pos_is "$a" 6
    assert_eq "order: on keeps the numbered" "1 5" "$(df_mf metarecord -i "$b" field get pos) $(df_mf metarecord -i "$c" field get pos)"
    assert_eq "order: the order field is kept in the workspace" '"pos"' "$(ws_var metarecord-list:order-field)"

    run cursor:first metarecord-list
    run metarecord-list:order-move down
    command_ok "order: move resolves"
    assert "order: move down swaps with the row below" until_ok 10 pos_is "$b" 5
    assert "order: ...which takes the moved row's position" until_ok 10 pos_is "$c" 1

    if $KEYBOARD; then
        mfg layout left "$WS" >/dev/null
        keys alt+Down
        assert "order: Alt+Down moves the row under the cursor again" until_ok 10 pos_is "$b" 6
        assert "order: ...swapping with the last" until_ok 10 pos_is "$a" 5
    else
        printf 'SKIP order: Alt+Down needs %s\n' "$DRIVER_KEYS_NEED"
    fi

    run metarecord-list:toggle order
    assert_eq "order: off forgets the order field" 'null' "$(ws_var metarecord-list:order-field)"

    local i
    for i in $(seq 1 51); do df_mf metarecord add grp:string=many >/dev/null || die "add $i"; done
    run workspace:send "$WS" metarecord-list:query grp=many
    run view:refresh metarecord-list
    answering no metarecord-list:set order rank
    assert "order: above 50 positions it asks, naming the count" \
        grep -q "51 metarecords" <<<"$LAST_QUESTIONS"
    assert_eq "order: declined, nothing is written" "" \
        "$(df_mf metarecord -q 'rank IS PRESENT' get 2>/dev/null)"
}

# The two command modules (doc "User commands"): `tag:add`, of the shipped
# commands.js, answers through `mf.tag.answer`; `user:rate`, of
# user-commands.js, is a command of the running GUI too.
has_tag() { [ -n "$(df_mf metarecord -i "$1" field get tag 2>/dev/null)" ]; }
scenario_user_commands() {
    new_repo usercmds
    printf 'x\n' >"$REPO_DIR/f.txt"
    local f
    f=$(record "$REPO_DIR/f.txt")

    select_path "$REPO_DIR/f.txt"
    run tag:add tag music/jazz
    command_ok "tag:add runs"
    assert "tag:add: the selected metarecord has the tag" until_ok 10 has_tag "$f"

    # user:rate is an entry of user-commands.js: a command the GUI knows,
    # where an unknown one is refused in the status bar.
    mfg command --timeout-ms 2000 user:nope >/dev/null 2>&1
    status_is "an unknown command is refused" error 'unknown command: user:nope'

    # ...and it writes: the bulk write it runs is the detail panel's, over
    # the checked metarecords. The repo has no `rating` field yet, so nothing
    # but the invocation can type it — asked for, it would wait in the input.
    show_panel left metarecord-list view:refresh metarecord-list
    run metarecord-list:select all
    mfg layout right "$WS" >/dev/null || die "layout right $WS"
    show_panel right metarecord-detail metarecord:cancel
    answering yes user:rate 4
    command_ok "user:rate runs, answering its one confirmation"
    assert "user:rate: the checked metarecord is rated 4" until_ok 10 rated "$f" 4
    mfg layout right - >/dev/null
}
rated() { [ "$(df_mf metarecord -i "$1" field get rating 2>/dev/null)" = "$2" ]; }

# A command resolves when its effect is visible (doc "When a command has
# finished"): what each step reads is read at once, never through until_ok —
# a step that waited would hide the race this scenario is about.
scenario_settle() {
    new_repo settle
    local first second
    for n in 1 2 3; do df_mf metarecord add note:string="n$n" >/dev/null; done

    # Opening the list builds it, shows it, and it runs its query: the row it
    # selects once loaded is there when the command returns.
    run panel:open here metarecord-list
    command_ok "settle: panel:open runs"
    first=$(ws_var selected_metarecord)
    assert "settle: the list has selected a row when panel:open returns" \
        test "$first" != null

    # Moving the cursor selects the next row by the time the command returns.
    run cursor:next metarecord-list
    second=$(ws_var selected_metarecord)
    assert "settle: cursor:next has moved the selection when it returns" \
        test "$second" != null -a "$second" != "$first"
}

# Saved workspaces (doc "Saved workspaces"): a work saved in the repository,
# opened back over a changed query, replaced only once confirmed; as the
# default, loaded whole into a workspace:new and as layout variables only into
# a script's workspace.
scenario_saved_workspaces() {
    new_repo saved
    local file="$REPO_DIR/.metafolder/gui/workspaces/tri.json" ws1 new scripted
    ws1=$WS
    run workspace:send "$WS" metarecord-list:columns '"name"'
    run workspace:send "$WS" metarecord-list:query note=hello

    run workspace:save work tri
    command_ok "saved: workspace:save runs"
    assert "saved: the file is in the repository" test -f "$file"
    status_is "saved: it says so" info 'workspace saved as "tri" (work)'

    run workspace:send "$WS" metarecord-list:query note=changed
    run workspace:open here tri
    assert_eq "saved: open here puts the query back" '"note=hello"' \
        "$(ws_var metarecord-list:query)"

    answering no workspace:save work tri
    assert "saved: replacing asks first" grep -q 'Replace the workspace saved as "tri"' \
        <<<"$LAST_QUESTIONS"

    run workspace:set-default tri
    run workspace:send "$WS" metarecord-list:query note=other
    run workspace:new self-repo
    new=$(slot_ws left)
    WS=$new
    assert "saved: workspace:new made a workspace" test "$new" != "$ws1"
    assert_eq "saved: the default is loaded whole into workspace:new" '"note=hello"' \
        "$(ws_var metarecord-list:query)"

    scripted=$(mfg workspace new --repo "$DF_REPO" --left message) || die "workspace new"
    WS=$scripted
    assert_eq "saved: a script's workspace gets the layout" '"name"' \
        "$(ws_var metarecord-list:columns)"
    assert_eq "saved: ...and not the work" 'null' "$(ws_var metarecord-list:query)"

    WS=$ws1
    mfg layout left "$WS" >/dev/null || die "layout left $WS"
    run workspace:delete-saved tri
    assert "saved: delete-saved removes the file" test ! -e "$file"
    assert "saved: ...and the default with it" \
        test ! -e "$REPO_DIR/.metafolder/gui/default-workspace"
}

scenario_devtools() {
    new_repo devtools
    run devtools:open
    command_ok "devtools open"
}

for scenario in "${SCENARIOS[@]}"; do
    fn="scenario_${scenario//-/_}"
    if ! declare -F "$fn" >/dev/null; then
        fail=$((fail + 1)); printf 'FAIL unknown scenario %s\n' "$scenario"
        continue
    fi
    echo "── $scenario"
    "$fn"
done

# Last, and not a scenario: the GUI quits on its own command. A clean exit is
# what writes an instrumented binary's coverage profile.
echo "── quit"
mfg command --timeout-ms 2000 quit >/dev/null 2>&1
exited=false
for _ in $(seq 1 40); do
    kill -0 "$GUI_PID" 2>/dev/null || { exited=true; break; }
    sleep 0.25
done
if $exited; then
    wait "$GUI_PID" 2>/dev/null
    GUI_PID=""
fi
assert_eq "quit: the GUI exits" true "$exited"

assert_summary
