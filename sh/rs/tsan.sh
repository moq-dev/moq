#!/usr/bin/env bash
# Linux x86_64, nightly Rust with rust-src. TSan gives dynamic evidence for the
# concurrent schedules these tests exercise, not an exhaustive proof.
set -euo pipefail

suite=${1:-all}
case "$suite" in
    all | core | relay | media) ;;
    *)
        echo "usage: $0 [all|core|relay|media]" >&2
        exit 2
        ;;
esac

cd "$(git rev-parse --show-toplevel)"

COMPONENTS=rust-src source sh/rs/nightly.sh
host=$(rustc -vV | sed -n 's/^host: //p')
# Selecting nightly puts its Cargo ahead of the dev shell's mbx shim.
cargo_cmd=cargo
if command -v mbx >/dev/null 2>&1; then
    cargo_cmd=mbx
fi

# An explicit --target keeps the sanitizer off build scripts and proc macros, and
# -Zbuild-std instruments std so TSan sees its locks and atomics. Use the
# equivalent environment setting because mbx bypasses Cargo's -Z flags.
export CARGO_UNSTABLE_BUILD_STD='' CARGO_PROFILE_TEST_OPT_LEVEL=1 RUSTFLAGS="-Zsanitizer=thread"
common=(--locked --target "$host" --target-dir "${CARGO_TARGET_DIR:-$PWD/target}/tsan")

if [[ $suite == core || $suite == all ]]; then
    # Keep each library in one process to catch races between tests sharing globals.
    "$cargo_cmd" test "${common[@]}" -p kio -p kixel-net -p moq-net --lib --all-features
    if [[ $suite == core ]]; then
        exit 0
    fi
fi

# Isolate application tests in their own processes. In particular, moq-ffi tests
# install different clocks and shut down a process-wide runtime.
# Matching the Tokio suppression synchronously resolves hundreds of frames.
# GNU addr2line took 26 s with line tables, stalling the dial past its deadline.
# Give even relay children that clear PATH the absolute LLVM symbolizer path.
symbolizer=${LLVM_SYMBOLIZER_PATH:-$(command -v llvm-symbolizer || true)}
if [[ $symbolizer != /* || ! -x $symbolizer ]]; then
    echo "rs tsan: set LLVM_SYMBOLIZER_PATH to the absolute path of llvm-symbolizer" >&2
    exit 1
fi
export TSAN_OPTIONS="${TSAN_OPTIONS:+$TSAN_OPTIONS:}external_symbolizer_path=$symbolizer:suppressions=$PWD/sh/rs/tsan.supp"
nextest=(bash sh/rs/nextest.sh "$cargo_cmd" nextest run)
if [[ $suite == relay || $suite == all ]]; then
    # Keep the system allocator for TSan's interceptors. The kernel updates
    # io_uring rings outside TSan's view; the uring lane covers those workers.
    # TSan defers SIGUSR2 while the supervisor is parked in Rust's raw futex
    # wait, which only that signal would wake. Leave those two process tests
    # to normal nextest, keeping in-process handoff and shutdown under TSan.
    # Relay loopback tests each start several runtimes and relays. Running four
    # of them at once on the 4-vCPU Nightly runner oversubscribes TSan's worker
    # and shadow-memory overhead, making healthy tests miss their own deadlines.
    # Keep the tests and their deadlines unchanged while giving each process the
    # whole constrained runner.
    "${nextest[@]}" "${common[@]}" -p moq-relay --features test-support \
        --lib --test integration --test drills --test-threads 1 \
        -E 'not ((binary(=integration) & test(/(^|[:_])uring([:_]|$)/))
            | test(/^uring::tests::worker::/)
            | test(=handoff::a_relay_no_successor_takes_over_from_drains)
            | test(=handoff::a_restart_starts_the_new_relay_beside_the_old))'
fi

if [[ $suite == media || $suite == all ]]; then
    # Instrument native media dependencies, including vendored OpenH264.
    # cc reads TARGET_* only for cross-compilation, so name the triple explicitly.
    for flags in "CFLAGS_${host//-/_}" "CXXFLAGS_${host//-/_}"; do
        export "$flags=${!flags:-} -fsanitize=thread"
    done
    # Nightly's sanitizer linker does not inherit Nix's compiler wrapper RPATH.
    # Keep the C++ runtime and moq-audio's libasound discoverable when nextest
    # starts each instrumented binary, including on runners without system copies.
    if [[ $host == *-linux-* ]]; then
        stdcxx=$(dirname "$(g++ -print-file-name=libstdc++.so.6)")
        alsa=$(pkg-config --variable=libdir alsa)
        export LD_LIBRARY_PATH="$stdcxx:$alsa${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    fi
    "${nextest[@]}" "${common[@]}" -p moq-ffi -p moq-transcode --lib
    # Exercise device code without sound servers or a separately built plugin.
    "${nextest[@]}" "${common[@]}" -p moq-audio --features capture,playback,filter --lib --tests
fi
