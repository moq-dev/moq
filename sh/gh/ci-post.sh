#!/usr/bin/env bash
# Post a CI job's result to Kixel Quest with flake.lock's quest, in a job granting `id-token: write`.
#
# Usage: sh/gh/ci-post.sh <job> <status> <started-at> <report-dir> [ended-at]
#
# The report directory holds a `junit.xml`, a `metrics.json`, or both under `<task>/`, and is absent when
# the job stopped before measuring anything. Without an end, the job ends now.
set -euo pipefail

job=$1 status=$2 started=$3 report=$4 ended=${5:-}
args=(--job "$job" --status "$status" --started-at "$started")
if [[ -n "$ended" ]]; then args+=(--ended-at "$ended"); fi
if [[ -d "$report" ]]; then args+=(--report "$report"); fi
export QUEST_INGEST_URL=https://kixel.quest
exec nix run --inputs-from . quest -- ci post "${args[@]}"
