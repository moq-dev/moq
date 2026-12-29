#!/usr/bin/env bash
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../workers.sh
source "$(dirname "$0")/../workers.sh"

# nextest has no environment binding for this flag. Explicit runner options
# take precedence; arguments after `--` are test filters instead.
if [[ -n "${NEXTEST_NO_FAIL_FAST:-}" ]]; then
    case "${1:-} ${2:-} ${3:-}" in
        'cargo nextest run' | 'cargo llvm-cov nextest')
            no_fail_fast=1
            for arg in "${@:4}"; do
                case "$arg" in
                    --) break ;;
                    --fail-fast | --ff | --no-fail-fast | --nff | --max-fail | --max-fail=* | --no-run)
                        no_fail_fast=
                        break
                        ;;
                esac
            done
            if [[ -n "$no_fail_fast" ]]; then set -- "${@:1:3}" --no-fail-fast "${@:4}"; fi
            ;;
    esac
fi

# Bound multi-thread Tokio runtimes inside local nextest runs so parallel test
# binaries do not each spawn `nproc` worker threads; explicit `.worker_threads`
# calls and caller overrides take precedence.
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
    export TOKIO_WORKER_THREADS="${TOKIO_WORKER_THREADS-2}"
    if [[ -z "${NEXTEST_TEST_THREADS+x}" ]]; then NEXTEST_TEST_THREADS=$(moq_workers); fi
    export NEXTEST_TEST_THREADS
fi

# Rings share the user's locked-memory accounting across processes. Hosted CI
# can raise its hard limit; local shells use the hard limit the host grants.
if [[ "$(uname -s)" == Linux ]]; then
    if [[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" != self-hosted ]]; then
        sudo prlimit --pid "$$" --memlock=67108864
    else
        ulimit -Sl "$(ulimit -Hl)"
    fi
fi
local=$(dirname "$0")/../local.sh
if [[ -z "${NEXTEST_REPORTS:-}" ]]; then exec bash "$local" "$@"; fi

# Keep each run's JUnit report, which the next run overwrites, as `<NEXTEST_REPORTS>/nextest-<n>/junit.xml`.
junit=${CARGO_TARGET_DIR:-target}/nextest/${NEXTEST_PROFILE:-default}/junit.xml
rm -f "$junit"
n=1
while [[ -e "$NEXTEST_REPORTS/nextest-$n" ]]; do n=$((n + 1)); done
# Numbered before running, so a run that fails to build reports nothing without renaming the later ones.
mkdir -p "$NEXTEST_REPORTS/nextest-$n"
status=0
bash "$local" "$@" || status=$?
if [[ -s "$junit" ]]; then mv "$junit" "$NEXTEST_REPORTS/nextest-$n/junit.xml"; fi
exit "$status"
