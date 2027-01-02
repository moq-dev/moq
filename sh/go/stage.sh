#!/usr/bin/env bash
set -euo pipefail

# Stage the Go modules from THIS checkout: build moq-ffi for the host, run
# uniffi-bindgen-go, and assemble the ffi + wrapper modules with the wrapper
# wired to the local ffi and its lib modules by `replace`s.
#
# Progress goes to stderr. stdout is exactly two lines, the staged ffi module
# directory then the staged wrapper module directory, so a caller can `replace`
# its own module against them (and the ffi's lib/<goos>_<goarch> modules) and
# build Go code against these bindings.
#
# Usage:
#   sh/go/stage.sh [--output DIR]
#
# Optional:
#   --output DIR  stage parent (default: <workspace>/dist, gitignored)
#
# The generated bindings land in <DIR>/go-bindings. Set MOQ_FFI_PROFILE=release
# for an optimized cdylib.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GO_DIR="$(cd "$SCRIPT_DIR/../../go" && pwd)"
WORKSPACE_DIR="$(cd "$GO_DIR/.." && pwd)"

# c, cpp, kt, and go all consume the same default-feature moq-ffi build. Keep
# it in its own target directory, shared by those lanes and independent from
# Rust's target/.cargo-lock.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORKSPACE_DIR/target/ffi}"

STAGE_PARENT="$WORKSPACE_DIR/dist"

while [[ $# -gt 0 ]]; do
    case $1 in
        --output)
            STAGE_PARENT="$2"
            shift 2
            ;;
        -h | --help)
            grep '^#' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

# Absolute, because the paths below are printed for a caller in another
# directory and fed to `go mod edit -replace`, which resolves a relative target
# against the module being edited rather than the cwd.
mkdir -p "$STAGE_PARENT"
STAGE_PARENT=$(cd "$STAGE_PARENT" && pwd)

command -v go >/dev/null 2>&1 || {
    echo "go stage: no go on PATH" >&2
    exit 1
}
command -v cargo >/dev/null 2>&1 || {
    echo "go stage: no cargo on PATH" >&2
    exit 1
}
command -v uniffi-bindgen-go >/dev/null 2>&1 || {
    echo "go stage: uniffi-bindgen-go not on PATH" >&2
    echo "  install: cargo install uniffi-bindgen-go --git https://github.com/kixelated/uniffi-bindgen-go --rev v0.10.0-kixelated.3+v0.32.0 --locked" >&2
    exit 1
}

HOST_TARGET=$(rustc -vV | awk '/^host:/ {print $2}')
# Reject unsupported hosts before building, so a failed staging run cannot
# leave a large partial build behind.
case "$HOST_TARGET" in
    x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | aarch64-apple-darwin | x86_64-pc-windows-msvc | x86_64-pc-windows-gnu) ;;
    *)
        echo "go stage: unsupported host target $HOST_TARGET" >&2
        exit 1
        ;;
esac
# Debug by default. This is a compile-and-test gate, not a benchmark, and a
# release build of moq-ffi shares no artifacts with the debug ones `just ci` already produces, so it was a third full compile of the
# dependency tree (~5 min of CI on its own, plus a whole target/release tree on
# a runner that was already tight on disk). Set MOQ_FFI_PROFILE=release for an
# optimized cdylib; the shipped artifacts are built by rs/moq-ffi/build.sh,
# which is release regardless.
PROFILE="${MOQ_FFI_PROFILE:-debug}"
# Expanded as ${CARGO_PROFILE[@]+...} at the use sites: macOS ships bash 3.2,
# where expanding an empty array under `set -u` is an "unbound variable" error.
CARGO_PROFILE=()
[[ "$PROFILE" == "release" ]] && CARGO_PROFILE=(--release)

BUILD_TARGET="$HOST_TARGET"
[[ "$HOST_TARGET" == "x86_64-pc-windows-msvc" ]] && BUILD_TARGET=x86_64-pc-windows-gnu
echo "go stage: building moq-ffi for $BUILD_TARGET..." >&2
# The shared default build (.cargo/config.toml), whose `openh264` the tests rely on.
# Cargo resolves a relative CARGO_TARGET_DIR from the working directory, so the
# build and the metadata below both run in the workspace.
cd "$WORKSPACE_DIR"
BUILD_ARGS=()
[[ "$BUILD_TARGET" != "$HOST_TARGET" ]] && BUILD_ARGS+=(--target "$BUILD_TARGET")
if [[ "$BUILD_TARGET" != "$HOST_TARGET" ]] && command -v rustup >/dev/null 2>&1; then
    rustup target add "$BUILD_TARGET"
fi
if [[ "$BUILD_TARGET" == "x86_64-pc-windows-gnu" ]]; then
    if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
        MINGW_CC=x86_64-w64-mingw32-gcc
    elif [[ "$HOST_TARGET" == *-windows-* ]] && command -v gcc >/dev/null 2>&1; then
        MINGW_CC=gcc
    else
        echo "go stage: x86_64-pc-windows-gnu needs a MinGW gcc linker" >&2
        exit 1
    fi
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$MINGW_CC"
    export CC_x86_64_pc_windows_gnu="$MINGW_CC"
    export CXX_x86_64_pc_windows_gnu="${MINGW_CC/gcc/g++}"
fi
bash "$WORKSPACE_DIR/sh/build-ffi.sh" ${CARGO_PROFILE[@]+"${CARGO_PROFILE[@]}"} ${BUILD_ARGS[@]+"${BUILD_ARGS[@]}"} >&2

TARGET_BASE=$(cargo metadata --format-version 1 --manifest-path "$WORKSPACE_DIR/Cargo.toml" --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
ARTIFACT_DIR="$TARGET_BASE/$PROFILE"
[[ "$BUILD_TARGET" == "$HOST_TARGET" ]] || ARTIFACT_DIR="$TARGET_BASE/$BUILD_TARGET/$PROFILE"

case "$BUILD_TARGET" in
    *-apple-*)
        CDYLIB="$ARTIFACT_DIR/libmoq_ffi.dylib"
        STATICLIB="$ARTIFACT_DIR/libmoq_ffi.a"
        ;;
    x86_64-pc-windows-gnu)
        CDYLIB="$ARTIFACT_DIR/moq_ffi.dll"
        STATICLIB="$ARTIFACT_DIR/libmoq_ffi.a"
        ;;
    *-windows-*)
        CDYLIB="$ARTIFACT_DIR/moq_ffi.dll"
        STATICLIB="$ARTIFACT_DIR/moq_ffi.lib"
        ;;
    *)
        CDYLIB="$ARTIFACT_DIR/libmoq_ffi.so"
        STATICLIB="$ARTIFACT_DIR/libmoq_ffi.a"
        ;;
esac

[[ -f "$CDYLIB" ]] || {
    echo "go stage: cdylib not found at $CDYLIB" >&2
    exit 1
}
[[ -f "$STATICLIB" ]] || {
    echo "go stage: staticlib not found at $STATICLIB" >&2
    exit 1
}

STAGE_LIBS="$STAGE_PARENT/go-libs/$BUILD_TARGET"
STAGE_BINDINGS="$STAGE_PARENT/go-bindings"
STAGE_FFI="$STAGE_PARENT/go-ffi-pkg"
STAGE_WRAPPER="$STAGE_PARENT/go-wrapper-pkg"
rm -rf "$STAGE_LIBS" "$STAGE_BINDINGS" "$STAGE_FFI" "$STAGE_WRAPPER"
mkdir -p "$STAGE_LIBS" "$STAGE_BINDINGS"

# The packager reads this input and strips LTO from its own private copy.
ln -L "$STATICLIB" "$STAGE_LIBS/" 2>/dev/null || cp "$STATICLIB" "$STAGE_LIBS/"

echo "go stage: generating bindings..." >&2
uniffi-bindgen-go --library "$CDYLIB" --out-dir "$STAGE_BINDINGS" >&2

# Re-shape bindings dir to match package-ffi.sh's --bindings-dir expectation
# (which wants moq/ directly). Some uniffi-bindgen-go versions nest under
# uniffi/moq/; copy the whole dir so moq.h rides along with moq.go.
if [[ -d "$STAGE_BINDINGS/uniffi/moq" && ! -d "$STAGE_BINDINGS/moq" ]]; then
    cp -R "$STAGE_BINDINGS/uniffi/moq" "$STAGE_BINDINGS/moq"
fi

echo "go stage: assembling ffi module..." >&2
bash "$SCRIPT_DIR/package-ffi.sh" \
    --version "0.0.0-dev" \
    --source-dir "$GO_DIR/ffi" \
    --lib-dir "$STAGE_PARENT/go-libs" \
    --bindings-dir "$STAGE_BINDINGS" \
    --output "$STAGE_FFI" \
    --no-archive >&2
FFI_PKG="$STAGE_FFI/moq-ffi-0.0.0-dev-go"

echo "go stage: staging wrapper module..." >&2
# Run the real publish packager (so callers exercise the same assembly), then
# point it at the freshly-generated ffi via a local replace so the hand-written
# API builds against the exact bindings from this tree. Nothing is written into
# go/ffi or go/wrapper; this all lives under the stage dir.
WRAPPER_LINE=$(tr -d '[:space:]' <"$GO_DIR/wrapper/VERSION")
bash "$SCRIPT_DIR/package-wrapper.sh" \
    --line "$WRAPPER_LINE" \
    --ffi-version "0.0.0-dev" \
    --source-dir "$GO_DIR/wrapper" \
    --output "$STAGE_WRAPPER" \
    --skip-tidy \
    --no-archive >&2
WRAPPER_PKG="$STAGE_WRAPPER/moq-go-${WRAPPER_LINE}-wrapper"
# The ffi requires every platform's lib module, so each gets a replace in both
# staged modules (sh/go/audit.sh loads the ffi module on its own). Only the
# host's holds an archive, and build tags keep the others out of the build.
LIB_REPLACES=()
for lib in "$FFI_PKG"/lib/*/; do
    LIB_REPLACES+=(-replace="moq.dev/moq-ffi/lib/$(basename "$lib")=${lib%/}")
done
(cd "$FFI_PKG" && go mod edit "${LIB_REPLACES[@]}")
(cd "$WRAPPER_PKG" && go mod edit -replace="moq.dev/moq-ffi=$FFI_PKG" "${LIB_REPLACES[@]}")

printf '%s\n%s\n' "$FFI_PKG" "$WRAPPER_PKG"
