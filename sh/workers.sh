#!/usr/bin/env bash
# Return the worker budget for one checkout. Explicit QUEST_WORKERS is useful
# for a host-wide policy and takes precedence everywhere. Dedicated CI keeps
# the full runner parallelism unless that policy is set.
moq_workers() {
    local cpus value
    cpus=$(getconf _NPROCESSORS_ONLN)
    if [[ -n "${QUEST_WORKERS:-}" ]]; then
        value=$QUEST_WORKERS
    elif [[ "${GITHUB_ACTIONS:-}" == true || "${CHECK_DEDICATED_HOST:-}" == 1 ]]; then
        value=$cpus
    else
        value=$((cpus < 8 ? cpus : 8))
    fi
    if [[ ! "$value" =~ ^[1-9][0-9]*$ ]]; then
        echo "error: QUEST_WORKERS must be a positive integer, not '$value'" >&2
        return 2
    fi
    echo "$value"
}

moq_cargo_jobs() {
    local value
    if [[ -n "${CARGO_BUILD_JOBS:-}" ]]; then
        value=$CARGO_BUILD_JOBS
        if [[ ! "$value" =~ ^[1-9][0-9]*$ ]]; then
            echo "error: CARGO_BUILD_JOBS must be a positive integer, not '$value'" >&2
            return 2
        fi
        echo "$value"
    else
        moq_workers
    fi
}
