#!/usr/bin/env bash
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../../sh/jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../../sh/jq.sh"

# Build and package moq-ffi native libraries for release.
# Usage: ./build.sh [--target TARGET] [--version VERSION] [--output DIR] [--bindings-only [--library PATH]]
#
# Examples:
#   ./build.sh                                    # Build for host, detect version from Cargo.toml
#   ./build.sh --target aarch64-apple-darwin      # Cross-compile for Apple Silicon
#   ./build.sh --target aarch64-linux-android     # Cross-compile for Android (requires cargo-ndk)
#   ./build.sh --bindings-only --output dist      # Build for host and generate bindings only

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
WORKSPACE_DIR="$(cd "$RS_DIR/.." && pwd)"

# Resolve cargo target directory (respects CARGO_TARGET_DIR, .cargo/config, etc.)
TARGET_BASE_DIR=$(cargo metadata --format-version 1 --manifest-path "$WORKSPACE_DIR/Cargo.toml" --no-deps |
    jq --binary -er '.target_directory | gsub("\\\\"; "/")')

# Defaults
TARGET=""
VERSION=""
OUTPUT_DIR="dist"
BINDINGS_ONLY=false
LIBRARY=""
ARCHIVE=false

# Parse arguments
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
        --bindings-only)
            BINDINGS_ONLY=true
            shift
            ;;
        --library)
            LIBRARY="$2"
            shift 2
            ;;
        --archive)
            # Default leaves the staging dir alone for upload-artifact;
            # --archive recreates the legacy tar.gz/zip behavior.
            ARCHIVE=true
            shift
            ;;
        -h | --help)
            echo "Usage: $0 [--target TARGET] [--version VERSION] [--output DIR] [--bindings-only [--library PATH]] [--archive]"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

if [[ -n "$LIBRARY" ]]; then
    if [[ "$BINDINGS_ONLY" != true || ! -f "$LIBRARY" ]]; then
        echo "Error: --library requires --bindings-only and an existing library" >&2
        exit 1
    fi
fi

# Get version from Cargo.toml if not specified
if [[ -z "$VERSION" ]]; then
    VERSION=$(grep '^version' "$SCRIPT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/')
    echo "Detected version: $VERSION"
fi

# Detect host target
HOST_TARGET=$(rustc -vV | grep host | cut -d' ' -f2)

# Detect target if not specified
if [[ -z "$TARGET" ]]; then
    TARGET="$HOST_TARGET"
    echo "Detected target: $TARGET"
fi

# Check if target is an Android target
is_android() {
    [[ "$1" == *"-android"* || "$1" == *"-androideabi"* ]]
}

# Check if target can run on the host (for binding generation)
can_run_on_host() {
    local target="$1"
    [[ "$target" == "$HOST_TARGET" ]]
}

# The Android library links its C++ runtime statically, through link flags in
# .cargo/config.toml that an exported RUSTFLAGS drops. Refuse a library that
# needs libc++_shared.so, which no package ships, or leaves the C++ ABI
# undefined: either fails only in the app's `System.loadLibrary`.
check_android_library() {
    local clang bin
    # The NDK cargo-ndk built with, which it may have found without ANDROID_NDK_HOME.
    clang=$(cd "$WORKSPACE_DIR" && cargo ndk-env --target "$2" --json | jq --binary -er '.CLANG_PATH | gsub("\\\\"; "/")')
    bin=$(dirname "$clang")
    if [[ ! -x "$bin/llvm-nm" || ! -x "$bin/llvm-readelf" ]]; then
        echo "Error: no llvm-nm / llvm-readelf beside the NDK's clang ('$clang')" >&2
        exit 1
    fi
    # Captured first, so a tool that fails stops the build rather than reading as a clean library.
    local dynamic undefined
    dynamic=$("$bin/llvm-readelf" -d "$1")
    undefined=$("$bin/llvm-nm" -D --undefined-only "$1")
    if grep -q 'libc++_shared' <<<"$dynamic" ||
        grep -Eq '__cxa_(begin_catch|guard_acquire|pure_virtual)|__gxx_personality' <<<"$undefined"; then
        echo "Error: $1 does not carry its C++ runtime; is RUSTFLAGS set?" >&2
        exit 1
    fi
}

# Build the library for a single target
build_target() {
    local target="$1"
    # The shared default build (.cargo/config.toml): releases carry the OpenH264
    # software fallback, for when no hardware codec opens, as on the Apple
    # simulators.
    local cargo_args=(build-ffi --release --message-format=json-render-diagnostics --target-dir "$TARGET_BASE_DIR" --manifest-path "$WORKSPACE_DIR/Cargo.toml")
    echo "Building moq-ffi for $target..."

    # Ensure the target's std is installed for the pinned toolchain Cargo
    # resolves here. Release workflows may add it to floating stable instead,
    # which leaves this toolchain without std and fails with E0463. No-op once
    # present, and skipped when rustup is not the toolchain manager.
    if command -v rustup >/dev/null 2>&1; then
        rustup target add "$target"
    fi

    local messages
    if is_android "$target"; then
        # cargo-ndk consumes Cargo's artifact messages. It always passes an
        # explicit target, so its output directory is unambiguous. API 26 is
        # MediaCodec's floor, matching kt/'s minSdk.
        (cd "$WORKSPACE_DIR" && cargo ndk --target "$target" --platform 26 -- "${cargo_args[@]}")
        BUILT_LIBRARY="$TARGET_BASE_DIR/$target/release/libmoq_ffi.so"
        check_android_library "$BUILT_LIBRARY" "$target"
        return
    else
        # Set up cross-compilation for Linux ARM64
        if [[ "$target" == "aarch64-unknown-linux-gnu" && "$target" != "$HOST_TARGET" ]]; then
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
        fi
        if [[ "$target" == "x86_64-pc-windows-gnu" && "$target" != "$HOST_TARGET" ]]; then
            if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
                mingw_cc=x86_64-w64-mingw32-gcc
            elif [[ "$HOST_TARGET" == *-windows-* ]] && command -v gcc >/dev/null 2>&1; then
                mingw_cc=gcc
            else
                echo "Error: x86_64-pc-windows-gnu needs a MinGW gcc linker" >&2
                exit 1
            fi
            export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$mingw_cc"
            export CC_x86_64_pc_windows_gnu="$mingw_cc"
            export CXX_x86_64_pc_windows_gnu="${mingw_cc/gcc/g++}"
        fi

        # An explicit host --target changes dependency cache identities too.
        if [[ "$target" != "$HOST_TARGET" ]]; then
            cargo_args+=(--target "$target")
        fi
        messages=$(cd "$WORKSPACE_DIR" && cargo "${cargo_args[@]}")
    fi
    local library
    case "$target" in
        *-apple-*) library=libmoq_ffi.dylib ;;
        *-windows-*) library=moq_ffi.dll ;;
        *) library=libmoq_ffi.so ;;
    esac
    BUILT_LIBRARY=$(jq --binary -ers --arg root "$TARGET_BASE_DIR" --arg target "$target" \
        --arg host "$HOST_TARGET" --arg profile release --arg library "$library" \
        -f "$WORKSPACE_DIR/sh/rs/ffi-artifact.jq" <<<"$messages")
}

# Generate language bindings into $OUTPUT_DIR/bindings/<lang>/. Tarring is
# opt-in via --archive; the default leaves the directories alone for
# actions/upload-artifact to handle directly.
generate_bindings() {
    local lib_path="$1"
    echo "Generating bindings from $lib_path..."

    for lang in kotlin swift python; do
        echo "  Generating $lang bindings..."
        local config=()
        [[ "$lang" != kotlin ]] || config=(--config "$SCRIPT_DIR/uniffi-kotlin.toml")
        cargo run --locked --release --package uniffi-bindgen --features cli --manifest-path "$WORKSPACE_DIR/Cargo.toml" -- \
            generate --library "$lib_path" ${config[@]+"${config[@]}"} \
            --language "$lang" --out-dir "$OUTPUT_DIR/bindings/$lang"
    done

    # Go uses a separate, third-party bindgen. Upstream has no uniffi 0.32
    # release yet, so install the compatible generator fork with:
    # cargo install --locked uniffi-bindgen-go --git https://github.com/kixelated/uniffi-bindgen-go --rev v0.10.0-kixelated.3+v0.32.0
    if command -v uniffi-bindgen-go >/dev/null 2>&1; then
        echo "  Generating go bindings..."
        uniffi-bindgen-go --library "$lib_path" --out-dir "$OUTPUT_DIR/bindings/go"
    else
        echo "  Skipping go bindings: uniffi-bindgen-go not on PATH"
    fi

    # C++ uses a third-party bindgen too: a fork carrying LiveKit's async support
    # ported to uniffi 0.32, which upstream has not released. Install it with:
    # cargo install --locked uniffi-bindgen-cpp --git https://github.com/kixelated/uniffi-bindgen-cpp --tag v0.11.0-kixelated.8+v0.32.2
    if command -v uniffi-bindgen-cpp >/dev/null 2>&1; then
        echo "  Generating cpp bindings..."
        uniffi-bindgen-cpp --library "$lib_path" \
            --config "$WORKSPACE_DIR/cpp/moq/uniffi.toml" \
            --out-dir "$OUTPUT_DIR/bindings/cpp"
    else
        echo "  Skipping cpp bindings: uniffi-bindgen-cpp not on PATH"
    fi

    if [[ "$ARCHIVE" == true ]]; then
        for lang in kotlin swift python go cpp; do
            if [[ -d "$OUTPUT_DIR/bindings/$lang" ]]; then
                local archive="moq-ffi-${VERSION}-${lang}.tar.gz"
                tar -czf "$OUTPUT_DIR/$archive" -C "$OUTPUT_DIR/bindings" "$lang"
                echo "Created: $OUTPUT_DIR/$archive"
            fi
        done
        rm -rf "$OUTPUT_DIR/bindings"
    fi
}

mkdir -p "$OUTPUT_DIR"

# --- Bindings-only mode ---
if [[ "$BINDINGS_ONLY" == true ]]; then
    if [[ -n "$LIBRARY" ]]; then
        cdylib="$LIBRARY"
    else
        build_target "$HOST_TARGET"
        cdylib="$BUILT_LIBRARY"
    fi
    if [[ ! -f "$cdylib" ]]; then
        echo "Error: cdylib not found at $cdylib" >&2
        exit 1
    fi
    generate_bindings "$cdylib"
    echo "Done (bindings only)."
    exit 0
fi

# --- Full build mode ---

build_target "$TARGET"

# Package native libraries
NAME="moq-ffi-${VERSION}-${TARGET}"
PACKAGE_DIR="$OUTPUT_DIR/$NAME"

echo "Packaging $NAME..."

rm -rf "$PACKAGE_DIR"
mkdir -p "$PACKAGE_DIR/lib"
TARGET_DIR=$(dirname "$BUILT_LIBRARY")

if [[ "$TARGET" == "x86_64-pc-windows-gnu" ]]; then
    # MinGW cgo links GNU archives. MSVC consumers use the separate target.
    cp "$TARGET_DIR/libmoq_ffi.a" "$PACKAGE_DIR/lib/"

elif [[ "$TARGET" == *"-windows-"* ]]; then
    cp "$TARGET_DIR/moq_ffi.dll" "$PACKAGE_DIR/lib/"
    cp "$TARGET_DIR/moq_ffi.dll.lib" "$PACKAGE_DIR/lib/" 2>/dev/null || true
    cp "$TARGET_DIR/moq_ffi.lib" "$PACKAGE_DIR/lib/" 2>/dev/null || true

elif is_android "$TARGET"; then
    # Android: shared library only
    cp "$TARGET_DIR/libmoq_ffi.so" "$PACKAGE_DIR/lib/"

elif [[ "$TARGET" == *"-apple-"* ]]; then
    cp "$TARGET_DIR/libmoq_ffi.a" "$PACKAGE_DIR/lib/"
    cp "$TARGET_DIR/libmoq_ffi.dylib" "$PACKAGE_DIR/lib/"

else
    # Linux: ship both the cdylib (.so, consumed by JNA/Kotlin and
    # maturin/Python) and the staticlib (.a, linked by the Go module's cgo).
    cp "$TARGET_DIR/libmoq_ffi.so" "$PACKAGE_DIR/lib/"
    cp "$TARGET_DIR/libmoq_ffi.a" "$PACKAGE_DIR/lib/"
fi

# The notices of what this target's library links travel with it, so each binding's
# packager ships those of the libraries it bundles. `openh264` is `cargo build-ffi`'s.
"$WORKSPACE_DIR/sh/notices.sh" generate --crate moq-ffi --features openh264 --target "$TARGET" \
    --output "$PACKAGE_DIR/lib/THIRD-PARTY-NOTICES"

echo ""
echo "Staged: $PACKAGE_DIR"

# Optional archive for legacy consumers / manual distribution.
if [[ "$ARCHIVE" == true ]]; then
    cd "$OUTPUT_DIR"
    if [[ "$TARGET" == *"-windows-"* ]]; then
        ARCHIVE_NAME="$NAME.zip"
        if command -v 7z &>/dev/null; then
            7z a "$ARCHIVE_NAME" "$NAME"
        elif command -v zip &>/dev/null; then
            zip -r "$ARCHIVE_NAME" "$NAME"
        else
            echo "Error: Neither 7z nor zip found" >&2
            exit 1
        fi
    else
        ARCHIVE_NAME="$NAME.tar.gz"
        tar -czf "$ARCHIVE_NAME" "$NAME"
    fi
    rm -rf "$NAME"
    echo "Created: $OUTPUT_DIR/$ARCHIVE_NAME"
    cd "$WORKSPACE_DIR"
fi

# Generate bindings if we can run the library on this host
cd "$WORKSPACE_DIR"
if can_run_on_host "$TARGET"; then
    cdylib="$BUILT_LIBRARY"

    if [[ -f "$cdylib" ]]; then
        generate_bindings "$cdylib"
    else
        echo "Warning: cdylib not found at $cdylib, skipping binding generation"
    fi
fi

echo "Done."
