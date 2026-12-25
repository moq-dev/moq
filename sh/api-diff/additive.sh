#!/usr/bin/env bash
# Print whether main must preserve the published API. Older release trees
# have no version.json. A parse error must fail the caller, not waive the gate.
set -euo pipefail
if [[ -f version.json ]]; then
    jq -r '.phase == "additive"' version.json
else
    echo false
fi
