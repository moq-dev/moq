#!/usr/bin/env bash
# Run kio's and moq-net's library tests under ThreadSanitizer (Linux). A pass covers
# only the schedules exercised. Nightly Rust provides the sanitizer and `-Zbuild-std`.
set -euo pipefail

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
# Optimize the instrumented model checks. Run each library in one process so
# ThreadSanitizer can also catch races between tests that share globals.
CARGO_UNSTABLE_BUILD_STD='' CARGO_PROFILE_TEST_OPT_LEVEL=1 RUSTFLAGS="-Zsanitizer=thread" \
    "$cargo_cmd" test --locked -p kio -p moq-net --lib --all-features \
    --target "$host" --target-dir "${CARGO_TARGET_DIR:-$PWD/target}/tsan"
