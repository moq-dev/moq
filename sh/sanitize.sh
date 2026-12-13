#!/usr/bin/env bash
# Build c/moq or cpp/moq and its probe under AddressSanitizer, LeakSanitizer, and
# UndefinedBehaviorSanitizer (Linux), run the probe, and prove each sanitizer still fires on a
# negative control (moq/test/sanitize.c or .cpp). Nightly and the release checks run it.
#
# The C and C++ wrapper sources are instrumented; the moq-ffi staticlib is not. moq-ffi
# allocates through the system allocator, which the sanitizer runtime linked into the probe
# intercepts, so LSan still sees a leaked Rust object behind a dropped handle (the leak control
# proves it) without a nightly toolchain or a second Rust build.
set -euo pipefail

usage="usage: $0 c|cpp"
if [[ $# != 1 || ("$1" != c && "$1" != cpp) ]]; then
    echo "$usage" >&2
    exit 2
fi
lang=$1

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/local.sh" bash "$0" "$@"
fi

if [[ "$(uname -s)" != Linux ]]; then
    echo "sanitize: Linux only (LeakSanitizer)" >&2
    exit 1
fi
command -v pkg-config >/dev/null 2>&1 || {
    echo "sanitize: pkg-config not on PATH" >&2
    exit 1
}

cmake_command=(cmake)
if command -v mbx >/dev/null 2>&1; then
    cmake_command=(mbx exec cmake)
fi

cd "$(dirname "${BASH_SOURCE[0]}")/../$lang"

# -fno-sanitize-recover makes UBSan abort on its first report rather than log and continue.
# -fstrict-overflow undoes the Nix compiler wrapper's -fno-strict-overflow hardening, which
# defines signed overflow and so silently drops UBSan's check for it.
flags="-fsanitize=address,undefined -fno-sanitize-recover=all -fstrict-overflow -fno-omit-frame-pointer -g"
# Every report exits with this code, which no other failure (an abort, a CHECK) shares.
reported=86
export ASAN_OPTIONS="detect_leaks=1:exitcode=$reported"
export UBSAN_OPTIONS="print_stacktrace=1:exitcode=$reported"

build=moq/build/sanitize
prefix="$PWD/$build/prefix"

# Cargo under `mbx exec` compiles Rust uncached, so build moq-ffi's shared default
# (.cargo/config.toml) first, where mbx caches it, as check.sh does.
if [[ "${cmake_command[0]}" == mbx ]]; then
    (cd .. && cargo build-ffi)
fi

# c/moq compiles its wrapper (C and the generated C++) into the package; cpp/moq ships its
# bindings as source, which compile in the consumer's project below with its flags.
package_flags=()
if [[ "$lang" == c ]]; then
    package_flags=(-DCMAKE_C_FLAGS="$flags" -DCMAKE_CXX_FLAGS="$flags")
fi
"${cmake_command[@]}" -S moq -B "$build/package" -DCMAKE_BUILD_TYPE=Debug -DCMAKE_INSTALL_LIBDIR=lib \
    "${package_flags[@]}"
"${cmake_command[@]}" --build "$build/package"
rm -rf "$prefix"
cmake --install "$build/package" --prefix "$prefix"

if [[ "$lang" == c ]]; then
    consumer_flags=(-DCMAKE_C_FLAGS="$flags")
    wrapper="$prefix/lib/libmoq.a"
    probes=(probe)
else
    consumer_flags=(-DCMAKE_CXX_FLAGS="$flags" -DCMAKE_CXX_STANDARD=17)
    wrapper="$build/test/libmoq-cpp.a"
    probes=(probe probe-cxx23)
fi
"${cmake_command[@]}" -S moq/test -B "$build/test" -DCMAKE_BUILD_TYPE=Debug -DCMAKE_PREFIX_PATH="$prefix" \
    "${consumer_flags[@]}" -DCMAKE_EXE_LINKER_FLAGS="$flags"
"${cmake_command[@]}" --build "$build/test" --parallel

# The wrapper objects must carry both sanitizers' checks, or the probe would only test itself.
# Read whole: under pipefail, `grep -q` closing the pipe early would fail nm.
symbols=$(nm "$wrapper")
for hook in __asan_report_ __ubsan_handle_; do
    if [[ "$symbols" != *"$hook"* ]]; then
        echo "sanitize: $wrapper has no $hook calls; the flags never reached the wrapper" >&2
        exit 1
    fi
done

for probe in "${probes[@]}"; do
    "$build/test/$probe"
done

pc="$prefix/lib/pkgconfig/moq-$lang.pc"
# Assigned first: set -e ignores a failing substitution inside a command's arguments.
pc_flags=$(pkg-config --cflags --libs "$pc")
# shellcheck disable=SC2086 # flags are flag lists.
if [[ "$lang" == c ]]; then
    "${CC:-cc}" -std=c11 $flags -o "$build/control" moq/test/sanitize.c $pc_flags
else
    "${CXX:-c++}" -std=c++17 -fno-exceptions -fno-rtti $flags -o "$build/control" moq/test/sanitize.cpp \
        "$wrapper" $pc_flags
fi

# Runs a control that must exit with `want`, hiding the report it is expected to print.
control() {
    local want=$1 mode=$2 status=0
    local log="$build/control-$mode-$want.log"
    "$build/control" "$mode" >"$log" 2>&1 || status=$?
    if [[ "$status" != "$want" ]]; then
        cat "$log" >&2
        echo "sanitize: control '$mode' under ASAN_OPTIONS=$ASAN_OPTIONS exited $status, want $want" >&2
        exit 1
    fi
}
control "$reported" leak
control "$reported" overflow
control "$reported" undefined
# The leak is LSan's report: with leak detection off, the same run passes.
ASAN_OPTIONS="detect_leaks=0:exitcode=$reported" control 0 leak
