#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
minimum=$(plutil -extract LSMinimumSystemVersion raw mac/Info.plist)
swift=(xcrun swiftc -O -target "$(uname -m)-apple-macosx$minimum")
mkdir -p target/release

if [[ ${1:-} == test ]]; then
    shift
    "${swift[@]}" mac/{Desktop,Input,Media}.swift mac/tests/main.swift -o target/lumen-mac-tests
    exec target/lumen-mac-tests "$@"
fi

export MACOSX_DEPLOYMENT_TARGET="$minimum"
cargo build -p lumen-client --release --locked
client=target/release/liblumen_client.a
app=target/release/Lumen.app
mkdir -p "$app/Contents/MacOS"
libraries=("$client")
if command -v pkg-config >/dev/null && pkg-config --exists opus; then
    libraries+=("$(pkg-config --variable=libdir opus)/libopus.a")
fi
"${swift[@]}" -import-objc-header mac/Lumen.h mac/*.swift "${libraries[@]}" \
    -o "$app/Contents/MacOS/Lumen"
cp mac/Info.plist "$app/Contents/"
codesign --force --sign "${SIGN_IDENTITY:--}" --timestamp=none "$app"
codesign --verify --strict "$app"
echo "$app"
