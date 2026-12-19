#!/usr/bin/env bash
# MOQ_RESUME_SEED replays each runner's independent random search.
# Both replay identical histories from vectors/resume-model/regressions.json.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_RESUME_SEED=${MOQ_RESUME_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_RESUME_CASES=${MOQ_RESUME_CASES:-4096}
export MOQ_RESUME_SEED MOQ_RESUME_CASES
echo "Resume model: MOQ_RESUME_SEED=$MOQ_RESUME_SEED MOQ_RESUME_CASES=$MOQ_RESUME_CASES"
just rs test -p moq-net --features async --lib -E 'test(=model::resume_model::readers_match_the_logical_track)'
uv run --no-project python sh/js/install.py frozen
bun test ./js/net/src/resume.model.test.ts
