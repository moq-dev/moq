#!/usr/bin/env bash
set -euo pipefail

# Build the moq C package for the host and archive it for release.
# Usage: ./build.sh [--target TARGET] [--output DIR] [--ffi-dir DIR]
#
# The archive holds what `cmake --install` lays out: the compiled C API, the moq-ffi staticlib,
# the headers, the CMake package, moq-c.pc, MIGRATE.md, and the license notices. Needs cargo, cmake, a C and C++
# compiler, and uniffi-bindgen-cpp on PATH. The version is c/moq/VERSION.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

TARGET=""
OUTPUT_DIR="dist"
FFI_DIR=""

while [[ $# -gt 0 ]]; do
    case $1 in
        --target)
            TARGET="$2"
            shift 2
            ;;
        --ffi-dir)
            FFI_DIR="$(cd "$2" && pwd)"
            shift 2
            ;;
        --output)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        -h | --help)
            echo "Usage: $0 [--target TARGET] [--output DIR] [--ffi-dir DIR]"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

VERSION=$(tr -d '[:space:]' <"$SCRIPT_DIR/VERSION")
HOST_TARGET=$(rustc -vV | sed -n 's/^host: //p')
TARGET="${TARGET:-$HOST_TARGET}"

# CMake builds for the host. A mismatch would silently mislabel the archive.
if [[ "$TARGET" != "$HOST_TARGET" ]]; then
    echo "Error: unsupported cross ($HOST_TARGET -> $TARGET); refusing to mislabel the archive." >&2
    exit 1
fi

NAME="moq-c-${VERSION}-${TARGET}"
mkdir -p "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
PACKAGE_DIR="$OUTPUT_DIR/$NAME"
BUILD_DIR="$SCRIPT_DIR/build/release"

# The C++ package's pin selects the same default-feature input for both packages.
if [[ -z "$FFI_DIR" ]] && sed '/^[[:space:]]*#/d; /^[[:space:]]*$/d' "$SCRIPT_DIR/../../cpp/moq/FFI_VERSION" | grep -q .; then
    FFI_DIR="$BUILD_DIR/ffi"
    rm -rf "$FFI_DIR"
    python3 "$SCRIPT_DIR/../../sh/cpp/ffi.py" fetch --target "$TARGET" --output "$FFI_DIR"
fi

echo "Packaging $NAME..."
rm -rf "$PACKAGE_DIR"
# lib/, not the lib64/ GNUInstallDirs picks on some hosts, so every archive has one layout.
cmake -S "$SCRIPT_DIR" -B "$BUILD_DIR" -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_LIBDIR=lib -DMOQ_FFI_DIR="$FFI_DIR"
cmake --build "$BUILD_DIR" --config Release
cmake --install "$BUILD_DIR" --config Release --prefix "$PACKAGE_DIR"

# The workspace's dual license, plus the notices of the third-party code the moq-ffi
# staticlib links, which binary redistributions must carry: the prebuilt input's own
# when one is linked, else those of this tree's `cargo build-ffi` (its `openh264`).
for license in LICENSE-MIT LICENSE-APACHE; do
    cp "$SCRIPT_DIR/../../$license" "$PACKAGE_DIR/$license"
done
if [[ -n "$FFI_DIR" ]]; then
    python3 "$SCRIPT_DIR/../../sh/cpp/ffi.py" notices --directory "$FFI_DIR" --output "$PACKAGE_DIR/THIRD-PARTY-NOTICES"
else
    python3 "$SCRIPT_DIR/../../sh/notices.py" generate --crate moq-ffi --features openh264 --target "$TARGET" \
        --output "$PACKAGE_DIR/THIRD-PARTY-NOTICES"
fi

# A placeholder the configure step missed would reach a consumer's linker as a literal.
# Comments are skipped: configure_package_config_file names @PACKAGE_INIT@ in one.
if grep -rnE '^[^#]*@[A-Z_]+@' "$PACKAGE_DIR/lib/cmake" "$PACKAGE_DIR/lib/pkgconfig"; then
    echo "Error: unsubstituted placeholder in the package config (see above)" >&2
    exit 1
fi

cd "$OUTPUT_DIR"
if [[ "$TARGET" == *"-windows-"* ]]; then
    ARCHIVE="$NAME.zip"
    if command -v 7z &>/dev/null; then
        7z a "$ARCHIVE" "$NAME"
    else
        zip -r "$ARCHIVE" "$NAME"
    fi
else
    ARCHIVE="$NAME.tar.gz"
    tar -czf "$ARCHIVE" "$NAME"
fi
rm -rf "$NAME"

echo "Created: $OUTPUT_DIR/$ARCHIVE"
