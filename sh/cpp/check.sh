#!/usr/bin/env bash
# Build and install cpp/moq, then build the probe against the installed package
# at C++17, at C++23, and at C++23 over bindings at C++17 through CMake, and run
# each. Outside Windows, also builds and runs it through pkg-config at C++17
# and compiles the doc samples and benchmark runner. The C++17 build includes the
# interop client, except under MSVC. The bindings compile once
# per standard, and every consumer at that standard links them. CXX picks the
# compiler on Unix; Windows uses MSVC.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../workers.sh
source "$(dirname "$0")/../workers.sh"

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

worker_budget=$(moq_workers)
package_parallel=()
if [[ -z "${CMAKE_BUILD_PARALLEL_LEVEL:-}" ]]; then
    package_parallel=(--parallel "$worker_budget")
fi

cd "$(dirname "${BASH_SOURCE[0]}")/../../cpp"

# Keep the shared native binding build out of Rust's target directory. This is
# absolute because CMake's Cargo invocation runs from the repository root.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$(cd .. && pwd)/target/ffi}"

# A source build checks formatting first; the release jobs that pass an input
# check a build of sources already gated.
if [[ -z "$archive" && -z "$ffi_dir" ]]; then
    if [[ "${GITHUB_WORKFLOW:-}" == Queue ]]; then
        bash ../sh/cpp/in-tree/toolchain.sh
    fi
    bash ../sh/clang-format.sh --check cpp/moq
fi

# Single-config generators build the package Debug, for cargo's dev profile. The consumers
# clear the build type, since debug info only slows the bindings' compile and link. Visual
# Studio ignores CMAKE_BUILD_TYPE and gets --config Release, since the Rust staticlib links
# the release CRT (/MD) either way.
build=moq/build
if [[ -n "$ffi_dir" ]]; then build=moq/build/prebuilt; fi
if [[ -n "$archive" ]]; then
    build=moq/build/archive
    version=$(tr -d '[:space:]' <moq/VERSION)
    target=$(rustc -vV | sed -n 's/^host: //p')
    name="moq-cpp-$version-$target"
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
    if [[ ! -f "$prefix/lib/cmake/moq-cpp/moq-cpp-config.cmake" ]]; then
        echo "Missing moq-cpp package in $archive" >&2
        exit 1
    fi
else
    prefix="$PWD/$build/prefix"
    # Cargo under `mbx exec` compiles Rust uncached, so build moq-ffi's shared default
    # (.cargo/config.toml) first, where mbx caches it, and CMake's cargo finds it fresh.
    if [[ -z "$ffi_dir" && "${cmake_command[0]}" == mbx ]]; then
        bash ../sh/build-ffi.sh
    fi
    "${cmake_command[@]}" -S moq -B "$build/package" -DCMAKE_BUILD_TYPE=Debug -DCMAKE_INSTALL_LIBDIR=lib -DMOQ_FFI_DIR="$ffi_dir"
    "${cmake_command[@]}" --build "$build/package" --config Release "${package_parallel[@]}"
    rm -rf "$prefix"
    cmake --install "$build/package" --config Release --prefix "$prefix"
fi

if [[ "$(uname -s)" == Darwin ]]; then
    # shellcheck source=sh/cpp/in-tree/check.sh
    source ../sh/cpp/in-tree/check.sh
    if [[ -z "$archive" ]]; then check_in_tree cpp "$build" "$ffi_dir"; fi
fi

run() {
    local dir=$1 name=$2
    shift 2
    if [[ "$(uname -s)" == Darwin ]]; then check_static "$dir/$name"; fi
    if [[ -x "$dir/$name" ]]; then "$dir/$name" "$@"; else "$dir/Release/$name.exe" "$@"; fi
}

# Every check below only reads $prefix, so they run at once, each writing to a log of its own.
# The log is printed whole when the job is collected, so output never interleaves.
logs="$PWD/$build/logs"
rm -rf "$logs"
mkdir -p "$logs"
jobs=()
start() {
    local name=$1
    shift
    # `set -e` holds inside, since the subshell runs in no conditional.
    (
        set -e
        "$@"
    ) >"$logs/$name.log" 2>&1 &
    jobs+=("$name:$!")
}
finish() {
    local job failed=()
    for job in "${jobs[@]}"; do
        wait "${job##*:}" || failed+=("${job%:*}")
        echo "== ${job%:*}"
        cat "$logs/${job%:*}.log"
    done
    if [[ ${#failed[@]} -gt 0 ]]; then
        echo "cpp check failed: ${failed[*]}" >&2
        exit 1
    fi
}

build_std() {
    "${cmake_command[@]}" -S moq/test -B "$build/test-$1" -DCMAKE_BUILD_TYPE= -DCMAKE_CXX_STANDARD="$1" -DCMAKE_PREFIX_PATH="$prefix"
    "${cmake_command[@]}" --build "$build/test-$1" --config Release "${test_parallel[@]}"
    run "$build/test-$1" probe
    run "$build/test-$1" probe truncated-bytes
}
test_17() {
    build_std 17
    # The C++23 probe over the C++17 bindings.
    run "$build/test-17" probe-cxx23
    # These build with `c++`, which on Windows is MinGW GCC and can't link the MSVC-built
    # package. MSVC consumers use the CMake package.
    if [[ -z "$windows" ]] && command -v pkg-config >/dev/null 2>&1; then
        pkg_config
    fi
}
# Runs after test-17: the package's sources already compiled at C++17 with these flags there, so
# the probe links that library instead of compiling them again.
pkg_config() {
    local pc="$prefix/lib/pkgconfig/moq-cpp.pc" sources flags
    # Assigned on their own: set -e ignores a failing substitution inside a command's arguments.
    sources=$(pkg-config --variable=sources "$pc")
    flags=$(pkg-config --cflags --libs "$pc")
    if [[ ! -f "$sources" ]]; then
        echo "pkg-config sources not found: $sources" >&2
        exit 1
    fi
    mkdir -p "$build/pkg-config"
    # shellcheck disable=SC2086 # flags is a flag list.
    "${CXX:-c++}" -std=c++17 -fno-exceptions -fno-rtti -o "$build/pkg-config/probe" moq/test/probe.cpp \
        "$build/test-17/libmoq-cpp.a" $flags
    run "$build/pkg-config" probe
}
# The samples in doc/lib/cpp compile against the installed headers. These compile-only steps
# use -c rather than -fsyntax-only: the Nix cc-wrapper adds its link flags unless it sees -c,
# and clang -Werror rejects them as unused.
doc_samples() {
    bash ../doc/lib/samples.sh cpp ../doc/lib/cpp/index.md >"$build/doc-samples.cpp"
    "${CXX:-c++}" -std=c++17 -c -o /dev/null -Wall -Werror -include moq/test/doc-samples.hpp \
        -I"$prefix/include" "$build/doc-samples.cpp"
}
# The nightly runs the binding benchmark; compiling it here catches wrapper drift per PR.
benchmark() {
    "${CXX:-c++}" -std=c++20 -c -o /dev/null -Wall -Werror -I"$prefix/include" moq/bench/main.cpp
}

windows=
[[ "$(uname -s)" != MINGW* && "$(uname -s)" != MSYS* ]] || windows=1
active_builds=2
[[ -n "$windows" ]] || active_builds=4
test_jobs=$((worker_budget / active_builds))
((test_jobs >= 1)) || test_jobs=1
test_parallel=()
if [[ -z "${CMAKE_BUILD_PARALLEL_LEVEL:-}" ]]; then
    test_parallel=(--parallel "$test_jobs")
fi
start test-17 test_17
start test-23 build_std 23
if [[ -z "$windows" ]]; then
    start doc-samples doc_samples
    start benchmark benchmark
fi
finish

# Wait for every consumer to pass before dropping the install and linked
# probes (including test-17's interop client). Leave other builds, e.g. bench, alone.
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    rm -rf "$prefix" "$build/package/moq-ffi" "$build/test-17" "$build/test-23" "$build/pkg-config" "$build/xcode"
fi
