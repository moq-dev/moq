#!/usr/bin/env bash
set -euo pipefail

# Assemble the dev.moq:moq-ffi Kotlin bindings package and stage it, with the
# dev.moq:moq wrapper built on it, in $OUTPUT_DIR/maven-local for
# infra/maven/upload.py. Both are signed when ORG_GRADLE_PROJECT_signingInMemoryKey
# is set.
#
# Designed to run after the workflow has placed per-target moq-ffi
# native libs into $LIB_DIR (one subdir per cargo target) and the
# uniffi-bindgen kotlin output at $BINDINGS_DIR/uniffi/moq/moq.kt.
#
# Usage:
#   sh/kt/package.sh --version 0.0.0-dev --lib-dir libs --bindings-dir bindings --output dist
#
# --from-tag: the libraries are those the moq-ffi-v<version> tag's own Release FFI run
# built, so a release from before they staged notices gets them regenerated from the tag.
#
# Expected $LIB_DIR layout (per target, populated by the build matrix):
#   $LIB_DIR/aarch64-linux-android/libmoq_ffi.so
#   $LIB_DIR/armv7-linux-androideabi/libmoq_ffi.so
#   $LIB_DIR/x86_64-linux-android/libmoq_ffi.so
#   $LIB_DIR/x86_64-unknown-linux-gnu/libmoq_ffi.so
#   ... etc.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KT_DIR="$(cd "$SCRIPT_DIR/../../kt" && pwd)"

VERSION=""
LIB_DIR=""
OUTPUT_DIR=""
BINDINGS_DIR=""
FROM_TAG=()

while [[ $# -gt 0 ]]; do
    case $1 in
        --version)
            VERSION="$2"
            shift 2
            ;;
        --lib-dir)
            LIB_DIR="$2"
            shift 2
            ;;
        --output)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --bindings-dir)
            BINDINGS_DIR="$2"
            shift 2
            ;;
        --from-tag)
            FROM_TAG=(--from-tag)
            shift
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

[[ -z "$VERSION" ]] && {
    echo "Error: --version is required" >&2
    exit 1
}
[[ -z "$LIB_DIR" ]] && {
    echo "Error: --lib-dir is required" >&2
    exit 1
}
[[ -z "$BINDINGS_DIR" ]] && {
    echo "Error: --bindings-dir is required" >&2
    exit 1
}
[[ -z "$OUTPUT_DIR" ]] && OUTPUT_DIR="dist"

mkdir -p "$OUTPUT_DIR"

# Clean staging dirs.
rm -rf "$KT_DIR/moq-ffi/src/androidMain/jniLibs"
rm -rf "$KT_DIR/moq-ffi/src/main/resources"
rm -rf "$KT_DIR/moq-ffi/src/jvmMain/resources"
rm -rf "$KT_DIR/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi"
mkdir -p "$KT_DIR/moq-ffi/src/androidMain/jniLibs"
mkdir -p "$KT_DIR/moq-ffi/src/jvmMain/resources"

# Entries are "<cargo-target>:<...>" so the script stays portable to Bash 3.2
# (default on macOS), which has no associative arrays.

# --- Android JNI libs --- ("<cargo-target>:<android-abi>")
#
# libmoq_ffi.so carries the NDK C++ runtime statically (.cargo/config.toml), so
# it is the only file per ABI.
ANDROID_ABIS=(
    "aarch64-linux-android:arm64-v8a"
    "armv7-linux-androideabi:armeabi-v7a"
    "x86_64-linux-android:x86_64"
)

HAVE_ANDROID_LIBS=false
ANDROID_SLICES=()
for entry in "${ANDROID_ABIS[@]}"; do
    target="${entry%%:*}"
    abi="${entry##*:}"
    src="$LIB_DIR/$target/libmoq_ffi.so"
    if [[ ! -f "$src" ]]; then
        echo "  android $abi: skipped, $src missing"
        continue
    fi

    # rs/moq-ffi/build.sh checks a fresh build, but a tag's run may reuse a
    # library built before the static runtime, which needs libc++_shared.so.
    # Refuse it rather than publish an AAR that fails in System.loadLibrary. A
    # needed library's name sits in the ELF's string table, so a byte search
    # finds it without an ELF reader, which macOS lacks.
    if LC_ALL=C grep -qaF 'libc++_shared.so' "$src"; then
        echo "Error: $src needs libc++_shared.so, which the AAR does not ship." >&2
        echo "       Stage this tag from a ref whose packager bundles it." >&2
        exit 1
    fi

    dest="$KT_DIR/moq-ffi/src/androidMain/jniLibs/$abi"
    mkdir -p "$dest"
    cp "$src" "$dest/"
    echo "  android $abi <- $target"
    HAVE_ANDROID_LIBS=true
    ANDROID_SLICES+=("$target=$LIB_DIR/$target")
done

# --- JVM desktop resources (JNA classpath layout) ---
# Entries are "<cargo-target>:<jna-dir>:<libname>".
JVM_LIBS=(
    "x86_64-unknown-linux-gnu:linux-x86-64:libmoq_ffi.so"
    "aarch64-unknown-linux-gnu:linux-aarch64:libmoq_ffi.so"
    "aarch64-apple-darwin:darwin-aarch64:libmoq_ffi.dylib"
    "x86_64-pc-windows-msvc:win32-x86-64:moq_ffi.dll"
)
JVM_SLICES=()
for entry in "${JVM_LIBS[@]}"; do
    target="${entry%%:*}"
    rest="${entry#*:}"
    dir="${rest%%:*}"
    libname="${rest##*:}"
    src="$LIB_DIR/$target/$libname"
    if [[ -f "$src" ]]; then
        dest="$KT_DIR/moq-ffi/src/jvmMain/resources/$dir"
        mkdir -p "$dest"
        cp "$src" "$dest/"
        echo "  jvm $dir <- $target"
        JVM_SLICES+=("$target=$LIB_DIR/$target")
    else
        echo "  jvm $dir: skipped, $src missing"
    fi
done

# Binary redistributions must carry the notices of the third-party code the native
# libs link: the JAR and the AAR each ship those of their own libraries, under a
# path of their own so a fat JAR merging several META-INF directories keeps them.
notices() {
    local source_set="$1"
    local dir
    if [[ "$source_set" == androidMain ]]; then
        dir="$KT_DIR/moq-ffi/src/main/resources/META-INF/moq-ffi"
    else
        dir="$KT_DIR/moq-ffi/src/$source_set/resources/META-INF/moq-ffi"
    fi
    shift
    mkdir -p "$dir"
    "$KT_DIR/../sh/notices.sh" collect --version "$VERSION" ${FROM_TAG[@]+"${FROM_TAG[@]}"} \
        --output "$dir/THIRD-PARTY-NOTICES" "$@"
}
if [[ ${#ANDROID_SLICES[@]} -gt 0 ]]; then
    notices androidMain "${ANDROID_SLICES[@]}"
fi
if [[ ${#JVM_SLICES[@]} -gt 0 ]]; then
    notices jvmMain "${JVM_SLICES[@]}"
fi

# --- Uniffi-generated Kotlin source ---
GENERATED_KT="$BINDINGS_DIR/uniffi/moq/moq.kt"
[[ -f "$GENERATED_KT" ]] || {
    echo "Error: uniffi-bindgen output not found at $GENERATED_KT" >&2
    exit 1
}
mkdir -p "$KT_DIR/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi/moq"
cp "$GENERATED_KT" "$KT_DIR/moq-ffi/src/jvmAndAndroidMain/kotlin/uniffi/moq/moq.kt"

# --- Maven-local publish ---
MAVEN_LOCAL="$OUTPUT_DIR/maven-local"
mkdir -p "$MAVEN_LOCAL"

GRADLE_ARGS=("-Pmoqffi.version=$VERSION" "-Dmaven.repo.local=$(cd "$MAVEN_LOCAL" && pwd)")
if [[ "$HAVE_ANDROID_LIBS" == true ]]; then
    GRADLE_ARGS+=("-Pandroid.enabled=true")
fi

# `type -P` resolves only executables, so an inherited shell function named gradle cannot stand in for Gradle.
gradle_name="${GRADLE_CMD:-gradle}"
GRADLE_CMD="$(type -P "$gradle_name")" || {
    echo "Error: Gradle executable '$gradle_name' not found" >&2
    exit 1
}

"$GRADLE_CMD" -p "$KT_DIR" "${GRADLE_ARGS[@]}" :moq-ffi:assemble :moq-ffi:publishToMavenLocal :moq:publishToMavenLocal

# Each published archive must carry its libraries' notices where notices() staged them;
# the AAR's Java resources ride in its classes.jar.
check_notices() {
    python3 - "$1" <<'PY'
import io, pathlib, sys, zipfile

path = pathlib.Path(sys.argv[1])
entry = "META-INF/moq-ffi/THIRD-PARTY-NOTICES"
if not path.is_file():
    sys.exit(f"Error: {path} was not published")
archive = zipfile.ZipFile(path)
if path.suffix == ".aar":
    archive = zipfile.ZipFile(io.BytesIO(archive.read("classes.jar")))
if entry not in archive.namelist() or not archive.read(entry):
    sys.exit(f"Error: {path} lacks {entry}")
PY
}
if [[ ${#JVM_SLICES[@]} -gt 0 ]]; then
    check_notices "$MAVEN_LOCAL/dev/moq/moq-ffi-jvm/$VERSION/moq-ffi-jvm-$VERSION.jar"
fi
if [[ ${#ANDROID_SLICES[@]} -gt 0 ]]; then
    check_notices "$MAVEN_LOCAL/dev/moq/moq-ffi-android/$VERSION/moq-ffi-android-$VERSION.aar"
fi
