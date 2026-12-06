#!/usr/bin/env bash
# Tests for the Windows driver's half of scripts/dev/lib/webview.mjs (doc
# "Testing the GUI end to end"): the keys as DevTools events, and the
# DevTools protocol against a fake endpoint. node's own test runner.
exec node --test "$(dirname "$0")/lib/cdp-keys.test.mjs" "$(dirname "$0")/lib/webview.test.mjs"
