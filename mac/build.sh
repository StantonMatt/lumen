#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
minimum=$(plutil -extract LSMinimumSystemVersion raw mac/Info.plist)
swift=(xcrun swiftc -O -target "$(uname -m)-apple-macosx$minimum")
mkdir -p target/release

if [[ ${1:-} == test ]]; then
    shift
    "${swift[@]}" mac/{Apps,Colors,Desktop,HostApps,Input,Media,HostEncoder,Movement,Page,Permissions,Stuck}.swift mac/tests/main.swift -o target/lumen-mac-tests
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
echo "$app"
