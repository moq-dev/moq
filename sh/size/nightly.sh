#!/usr/bin/env bash
# Load the latest completed history, then retain the new report even if growth fails.
set -euo pipefail
out=${1:?usage: nightly.sh OUTPUT RUN}
run=${2:?usage: nightly.sh OUTPUT RUN}
mkdir -p "$out"
history=()
# A failed collector may leave no history in the newest run, so search the retained
# ones, newest first, rather than silently discarding the older baseline.
runs=$(gh api "repos/{owner}/{repo}/actions/artifacts?name=nightly-size-history&per_page=100" \
    --jq '.artifacts[] | select(.workflow_run.head_branch == "main" and .workflow_run.head_repository_id == .workflow_run.repository_id and (.expired | not)) | .workflow_run.id')
while IFS= read -r prior; do
    [[ -n "$prior" && "$prior" != "$run" ]] || continue
    previous="$out/previous/$prior"
    gh run download "$prior" --name nightly-size-history --dir "$previous"
    # Failed collectors can upload diagnostics without producing a history.
    if [[ -f "$previous/history.json" ]]; then
        history=(--history "$previous/history.json")
        break
    fi
done <<<"$runs"
sh/size/collect.sh "$out" "$run"
status=0
python3 sh/size/report.py "$out" "${history[@]}" || status=$?
{
    cat "$out/summary.md"
    printf '\n<details><summary>FFI crate attribution</summary>\n\n```text\n'
    cat "$out/ffi-bloat.txt"
    printf '\n```\n</details>\n'
} >>"${GITHUB_STEP_SUMMARY:-/dev/stdout}"
exit "$status"
