#!/usr/bin/env bash
# Build and install c/moq, then build the C probe against the installed package through CMake
# and run it. Outside Windows, also builds and runs it through pkg-config. A source build
# installs to lib64/, as some distros do, so find_package and pkg-config are proven to honor
# CMAKE_INSTALL_LIBDIR; archives use lib/. CC picks the compiler on Unix; Windows uses MSVC.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

# Both configure and build need the cache session for CMake's compiler launchers.
# Keep Visual Studio builds on plain CMake, as on the Windows platform job.
cmake_command=(cmake)
if [[ "$(uname -s)" != MINGW* && "$(uname -s)" != MSYS* ]] && command -v mbx >/dev/null 2>&1; then
    cmake_command=(mbx exec cmake)
fi

ffi_dir=""
archive=""
if [[ $# -gt 0 ]]; then
    if [[ $# != 2 || ("$1" != --ffi-dir && "$1" != --archive) ]]; then
        echo "Usage: $0 [--ffi-dir DIR | --archive FILE]" >&2
        exit 1
    fi
    if [[ "$1" == --archive ]]; then
        archive="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
        [[ -f "$archive" ]] || {
            echo "Archive not found: $archive" >&2
            exit 1
        }
    else
        ffi_dir="$(cd "$2" && pwd)"
    fi
fi

cd "$(dirname "${BASH_SOURCE[0]}")/../../c"

# All native bindings share one default moq-ffi build. Use an absolute path so
# this remains the same target when CMake invokes Cargo from the repository
# root, and keep it separate from Rust's target/.cargo-lock.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$(cd .. && pwd)/target/ffi}"

# A source build checks formatting first; the release jobs that pass an input
# check a build of sources already gated.
if [[ -z "$archive" && -z "$ffi_dir" ]]; then
    if [[ "${GITHUB_WORKFLOW:-}" == Queue ]]; then
        bash ../sh/cpp/in-tree/toolchain.sh
    fi
    bash ../sh/clang-format.sh --check c
fi

# Single-config generators build Debug. Visual Studio ignores CMAKE_BUILD_TYPE and builds the
# package with --config Release, since the Rust staticlib links the release CRT (/MD) either way.
build=moq/build
libdir=lib64
if [[ -n "$ffi_dir" ]]; then build=moq/build/prebuilt; fi
if [[ -n "$archive" ]]; then
    build=moq/build/archive
    libdir=lib
    version=$(tr -d '[:space:]' <moq/VERSION)
    target=$(rustc -vV | sed -n 's/^host: //p')
    name="moq-c-$version-$target"
    extension=tar.gz
    [[ "$target" == *-windows-* ]] && extension=zip
    if [[ "$(basename "$archive")" != "$name.$extension" ]]; then
        echo "Expected $name.$extension, got $archive" >&2
        exit 1
    fi
    prefix="$PWD/$build/package/$name"
    rm -rf "$build/package"
    mkdir -p "$build/package"
    (cd "$build/package" && cmake -E tar xf "$archive")
    if [[ ! -f "$prefix/lib/cmake/moq-c/moq-c-config.cmake" ]]; then
        echo "Missing moq-c package in $archive" >&2
        exit 1
    fi
else
    prefix="$PWD/$build/prefix"
    # Cargo under `mbx exec` compiles Rust uncached, so build moq-ffi's shared default
    # (.cargo/config.toml) first, where mbx caches it, and CMake's cargo finds it fresh.
    if [[ -z "$ffi_dir" && "${cmake_command[0]}" == mbx ]]; then
        bash ../sh/build-ffi.sh
    fi
    "${cmake_command[@]}" -S moq -B "$build/package" -DCMAKE_BUILD_TYPE=Debug -DCMAKE_INSTALL_LIBDIR="$libdir" -DMOQ_FFI_DIR="$ffi_dir"
    "${cmake_command[@]}" --build "$build/package" --config Release
    rm -rf "$prefix"
    cmake --install "$build/package" --config Release --prefix "$prefix"
fi

# Ninja refuses two rules for one output, so a dry run proves both packages share one cargo rule.
if [[ -z "$archive" && -z "$ffi_dir" ]] && command -v ninja >/dev/null 2>&1; then
    "${cmake_command[@]}" -G Ninja -S moq/test/superbuild -B "$build/superbuild" -DCMAKE_BUILD_TYPE=Debug
    ninja -C "$build/superbuild" -n >/dev/null
fi

# Naming the system makes CMake cross-compile, which a source build of moq-ffi refuses at
# configure, pointing at a prebuilt input. Windows' generator is left alone.
if [[ -z "$archive" && -z "$ffi_dir" && "$(uname -s)" != MINGW* && "$(uname -s)" != MSYS* ]]; then
    if "${cmake_command[@]}" -S moq -B "$build/cross" -DCMAKE_SYSTEM_NAME="$(uname -s)" >"$build/cross.log" 2>&1; then
        echo "A cross-compiling source build configured instead of refusing" >&2
        exit 1
    fi
    grep -q MOQ_FFI_DIR "$build/cross.log" || {
        cat "$build/cross.log" >&2
        exit 1
    }
    # The cargo build above covers real output, so a stub cargo stands in here to vary only where
    # the library lands, without compiling moq-ffi again.
    probe="$PWD/$build/target-dir"
    rm -rf "$probe"
    mkdir -p "$probe/bin"
    cat >"$probe/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
    metadata) printf '{"target_directory":"%s"}\n' "$CARGO_TARGET_DIR" ;;
    build)
        lib="$STUB_LIB_DIR/libmoq_ffi"
        mkdir -p "$STUB_LIB_DIR"
        echo static >"$lib.a"
        echo dynamic >"$lib.so"
        printf '{"reason":"compiler-artifact","target":{"name":"moq_ffi","kind":["lib"]},"filenames":["%s","%s"]}\n' "$lib.a" "$lib.so"
        ;;
    *) exit 2 ;;
esac
EOF
    chmod +x "$probe/bin/cargo"
    # Runs the module's cargo build with target directory $1 and the library in $2 under it.
    stage_ffi() {
        rm -rf "$probe/out"
        PATH="$probe/bin:$PATH" CARGO_TARGET_DIR="$1" STUB_LIB_DIR="$1/$2" \
            cmake -DWORKSPACE="$PWD/.." -DOUT="$probe/out" -DSTATIC=libmoq_ffi.a \
            -DDYNAMIC=libmoq_ffi.so -DRELEASE=OFF -P ../cpp/moq/cmake/moq-ffi.cmake
    }
    host=$(rustc -vV | sed -n 's/^host: //p')
    foreign=wasm32-unknown-unknown
    # A target directory named like a triple is still a host build, as is a build target naming
    # the host. Each stages the very library cargo reported.
    for within in "$foreign:debug" "target:$host/debug"; do
        dir="$probe/${within%%:*}"
        stage_ffi "$dir" "${within#*:}"
        cmp "$dir/${within#*:}/libmoq_ffi.a" "$probe/out/static/libmoq_ffi.a"
        cmp "$dir/${within#*:}/libmoq_ffi.so" "$probe/out/metadata/libmoq_ffi.so"
        if [[ -e "$probe/out/static/libmoq_ffi.so" ]]; then
            echo "Metadata library staged beside the static archive" >&2
            exit 1
        fi
    done
    # Any other build target is refused.
    if stage_ffi "$probe/target" "$foreign/debug" >"$probe/foreign.log" 2>&1; then
        echo "A moq-ffi built for $foreign staged instead of being refused" >&2
        exit 1
    fi
    grep -q "cargo built moq-ffi for $foreign" "$probe/foreign.log" || {
        cat "$probe/foreign.log" >&2
        exit 1
    }
fi

if [[ "$(uname -s)" == Darwin ]]; then
    # shellcheck source=sh/cpp/in-tree/check.sh
    source ../sh/cpp/in-tree/check.sh
    if [[ -z "$archive" ]]; then check_in_tree c "$build" "$ffi_dir"; fi
fi

run() {
    if [[ "$(uname -s)" == Darwin ]]; then check_static "$1/probe"; fi
    if [[ -x "$1/probe" ]]; then "$1/probe"; else "$1/${2:-Release}/probe.exe"; fi
}
# Debian-family CMake never searches lib64/ under a prefix, so a lib64 install is found by its
# config directory, as a Debian user of one would have to.
find=(-DCMAKE_PREFIX_PATH="$prefix")
[[ "$libdir" == lib ]] || find=(-Dmoq-c_DIR="$prefix/$libdir/cmake/moq-c")
# An MSVC consumer links the release runtime (/MD) in every configuration, as the docs say,
# since the package's C++ and Rust objects do.
"${cmake_command[@]}" -S moq/test -B "$build/test" -DCMAKE_BUILD_TYPE=Debug \
    -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL "${find[@]}"
"${cmake_command[@]}" --build "$build/test" --config Release
run "$build/test"
# Visual Studio also builds Debug, the configuration whose default runtime (/MDd) mismatches.
if [[ ! -x "$build/test/probe" ]]; then
    "${cmake_command[@]}" --build "$build/test" --config Debug
    run "$build/test" Debug
fi

# The rest builds with `cc`, which on Windows is MinGW GCC and can't link the MSVC-built
# package. MSVC consumers use the CMake package.
if [[ "$(uname -s)" != MINGW* && "$(uname -s)" != MSYS* ]] && command -v pkg-config >/dev/null 2>&1; then
    # Assigned first: set -e ignores a failing substitution inside a command's arguments.
    flags=$(pkg-config --cflags --libs "$prefix/$libdir/pkgconfig/moq-c.pc")
    mkdir -p "$build/pkg-config"
    # shellcheck disable=SC2086 # flags is a flag list.
    "${CC:-cc}" -std=c11 -Wall -Wextra -Werror -pedantic-errors -o "$build/pkg-config/probe" moq/test/probe.c $flags
    run "$build/pkg-config"
fi

# Keep failed checks intact. A successful local check needs neither the
# installed archive nor the executables statically linked against it.
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    rm -rf "$prefix" "$build/package/moq-ffi" "$build/test" "$build/pkg-config" "$build/xcode"
fi
