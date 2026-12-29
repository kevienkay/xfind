#!/bin/sh
# Build WingFind.app — a bundle someone can drag to /Applications.
#
# Why this exists: every instruction in README.md before this script started
# with `cargo build --release`. That is fine for the person who wrote the code
# and wrong for everyone else, and it is also the reason `login on` recorded a
# path inside `target/` — a directory `cargo clean` deletes, which left the
# login entry pointing at a binary that no longer existed. A bundle is a path
# that stays put.
#
# What it does, in order: build both binaries, lay out the bundle, write the
# Info.plist, sign it ad hoc, and zip it. Nothing here needs a certificate —
# an ad-hoc signature is enough to run locally, and it is the same signature
# Gatekeeper reports as "unidentified developer", which is honest.
#
#   scripts/bundle.sh              → target/WingFind.app and WingFind-0.1.0.zip
#   scripts/bundle.sh --no-zip     → just the .app
#   scripts/bundle.sh --no-build   → package what is already in target/release
#
# `--no-build` exists because the UI needs a nightly toolchain and a Metal
# compiler, and a release job that has already built both binaries should not
# build them twice to add a plist.
#
# After it runs, the two steps that are not the script's to do:
#
#   cp -R target/WingFind.app /Applications/
#   open /Applications/WingFind.app
#
# and, to start the window at login, once the app is where it will stay:
#
#   /Applications/WingFind.app/Contents/MacOS/fastfind login on
#
# The CLI is inside the bundle on purpose. `login on` finds `fastfind-ui` as a
# *sibling* of the binary that runs it, so the entry it writes names a path
# inside the bundle — one app, one location, nothing to keep in sync.

set -eu

cd "$(dirname "$0")/.."
ROOT=$(pwd)

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$VERSION" ] || { echo "cannot read the version from Cargo.toml" >&2; exit 1; }

BUNDLE_OUT=${FASTFIND_BUNDLE_OUT:-"$ROOT/target"}
APP="$BUNDLE_OUT/WingFind.app"
ZIP="$BUNDLE_OUT/WingFind-$VERSION.zip"
WANT_ZIP=1
WANT_BUILD=1
for arg in "$@"; do
    case "$arg" in
        --no-zip) WANT_ZIP=0 ;;
        --no-build) WANT_BUILD=0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

if [ "$(uname -s)" != "Darwin" ]; then
    echo "this script builds a macOS bundle; on Linux and Windows the binaries are the artifact" >&2
    exit 1
fi

if [ "$WANT_BUILD" = 1 ]; then
    echo "building $VERSION"
    # Both, always. A bundle with only the UI starts and then says "cannot find
    # the `fastfind` binary next to this app" — a failure that is much cheaper
    # to prevent than to diagnose.
    cargo build --release -p fastfind -p fastfind-ui
else
    echo "packaging what is in target/release"
    for b in fastfind fastfind-ui; do
        [ -x "target/release/$b" ] || {
            echo "target/release/$b is missing; run without --no-build" >&2
            exit 1
        }
    done
fi

echo "assembling $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/fastfind "$APP/Contents/MacOS/fastfind"
cp target/release/fastfind-ui "$APP/Contents/MacOS/fastfind-ui"
cp "$ROOT/assets/branding/wingfind.icns" "$APP/Contents/Resources/wingfind.icns"

# LSUIElement is what makes this a menu-bar app rather than a Dock app, and it
# matches what the window already does at runtime (Accessory activation
# policy). Saying it in the bundle as well matters at *launch*: without it the
# Dock icon appears for a moment on every login before the runtime policy is
# applied, which looks like a flicker bug and is one.
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>              <string>WingFind</string>
    <key>CFBundleDisplayName</key>       <string>WingFind</string>
    <key>CFBundleIconFile</key>          <string>wingfind.icns</string>
    <key>CFBundleIdentifier</key>        <string>dev.fastfind.app</string>
    <key>CFBundleExecutable</key>        <string>fastfind-ui</string>
    <key>CFBundlePackageType</key>       <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key> <string>6.0</string>
    <key>CFBundleShortVersionString</key> <string>$VERSION</string>
    <key>CFBundleVersion</key>           <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>    <string>11.0</string>
    <key>LSUIElement</key>               <true/>
    <key>NSHighResolutionCapable</key>   <true/>
</dict>
</plist>
PLIST

plutil -lint "$APP/Contents/Info.plist" >/dev/null

# Ad hoc, and it has to happen *after* the last file is written: a signature
# covers the bundle's contents, and copying a binary in afterwards invalidates
# it. `--deep` because both executables are ours and both should be signed.
echo "signing"
codesign --force --deep --sign - "$APP"

if [ "$WANT_ZIP" = 1 ]; then
    echo "zipping $ZIP"
    # `ditto`, not `zip`: it preserves the resource forks and the signature.
    # A zip made with `zip -r` produces a bundle whose signature no longer
    # verifies, which is a confusing way to fail.
    rm -f "$ZIP"
    ditto -c -k --keepParent "$APP" "$ZIP"
fi

echo
echo "built  $APP"
[ "$WANT_ZIP" = 1 ] && echo "zipped $ZIP"
echo
echo "next:"
echo "  cp -R '$APP' /Applications/"
echo "  open /Applications/WingFind.app"
echo "  /Applications/WingFind.app/Contents/MacOS/fastfind login on   # start at login"
