#!/usr/bin/env bash
set -euo pipefail
export CMAKE_POLICY_VERSION_MINIMUM=3.5 OPUS_STATIC=1 OPUS_NO_PKG=1
export ANDROID_NDK="${ANDROID_NDK_HOME:?}"
bin="$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
export PATH="$bin:$PATH"
for target in "$@"; do
  key=${target//-/_}
  cc="$bin/${target}35-clang"
  export "CC_$key=$cc" "CXX_$key=$cc++" "AR_$key=$bin/llvm-ar"
  export "CARGO_TARGET_${key^^}_LINKER=$cc"
  export BINDGEN_EXTRA_CLANG_ARGS="--sysroot=$bin/../sysroot --target=${target}35"
  cargo build -p lumen-client --lib --locked --release --target "$target"
  out="${CARGO_TARGET_DIR:-target}/$target/release"
  "$cc" -Wall -Werror -fPIC -shared -Wl,--no-undefined -Wl,-z,max-page-size=16384 \
    client/tests/android.c "$out/liblumen_client.a" -ldl -llog -lm -landroid -o "$out/contract.so"
done
