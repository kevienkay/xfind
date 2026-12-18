#!/bin/bash
# Called inside dbus-run-session and xvfb-run, on an ephemeral CI runner.
set -euo pipefail
export XDG_SESSION_TYPE=x11
export LIBGL_ALWAYS_SOFTWARE=1
export XDG_RUNTIME_DIR="${RUNNER_TEMP:?}/fastfind-xdg"
mkdir -p "$XDG_RUNTIME_DIR" target/desktop-display
chmod 700 "$XDG_RUNTIME_DIR"
ICD=$(find /usr/share/vulkan/icd.d -name 'lvp*.json' -print -quit)
test -n "$ICD"
export VK_ICD_FILENAMES="$ICD"
vulkaninfo --summary >target/desktop-display/vulkan.txt 2>&1
openbox >target/desktop-display/window-manager.log 2>&1 &
WM_PID=$!
trap 'kill "$WM_PID" 2>/dev/null || true' EXIT
./scripts/verify-linux-desktop.sh --bin-dir target/release --out target/desktop-acceptance --ui-smoke
