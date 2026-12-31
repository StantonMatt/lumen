#!/bin/bash
# build.sh [install|remove|test]: the Mac app in target/release. "install" puts it into Applications, also as an update, and
# opens it. "remove" takes it away again and leaves settings and pairings.
set -euo pipefail
cd "$(dirname "$0")/.."
installed=/Applications/Lumen.app
[ -w /Applications ] && [ ! -d "$HOME/Applications/Lumen.app" ] || installed=$HOME/Applications/Lumen.app

fail() { echo "$1" >&2; exit 1; }
value() { plutil -extract "$2" raw "$1/Contents/Info.plist" 2>/dev/null; }
own() { [ "$(value "$1" CFBundleIdentifier)" = org.lumen.client ] || fail "$1 isn't Lumen. Nothing has been changed."; }

running() { # Only the program of this copy, whichever way its path is written.
    local list
    list=$(ps -xo pid=,comm=) || fail "macOS doesn't list what is running. Nothing has been changed."
    while read -r pid program; do [[ ! $program -ef "$1/Contents/MacOS/Lumen" ]] || echo "$pid"; done <<< "$list"
}

stop() {
    local pid pids
    pids=$(running "$1") || exit 1
    for pid in $pids; do kill "$pid" 2>/dev/null || true; done
    for _ in {1..50}; do
        pids=$(running "$1") || exit 1
        [ -n "$pids" ] || return 0
        sleep 0.1
    done
    fail "Lumen is still running. Quit it first."
}

case "${1:-}" in
'' | test | install) ;;
remove)
    copies=()
    for copy in "$installed" "$PWD/target/release/Lumen.app"; do # The second may be the one that shares this Mac.
        [ -e "$copy" ] || continue
        own "$copy"
        [ "$(value "$copy" CFBundleShortVersionString)" != 0.1 ] ||
            fail "$copy is an older version. Turn off \"Control from my devices\" in it and quit it, then delete it."
        copies+=("$copy")
    done
    [ ${#copies[@]} != 0 ] || fail "Lumen isn't in Applications. If another copy shares this Mac, turn that off in its window."
    for copy in "${copies[@]}"; do
        stop "$copy"
        "$copy/Contents/MacOS/Lumen" --stop-sharing || fail "Sharing is still on, so nothing has been removed. Turn it off in Lumen first."
    done
    rm -rf "${copies[@]}"
    echo "Lumen is removed. These are still here:"
    echo "  its settings: ~/Library/Preferences/org.lumen.client.plist"
    echo "  its pairings: the items org.lumen.client in Keychain Access"
    echo "  its permissions: Accessibility and Screen Recording in System Settings, Privacy & Security"
    echo "Devices you controlled from here still allow this Mac. Remove it there."
    exit
    ;;
*)
    echo "Usage: mac/build.sh [install|remove|test]" >&2
    exit 1
    ;;
esac
minimum=$(plutil -extract LSMinimumSystemVersion raw mac/Info.plist)
swift=(xcrun swiftc -O -target "$(uname -m)-apple-macosx$minimum")
mkdir -p target/release

if [[ ${1:-} == test ]]; then
    shift
    "${swift[@]}" mac/{Apps,Colors,Desktop,HostApps,Input,Media,HostEncoder,Movement,Page,Permissions,Repairs,Stuck}.swift mac/tests/main.swift -o target/lumen-mac-tests
    exec target/lumen-mac-tests "$@"
fi

export MACOSX_DEPLOYMENT_TARGET="$minimum"
# Rust 1.95 can strip its compiler plugins so that macOS refuses to load them. They aren't part of the app.
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none
cargo build -p lumen-client --release --locked
client=target/release/liblumen_client.a
app=target/release/Lumen.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
libraries=("$client")
if command -v pkg-config >/dev/null && pkg-config --exists opus; then
    libraries+=("$(pkg-config --variable=libdir opus)/libopus.a")
fi
"${swift[@]}" -import-objc-header mac/Lumen.h mac/*.swift "${libraries[@]}" \
    -o "$app/Contents/MacOS/Lumen"
cp mac/{Lumen.icns,Assets.car,MenuBar*.png} "$app/Contents/Resources/"
cp mac/Info.plist "$app/Contents/"
# "About Lumen" shows the day of the version.
day=$(git log -1 --format=%cd --date=format:%Y.%-m.%-d 2>/dev/null || date +%Y.%-m.%-d)
plutil -replace CFBundleVersion -string "$day" "$app/Contents/Info.plist"
# Without the hardened runtime any program could run its code inside Lumen, with Lumen's permissions and Keychain items.
codesign --force --options runtime --sign "${SIGN_IDENTITY:--}" --timestamp=none "$app"
codesign --verify --strict "$app"
codesign -dv "$app" 2>&1 | grep -E 'flags=0x[[:xdigit:]]+\(([^,)]*,)*runtime[,)]' >/dev/null
if [[ ${1:-} != install ]]; then echo "$app"; exit; fi

[ ! -e "$installed" ] || own "$installed"
folder=$(dirname "$installed")
mkdir -p "$folder"
stage=$(mktemp -d "$folder/.lumen.XXXXXX")
finish() { # The old one comes back if the new one didn't get there.
    if [ ! -e "$installed" ] && [ -e "$stage/old" ]; then mv "$stage/old" "$installed" && open "$installed"; fi
    [ ! -e "$installed" ] && [ -e "$stage/old" ] || rm -rf "$stage"
}
trap finish EXIT
ditto "$app" "$stage/Lumen.app"
[ ! -e "$installed" ] || [ -n "${SIGN_IDENTITY:-}" ] ||
    echo "Built without SIGN_IDENTITY, so macOS asks for Lumen's permissions and Keychain items again."
held=$(pmset -g assertions) || fail "macOS doesn't say whether somebody is connected. Nothing has been installed."
[[ $held != *'"Lumen stream"'* ]] || fail "Somebody is connected. Nothing has been installed."
stop "$app" # Lumen used to be started from here.
if [ -e "$installed" ]; then
    stop "$installed"
    mv "$installed" "$stage/old"
fi
mv "$stage/Lumen.app" "$installed"
open "$installed"
