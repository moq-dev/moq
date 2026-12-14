#!/usr/bin/env bash
# Pair against the last scheduled run that reached this group's workload.
set -euo pipefail

if [[ $# != 0 ]]; then
    echo "usage: previous-nightly.sh" >&2
    exit 2
fi
: "${BENCH_JOB:?expected the benchmark matrix name}"
# Historical Nightly runs bridge the first Weekly after the split. A failed
# regression gate still makes a usable base, but a setup failure does not.
for workflow in weekly.yml nightly.yml; do
    # Before Weekly split out gateways, the supplemental job ran moq-hls.
    # Drop this bridge with the historical Nightly lookup.
    if [[ $workflow == nightly.yml && $BENCH_JOB == "Rust gateway benchmarks" ]]; then
        BENCH_JOB="Rust supplemental benchmarks"
    fi
    runs=$(gh run list --workflow "$workflow" --branch main --event schedule --status completed --limit 100 \
        --json databaseId,headSha,conclusion --jq '.[] | select(.conclusion != "cancelled") | [.databaseId,.headSha] | @tsv')
    while IFS=$'\t' read -r run commit; do
        [[ -n "$run" && "$run" != "${GITHUB_RUN_ID:-}" ]] || continue
        jobs=$(gh api --paginate "repos/{owner}/{repo}/actions/runs/$run/jobs?per_page=100" \
            --jq '.jobs[] | select(any(.steps[]?; .name == "Run workload" and (.conclusion == "success" or .conclusion == "failure"))) | .name')
        while IFS= read -r job; do
            if [[ ${job##* / } == "Nightly ($BENCH_JOB)" ]]; then
                echo "$commit"
                exit 0
            fi
        done <<<"$jobs"
    done <<<"$runs"
done
echo "nightly: no previous scheduled benchmark for $BENCH_JOB on main" >&2
exit 1
