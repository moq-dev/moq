#!/usr/bin/env bash
# Pair against the last scheduled run that reached this group's workload.
set -euo pipefail

if [[ $# != 0 ]]; then
    echo "usage: previous-nightly.sh" >&2
    exit 2
fi
: "${BENCH_JOB:?expected the benchmark matrix name}"
# A failed regression gate still makes a usable base, but a setup failure does not.
# Only Nightly's weekly run holds benchmarks, and its title tells it from the batches.
# The last run of the retired weekly.yml is the first one's base; drop it after that.
for workflow in nightly.yml weekly.yml; do
    runs=$(gh run list --workflow "$workflow" --branch main --event schedule --status completed --limit 100 \
        --json databaseId,headSha,conclusion,displayTitle \
        --jq '.[] | select(.conclusion != "cancelled" and (.displayTitle | . == "Nightly (weekly)" or . == "Weekly")) | [.databaseId,.headSha] | @tsv')
    while IFS=$'	' read -r run commit; do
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
