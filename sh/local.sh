#!/usr/bin/env bash
# Admit a local suite once; cheap selection runs before calling this launcher.
set -euo pipefail

if [[ $# == 0 ]]; then
    echo 'usage: sh/local.sh COMMAND [ARGS...]' >&2
    exit 2
fi
if [[ "${GITHUB_ACTIONS:-}" == true ]]; then
    exec "$@"
fi
if [[ "${LOCAL_SUPERVISED:-}" == 1 ]]; then
    exec "$@"
fi
if [[ "${QUEST_GATE_ADMITTED:-}" == 1 ]]; then
    exec bun --no-env-file --no-orphans "${BASH_SOURCE[0]%/*}/local.ts" "$@"
fi
exec bash "${BASH_SOURCE[0]%/*}/quest.sh" gate bun --no-env-file --no-orphans "${BASH_SOURCE[0]%/*}/local.ts" "$@"
