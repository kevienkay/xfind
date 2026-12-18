#!/bin/sh
# Pass --ui-smoke only from a graphical session (CI supplies Xvfb).
set -eu
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec python3 "$SCRIPT_DIR/verify-desktop.py" "$@"
