#!/usr/bin/env bash
# MOQ_JSON_SEED replays each runner's independent random search.
# Paste a minimized failure into vectors/json/*-regressions.json to replay the same history in both.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_JSON_SEED=${MOQ_JSON_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_JSON_CASES=${MOQ_JSON_CASES:-4096}
export MOQ_JSON_SEED MOQ_JSON_CASES
echo "JSON codec properties: MOQ_JSON_SEED=$MOQ_JSON_SEED MOQ_JSON_CASES=$MOQ_JSON_CASES"
uv run --no-project python sh/js/install.py frozen
just rs test -p moq-json --lib -E 'test(snapshot_codec_property) | test(window_codec_property)'
bun test ./js/json/src/snapshot/properties.test.ts ./js/json/src/window/properties.test.ts
bun check --no-script -p js/json/bench/tsconfig.json
bun js/json/bench/codec.ts

# Reuse Nightly's replayable seed and installed Bun workspace for signal schedules.
echo "Signal properties: MOQ_SIGNALS_SEED=$MOQ_JSON_SEED"
MOQ_SIGNALS_SEED=$MOQ_JSON_SEED bun test ./js/signals/src/properties.test.ts
