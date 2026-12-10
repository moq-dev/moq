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
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS-4}"
export TOKIO_WORKER_THREADS="${TOKIO_WORKER_THREADS-2}"
if [[ ! -v CARGO_BUILD_JOBS ]]; then
    cpus=$( (nproc || sysctl -n hw.ncpu) 2>/dev/null || echo 8)
    [[ "$cpus" =~ ^[1-9][0-9]*$ ]] || cpus=8
    ((cpus <= 8)) || cpus=8
    export CARGO_BUILD_JOBS=$cpus
fi
if [[ "${LOCAL_SUPERVISED:-}" == 1 ]]; then
    exec "$@"
fi
if [[ "${QUEST_GATE_ADMITTED:-}" == 1 ]]; then
    exec bun --no-env-file --no-orphans "${BASH_SOURCE[0]%/*}/local.ts" "$@"
fi
exec bash "${BASH_SOURCE[0]%/*}/quest.sh" gate bun --no-env-file --no-orphans "${BASH_SOURCE[0]%/*}/local.ts" "$@"
