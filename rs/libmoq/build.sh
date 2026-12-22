#!/usr/bin/env bash
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../../sh/jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../../sh/jq.sh"

# Build and package libmoq for release.
# Usage: ./build.sh [--target TARGET] [--version VERSION] [--output DIR]
#
# Examples:
#   ./build.sh                                    # Build for host, detect version from Cargo.toml
#   ./build.sh --target aarch64-apple-darwin      # Native build (run on matching runner)
#
# On Linux and macOS this builds via `nix build .#libmoq` for reproducibility.
# Windows targets fall back to a direct cargo build because Nix isn't
# practical to install on the Windows GitHub runner image.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
WORKSPACE_DIR="$(cd "$RS_DIR/.." && pwd)"

TARGET=""
VERSION=""
OUTPUT_DIR="dist"

while [[ $# -gt 0 ]]; do
    case $1 in
        --target)
            TARGET="$2"
            shift 2
            ;;
        --version)
            VERSION="$2"
            shift 2
            ;;
        --output)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        -h | --help)
            echo "Usage: $0 [--target TARGET] [--version VERSION] [--output DIR]"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

if [[ -z "$VERSION" ]]; then
    VERSION=$(grep '^version' "$SCRIPT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/')
    echo "Detected version: $VERSION"
fi

if [[ -z "$TARGET" ]]; then
    TARGET=$(rustc -vV | grep host | cut -d' ' -f2)
    echo "Detected target: $TARGET"
fi

NAME="moq-${VERSION}-${TARGET}"
PACKAGE_DIR="$OUTPUT_DIR/$NAME"

echo "Packaging $NAME..."
rm -rf "$PACKAGE_DIR"
mkdir -p "$PACKAGE_DIR/include" "$PACKAGE_DIR/lib"

if [[ "$TARGET" == *"-windows-"* ]]; then
    echo "Building libmoq for $TARGET via cargo (Windows path)..."
    BUILD_LOG="$(mktemp)"
    trap 'rm -f "$BUILD_LOG"' EXIT
    # Releases carry the OpenH264 software fallback; nix/overlay.nix selects it
    # for the other platforms.
    cargo build --locked --release --package libmoq --features openh264 --target "$TARGET" \
        --manifest-path "$WORKSPACE_DIR/Cargo.toml" --message-format=json-render-diagnostics >"$BUILD_LOG"

    TARGET_DIR="$WORKSPACE_DIR/target/$TARGET/release"
    LIB_FILE="moq.lib"
    cp "$TARGET_DIR/$LIB_FILE" "$PACKAGE_DIR/lib/"
    # build.rs writes the header into its OUT_DIR, which only cargo's JSON names.
    GEN_DIR=$(jq --binary -r 'select(.reason == "build-script-executed") | select(.package_id | test("/libmoq#")) | .out_dir | gsub("\\\\"; "/")' "$BUILD_LOG" | tail -1)
    cp "$GEN_DIR/include/moq.h" "$PACKAGE_DIR/include/"

    # Generate CMake config files from templates (no pkg-config on Windows).
    mkdir -p "$PACKAGE_DIR/lib/cmake/moq"

    # The native libraries an external linker must pass alongside moq.lib,
    # quoted the way rs/libmoq/CMakeLists.txt and nix/overlay.nix format them.
    # Windows entries are all plain library names; `framework:` is Apple-only.
    NATIVE_LIBS_QUOTED=$(awk 'NF && $1 !~ /^#/ { printf "%s\"%s\"", sep, $1; sep = " " }' \
        "$SCRIPT_DIR/native-libs/windows.txt")

    sed -e "s|@LIB_FILE@|${LIB_FILE}|g" \
        -e "s|@VERSION@|${VERSION}|g" \
        -e "s|@MOQ_NATIVE_LIBS_QUOTED@|${NATIVE_LIBS_QUOTED}|g" \
        "$SCRIPT_DIR/cmake/moq-config.cmake.in" >"$PACKAGE_DIR/lib/cmake/moq/moq-config.cmake"
    sed -e "s|@VERSION@|${VERSION}|g" \
        "$SCRIPT_DIR/cmake/moq-config-version.cmake.in" >"$PACKAGE_DIR/lib/cmake/moq/moq-config-version.cmake"
else
    # Release builds must match the host. A mismatch would silently mislabel
    # the archive, so reject it before building.
    HOST_TARGET=$(rustc -vV | grep host | cut -d' ' -f2)
    if [[ "$TARGET" != "$HOST_TARGET" ]]; then
        echo "Error: unsupported cross ($HOST_TARGET -> $TARGET); refusing to mislabel the archive." >&2
        exit 1
    fi

    echo "Building libmoq for $TARGET via nix..."
    BUILD_TMP="$(mktemp -d)"
    trap 'rm -rf "$BUILD_TMP"' EXIT
    RESULT_LINK="$BUILD_TMP/result"
    nix build "$WORKSPACE_DIR#libmoq" --out-link "$RESULT_LINK"

    # The derivation lays out everything under $out/{lib,include}; copy it
    # verbatim so the release tarball matches what nix produced.
    cp -RL "$RESULT_LINK/lib/." "$PACKAGE_DIR/lib/"
    cp -RL "$RESULT_LINK/include/." "$PACKAGE_DIR/include/"
    chmod -R u+w "$PACKAGE_DIR"
fi

# A placeholder added to cmake/*.cmake.in but not to every substituter (the seds
# above, nix/overlay.nix) ships a config whose find_package(moq) hands the linker
# a literal `@FOO@`, and the only thing that notices is a downstream build. Both
# paths land the config here, so check them both.
for cmake_file in moq-config.cmake moq-config-version.cmake; do
    CMAKE_CONFIG="$PACKAGE_DIR/lib/cmake/moq/$cmake_file"
    if [[ ! -f "$CMAKE_CONFIG" ]]; then
        echo "Error: $CMAKE_CONFIG missing from the package" >&2
        exit 1
    fi
    if grep -nE '@[A-Z_]+@' "$CMAKE_CONFIG"; then
        echo "Error: unsubstituted placeholder in $CMAKE_CONFIG (see above)" >&2
        exit 1
    fi
done

# The workspace's dual license, plus the notices of the third-party code libmoq
# links, which binary redistributions must carry: nix installs its build's.
for license in LICENSE-MIT LICENSE-APACHE; do
    cp "$WORKSPACE_DIR/$license" "$PACKAGE_DIR/$license"
done
if [[ "$TARGET" == *"-windows-"* ]]; then
    "$WORKSPACE_DIR/sh/notices.sh" generate --crate libmoq --features openh264 --target "$TARGET" \
        --output "$PACKAGE_DIR/THIRD-PARTY-NOTICES"
else
    cp "$RESULT_LINK/share/doc/libmoq/THIRD-PARTY-NOTICES" "$PACKAGE_DIR/THIRD-PARTY-NOTICES"
fi

# Create archive
cd "$OUTPUT_DIR"
if [[ "$TARGET" == *"-windows-"* ]]; then
    ARCHIVE="$NAME.zip"
    if command -v 7z &>/dev/null; then
        7z a "$ARCHIVE" "$NAME"
    elif command -v zip &>/dev/null; then
        zip -r "$ARCHIVE" "$NAME"
    else
        echo "Error: Neither 7z nor zip found" >&2
        exit 1
    fi
else
    ARCHIVE="$NAME.tar.gz"
    tar -czvf "$ARCHIVE" "$NAME"
fi

rm -rf "$NAME"

echo ""
echo "Created: $OUTPUT_DIR/$ARCHIVE"
echo "$ARCHIVE"
