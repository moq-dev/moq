#!/usr/bin/env bash
# Build this checkout's wire-compat binaries into a directory:
#
#     just test wire-compat-build DIR
#
# compat.sh runs it unless WIRE_COMPAT_BIN names a directory it already filled.
set -euo pipefail

DEST="${1:?usage: build.sh DIR}"
mkdir -p "$DEST"
DEST=$(CDPATH='' cd -- "$DEST" && pwd)
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
# shellcheck source-path=SCRIPTDIR source=../../lib/harness.sh
source test/lib/harness.sh
cargo build --locked -p moq-cli -p moq-relay -p moq-interop --bin moq --bin moq-relay --bin interop-boundary
TARGET=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')
# harness_stage places files under HARNESS_RUN.
HARNESS_RUN="$DEST"
for binary in moq moq-relay interop-boundary; do
    # A leftover may be a hard link to this very file, or to a kept run's copy.
    rm -f "$DEST/$binary"
    harness_stage "$binary" "$TARGET/debug/$binary"
done
