# shellcheck shell=bash
# Its variables are read by the script that sources it.
# shellcheck disable=SC2034
# The platform half of scripts/dev/gui-e2e.sh (doc "Testing the GUI end to
# end"): how the GUI is started, how keys are pressed and the mouse moved in
# it, how its page is read. The scenarios are the same on every platform and
# call only what is below; a driver is chosen by `driver_use`.
#
#   driver_use <linux|windows>     pick the driver (gui-e2e.sh: by uname)
#   driver_display                 a display of the run's own, if the platform
#                                  has one (Linux: Xvfb); sets DRIVER_PRIVATE
#   driver_start_gui <log> <cmd…>  starts the GUI, its page reachable by
#                                  `webview`; sets GUI_PID
#   driver_attach                  once the GUI answers: finds what keys go
#                                  to; sets KEYBOARD (true when keys can be pressed)
#   driver_stop                    what driver_display started
#   driver_config_root             the installed configuration the run copies
#                                  (as core::config::config_root finds it)
#
#   keys <key…>                    presses keys, xdotool's names (colon,
#                                  Return, ctrl+p, shift+Tab, alt+Down)
#   typed <text>                   types text
#   drag <x1> <y1> <x2> <y2>       the left button pressed at one point of
#                                  the page and released at the other
#   right_click_at <x> <y>         the right button clicked there
#   webview <action> <args…>       scripts/dev/lib/webview.mjs against the
#                                  GUI's page: read, click by selector
#
#   DRIVER_KEYS_NEED, DRIVER_PAGE_NEED   what a SKIP says is missing
#
# Coordinates are the page's, as `webview bounds` gives them.
#
# Linux: Xvfb, a private display whose keymap is US and where nothing else
# listens, keys and the mouse by xdotool, and only there — on the user's
# display they would type into whatever the user is doing; the page through
# WebKit's remote inspector (WEBKIT_INSPECTOR_HTTP_SERVER).
#
# Windows: WebView2's DevTools protocol (--remote-debugging-port, through
# WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS) does all of it: keys and the mouse
# are input events dispatched to the page itself, never the system's, so they
# reach nothing else even on the user's desktop. The window shows there: no
# private display.

DRIVER=""
DRIVER_PRIVATE=false
KEYBOARD=false
GUI_PID=""
_DRIVER_XVFB=""
_DRIVER_WIN=""
_DRIVER_PORT=""

# free_port — a loopback port nothing listens on, as the system gives it.
free_port() {
    node -e 'const s=require("net").createServer();s.listen(0,"127.0.0.1",()=>{console.log(s.address().port);s.close()})'
}

driver_use() {
    case $1 in
        linux)
            DRIVER_KEYS_NEED="Xvfb and xdotool (keys are only pressed on a private display), and node and the WebKit inspector (to know when a key has acted)"
            DRIVER_PAGE_NEED="node and the WebKit inspector (clicks go through it)" ;;
        windows)
            DRIVER_KEYS_NEED="node and WebView2's DevTools port (keys are dispatched through it)"
            DRIVER_PAGE_NEED="node and WebView2's DevTools port (clicks go through it)" ;;
        *) echo "gui-driver: no driver '$1' (linux, windows)" >&2; return 2 ;;
    esac
    DRIVER=$1
    _DRIVER_PORT=$(free_port)
}

driver_display() { "_driver_${DRIVER}_display"; }
driver_start_gui() { "_driver_${DRIVER}_start_gui" "$@"; }
driver_attach() { "_driver_${DRIVER}_attach"; }
driver_stop() {
    [ -n "$_DRIVER_XVFB" ] && kill "$_DRIVER_XVFB" 2>/dev/null && wait "$_DRIVER_XVFB" 2>/dev/null
    _DRIVER_XVFB=""
    return 0
}
driver_config_root() {
    if [ -n "${XDG_CONFIG_HOME:-}" ]; then
        echo "$XDG_CONFIG_HOME/metafolder"
    elif [ "$DRIVER" = windows ]; then
        echo "$(cygpath -u "$APPDATA")/metafolder"
    else
        echo "$HOME/.config/metafolder"
    fi
}
keys() { "_driver_${DRIVER}_keys" "$@"; }
typed() { "_driver_${DRIVER}_typed" "$1"; }
drag() { "_driver_${DRIVER}_drag" "$@"; }
right_click_at() { "_driver_${DRIVER}_right_click_at" "$@"; }

_DRIVER_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
webview() {
    local protocol=webkit
    [ "$DRIVER" = windows ] && protocol=cdp
    node "$_DRIVER_HERE/webview.mjs" --protocol "$protocol" "127.0.0.1:$_DRIVER_PORT" "$@"
}

# ── Linux ────────────────────────────────────────────────────────────────────

# The private X server: a free display number of its own choosing (-displayfd),
# a US keymap, nothing else on it. The GUI is told to use X even under Wayland.
_driver_linux_display() {
    command -v Xvfb >/dev/null || return 0
    Xvfb -displayfd 1 -screen 0 1280x800x24 -nolisten tcp \
        >"$WORK/xvfb.display" 2>"$WORK/xvfb.log" &
    _DRIVER_XVFB=$!
    local _
    for _ in $(seq 1 40); do
        [ -s "$WORK/xvfb.display" ] && break
        sleep 0.25
    done
    [ -s "$WORK/xvfb.display" ] || { echo "error: Xvfb did not start: $(tail -n 3 "$WORK/xvfb.log")" >&2; return 1; }
    DISPLAY=":$(head -n 1 "$WORK/xvfb.display")"
    export DISPLAY GDK_BACKEND=x11
    unset WAYLAND_DISPLAY
    DRIVER_PRIVATE=true
}

_driver_linux_start_gui() {
    local log=$1
    shift
    WEBKIT_INSPECTOR_HTTP_SERVER="127.0.0.1:$_DRIVER_PORT" "$@" >"$log" 2>&1 &
    GUI_PID=$!
}

# The window keys go to: the GUI's one visible window, on the private display only.
_driver_linux_attach() {
    KEYBOARD=false
    $DRIVER_PRIVATE && command -v xdotool >/dev/null || return 0
    _DRIVER_WIN=$(xdotool search --onlyvisible --pid "$GUI_PID" 2>/dev/null | head -n 1)
    [ -n "$_DRIVER_WIN" ] && KEYBOARD=true
    return 0
}

_driver_linux_keys() { xdotool windowfocus --sync "$_DRIVER_WIN" key --delay 30 "$@"; }
_driver_linux_typed() { xdotool windowfocus --sync "$_DRIVER_WIN" type --delay 30 -- "$1"; }
_driver_linux_drag() {
    xdotool mousemove --window "$_DRIVER_WIN" "$1" "$2" mousedown 1 \
        mousemove --window "$_DRIVER_WIN" "$3" "$4" mouseup 1
}
_driver_linux_right_click_at() { xdotool mousemove --window "$_DRIVER_WIN" "$1" "$2" click 3; }

# ── Windows ──────────────────────────────────────────────────────────────────

_driver_windows_display() { :; }

# WebView2 reads its browser's extra arguments from the environment; its
# profile is the run's own, not the installed GUI's.
_driver_windows_start_gui() {
    local log=$1
    shift
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=$_DRIVER_PORT" \
        WEBVIEW2_USER_DATA_FOLDER="$(cygpath -w "$WORK/webview2")" "$@" >"$log" 2>&1 &
    GUI_PID=$!
}

_driver_windows_attach() {
    KEYBOARD=false
    webview ready >/dev/null 2>&1 && KEYBOARD=true
    return 0
}

_driver_windows_keys() { webview key "$@" >/dev/null; }
_driver_windows_typed() { webview type "$1" >/dev/null; }
_driver_windows_drag() { webview drag "$@" >/dev/null; }
_driver_windows_right_click_at() { webview right-click "$@" >/dev/null; }
