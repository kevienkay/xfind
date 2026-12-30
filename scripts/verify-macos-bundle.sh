#!/bin/sh
# Verify a built macOS pre-release package without touching the real install.
#
#   scripts/verify-macos-bundle.sh [target/WingFind-<version>.zip]
#
# Four checks, each in a throwaway HOME and Applications folder:
#
#   1. package   the zip round-trips through ditto with the ad-hoc signature,
#                Info.plist and both binaries intact. Run document acceptance
#                against the extracted CLI, including its parser subprocess.
#   2. fresh     copying the app in, indexing a fixture through the bundled CLI,
#                starting the bundled UI, and searching through the daemon the
#                UI started from inside the bundle
#   3. upgrade   replacing the app with a fresh extraction leaves config and
#                index byte-for-byte unchanged, and the new copy still serves
#                the same search with the saved settings
#   4. uninstall removing the app and ~/.fastfind leaves nothing behind
#
# Needs an unlocked graphical session for the UI launch. It never writes to the
# real HOME, ~/.fastfind, /Applications or launchd: loading a login item is not
# exercised here because its launchd label (dev.fastfind.agent) is shared with
# an installed app; the entry file itself is checked through `login status`.
#
# See docs/RELEASE-PACKAGING.md for the recorded run and for Windows/Linux.
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
ZIP=${1:-"$ROOT/target/WingFind-$VERSION.zip"}
[ -f "$ZIP" ] || { echo "missing $ZIP — run ./scripts/bundle.sh first" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/ff-bundle-verify.XXXXXX")
HOME_DIR="$WORK/home"
APPLICATIONS="$WORK/Applications"
APP="$APPLICATIONS/WingFind.app"
DB="$HOME_DIR/.fastfind"
UI_PID=""

cleanup() {
    [ -n "$UI_PID" ] && kill "$UI_PID" 2>/dev/null || true
    pkill -f "fastfind serve --db $DB" 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }
cli() {
    env -u FASTFIND_DB -u FASTFIND_CONFIG HOME="$HOME_DIR" \
        "$APP/Contents/MacOS/fastfind" "$@"
}
start_ui() {
    env -u FASTFIND_DB -u FASTFIND_CONFIG HOME="$HOME_DIR" \
        "$APP/Contents/MacOS/fastfind-ui" --db "$DB" \
        --hotkey ctrl+alt+shift+f12 >"$WORK/ui.log" 2>&1 &
    UI_PID=$!
}
stop_ui() {
    [ -n "$UI_PID" ] && kill "$UI_PID" 2>/dev/null || true
    UI_PID=""
    # The daemon outlives the window on purpose; stop the one this run started.
    i=0
    while pgrep -f "fastfind serve --db $DB" >/dev/null 2>&1 && [ "$i" -lt 20 ]; do
        pkill -f "fastfind serve --db $DB" 2>/dev/null || true
        i=$((i + 1))
        sleep 0.1
    done
}
wait_for_search() {
    i=0
    while [ "$i" -lt 60 ]; do
        if pgrep -f "fastfind serve --db $DB" >/dev/null 2>&1 &&
            cli search report --json 2>/dev/null | grep -q 'report-alpha.txt'; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.25
    done
    return 1
}

mkdir -p "$HOME_DIR/Documents" "$APPLICATIONS"
printf 'first report\n' >"$HOME_DIR/Documents/report-alpha.txt"
printf 'second report\n' >"$HOME_DIR/Documents/report-beta.txt"
printf 'notes without the word\n' >"$HOME_DIR/Documents/notes.txt"

# ---------------------------------------------------------------- 1. package --
echo "== 1. package =="
mkdir -p "$WORK/unpack"
ditto -x -k "$ZIP" "$WORK/unpack"
APP="$WORK/unpack/WingFind.app"
[ -d "$APP" ] || fail "zip did not extract WingFind.app"
[ -x "$APP/Contents/MacOS/fastfind" ] || fail "fastfind missing from bundle"
[ -x "$APP/Contents/MacOS/fastfind-ui" ] || fail "fastfind-ui missing from bundle"
plutil -lint "$APP/Contents/Info.plist" >/dev/null || fail "Info.plist does not lint"
[ "$(plutil -extract CFBundleDisplayName raw "$APP/Contents/Info.plist")" = "WingFind" ] ||
    fail "wrong application name"
[ "$(plutil -extract CFBundleIconFile raw "$APP/Contents/Info.plist")" = "wingfind.icns" ] &&
    cmp -s "$ROOT/assets/branding/wingfind.icns" "$APP/Contents/Resources/wingfind.icns" ||
    fail "missing or incorrect WingFind icon"
[ "$(plutil -extract CFBundleShortVersionString raw "$APP/Contents/Info.plist")" = "$VERSION" ] ||
    fail "bundle version does not match Cargo.toml ($VERSION)"
[ "$(plutil -extract CFBundleExecutable raw "$APP/Contents/Info.plist")" = "fastfind-ui" ] ||
    fail "CFBundleExecutable is not fastfind-ui"
[ "$(plutil -extract LSUIElement raw "$APP/Contents/Info.plist")" = "false" ] ||
    fail "LSUIElement must be false to keep the Dock entry"
codesign --verify --deep --strict "$APP" 2>/dev/null ||
    fail "signature does not verify after the zip round-trip"
ok "zip extracts, plist matches $VERSION, ad-hoc signature verifies"
env -u FASTFIND_DB -u FASTFIND_CONFIG HOME="$HOME_DIR" \
    python3 "$ROOT/scripts/verify-documents.py" --cli "$APP/Contents/MacOS/fastfind" --quality
ok "bundled CLI passes document search and saved query checks"

# ----------------------------------------------------------- 2. fresh install --
echo "== 2. fresh install, first index, UI launch =="
cp -R "$APP" "$APPLICATIONS/WingFind.app"
APP="$APPLICATIONS/WingFind.app"
cli index "$HOME_DIR" >"$WORK/index.log" 2>&1 || {
    cat "$WORK/index.log" >&2
    fail "first index failed"
}
[ -f "$(find "$DB" -name snapshot.bin | head -1)" ] || fail "no snapshot after first index"
cli search report --json | grep -q 'report-alpha.txt' || fail "search did not find the fixture"
ok "bundled CLI built the first index and finds report-alpha.txt"

start_ui
wait_for_search || {
    cat "$WORK/ui.log" >&2
    fail "bundled UI did not start the daemon and answer a search"
}
kill -0 "$UI_PID" 2>/dev/null || fail "bundled UI exited after starting"
ok "bundled UI started the daemon from Contents/MacOS and search answers through it"
stop_ui

# ------------------------------------------------------------------ 3. upgrade --
echo "== 3. upgrade keeps config and index =="
cli config theme dark >/dev/null
cli config language en >/dev/null
cli config exclude "$HOME_DIR/Documents/ignored" >/dev/null
cli config | grep -q 'theme = dark' || fail "theme setting was not written"
SNAPSHOT=$(find "$DB" -name snapshot.bin | head -1)
BEFORE=$(shasum -a 256 "$DB/config" "$SNAPSHOT")

rm -rf "$APPLICATIONS/WingFind.app"
mkdir -p "$WORK/unpack2"
ditto -x -k "$ZIP" "$WORK/unpack2"
cp -R "$WORK/unpack2/WingFind.app" "$APPLICATIONS/WingFind.app"
APP="$APPLICATIONS/WingFind.app"

AFTER=$(shasum -a 256 "$DB/config" "$SNAPSHOT")
[ "$BEFORE" = "$AFTER" ] || fail "replacing the app changed config or index"
cli config | grep -q 'theme = dark' || fail "theme setting was lost"
cli config | grep -q 'exclude = .*Documents/ignored' || fail "exclude setting was lost"
start_ui
wait_for_search || {
    cat "$WORK/ui.log" >&2
    fail "upgraded app did not serve the existing index"
}
ok "fresh extraction kept config and snapshot hashes; search works with saved settings"
stop_ui

# ---------------------------------------------------------------- 4. uninstall --
echo "== 4. uninstall =="
if cli login status >"$WORK/login.log" 2>&1; then
    fail "login item unexpectedly reported installed"
fi
[ ! -e "$HOME_DIR/Library/LaunchAgents/dev.fastfind.agent.plist" ] ||
    fail "isolated HOME unexpectedly has a login item"
rm -rf "$APPLICATIONS/WingFind.app" "$DB"
[ ! -e "$APPLICATIONS/WingFind.app" ] || fail "app is still present after uninstall"
[ ! -e "$DB" ] || fail "~/.fastfind is still present after uninstall"
[ ! -e "$HOME_DIR/Library/LaunchAgents/dev.fastfind.agent.plist" ] ||
    fail "login item left behind"
ok "removing the app and ~/.fastfind leaves no app files or login item"

echo
echo "all checks passed for $ZIP (WingFind $VERSION)"
