#!/usr/bin/env bash
# Run kio's and moq-net's library tests under ThreadSanitizer (Linux). Observes the
# schedules that happen to run: a pass is evidence, not proof. Nightly only, since
# the sanitizer and `-Zbuild-std` are unstable.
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
# -Zbuild-std instruments std, so its locks and atomics are modeled rather than
# invisible. Its own target dir: no artifact is shared with the stable builds.
# Optimize the instrumented tests so exhaustive model checks fit nextest's timeouts.
CARGO_PROFILE_TEST_OPT_LEVEL=1 RUSTFLAGS="-Zsanitizer=thread" \
    "$cargo_cmd" nextest run --locked -p kio -p moq-net --lib --all-features \
        -Zbuild-std --target "$host" --target-dir "${CARGO_TARGET_DIR:-$PWD/target}/tsan"
