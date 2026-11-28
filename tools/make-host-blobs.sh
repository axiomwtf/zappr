#!/bin/sh
# Maintainer tool: regenerate the prebuilt host blobs in src/hosts/.
#
# `zap build` never compiles anything — it stamps the project archive
# onto host blobs that ship inside the zap binary. Producing those blobs
# is repo maintenance, done here with cargo (the toolchain that builds
# zap itself) plus llvm-mingw for the windows-gnu linker.
#
# Usage: tools/make-host-blobs.sh            (all three targets)
#        tools/make-host-blobs.sh linux      (just stamps the local binary)
#        tools/make-host-blobs.sh web
#        tools/make-host-blobs.sh windows
#
# Requirements:
#   - rustup target wasm32-wasip1 (for web)
#   - llvm-mingw unpacked at ~/.cache/zap/artifacts/mingw (for windows);
#     rustc's windows-gnu spec hardcodes -lgcc/-lgcc_eh, which llvm-mingw
#     does not ship, so this script synthesizes stub archives into the
#     sysroot once (libgcc.a seeded with libunwind's objects).
#   - the release zap binary (cargo build --release), used for stamping.
set -e
cd "$(dirname "$0")/.."
ZAP=target/release/zap
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}/zap/artifacts
MINGW=$CACHE/mingw

cargo build --release

want=${1:-all}

if [ "$want" = linux ] || [ "$want" = all ]; then
    "$ZAP" __hostblob linux "$ZAP"
    echo "blob: linux-x86_64"
fi

if [ "$want" = web ] || [ "$want" = all ]; then
    rustup target add wasm32-wasip1 >/dev/null
    RUSTFLAGS="-C panic=abort" cargo build --release --bin zap \
        --target wasm32-wasip1 --target-dir "$CACHE/zap-wasm-target"
    "$ZAP" __hostblob web "$CACHE/zap-wasm-target/wasm32-wasip1/release/zap.wasm"
    echo "blob: wasm32-wasip1"
fi

if [ "$want" = windows ] || [ "$want" = all ]; then
    GCC=$(find "$MINGW" -name x86_64-w64-mingw32-gcc | head -1)
    [ -n "$GCC" ] || { echo "llvm-mingw not found at $MINGW — unpack one from
https://github.com/mstorsjo/llvm-mingw/releases (ucrt ubuntu-22.04-x86_64)"; exit 1; }
    MROOT=$(dirname "$(dirname "$GCC")")
    LIBDIR="$MROOT/x86_64-w64-mingw32/lib"
    if [ ! -f "$LIBDIR/libgcc.a" ]; then
        echo "synthesizing libgcc stubs from libunwind.a"
        TMP=$CACHE/gccstub-tmp; rm -rf "$TMP"; mkdir -p "$TMP"
        (cd "$TMP" && ar x "$LIBDIR/libunwind.a")
        ar rcs "$LIBDIR/libgcc.a" "$TMP"/*.obj
        ar rcs "$LIBDIR/libgcc_eh.a"
        rm -rf "$TMP"
    fi
    RUSTFLAGS="-C panic=abort" PATH="$MROOT/bin:$PATH" \
        cargo build --release --bin zap \
        --target x86_64-pc-windows-gnu --target-dir "$CACHE/zap-host-target"
    "$ZAP" __hostblob windows "$CACHE/zap-host-target/x86_64-pc-windows-gnu/release/zap.exe"
    echo "blob: windows-gnu.exe"
fi

# The zap binary embeds the blobs via include_bytes! at compile time, so a
# binary built before stamping still carries the previous blobs. Rebuild
# once after stamping so the shipped binary embeds what was just stamped.
# Re-stamping is not needed: src/hosts is excluded from the fingerprint,
# so this converges after one rebuild.
if [ "$want" != linux ]; then
    touch src/codegen.rs
    cargo build --release
fi
