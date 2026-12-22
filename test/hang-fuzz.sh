#!/usr/bin/env bash
# Nightly fuzzes js/hang's binary parsers from a fresh seed; the printed settings replay a run.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_HANG_FUZZ_SEED=${MOQ_HANG_FUZZ_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_HANG_FUZZ_CASES=${MOQ_HANG_FUZZ_CASES:-500000}
export MOQ_HANG_FUZZ_SEED MOQ_HANG_FUZZ_CASES
echo "js/hang fuzz: MOQ_HANG_FUZZ_SEED=$MOQ_HANG_FUZZ_SEED MOQ_HANG_FUZZ_CASES=$MOQ_HANG_FUZZ_CASES"
uv run --no-project python sh/js/install.py frozen
bun test ./js/hang/src/fuzz.test.ts
