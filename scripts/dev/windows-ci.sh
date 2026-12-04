#!/usr/bin/env bash
# The Windows CI: scripts/dev/port-ci.sh --os windows (its --help says the rest).
exec bash "$(dirname "$0")/port-ci.sh" --os windows "$@"
