#!/usr/bin/env bash
# Time `just check` with and without quest.toml's task cache over one edit at a time.
#
# Usage: bench/check-cache.sh REF [SCENARIO...]
# REF is the dispatcher to compare against, such as origin/main: its sh/dispatch.sh
# runs in this checkout over the same edit. Each scenario appends a fresh comment
# to the files it names, runs each dispatcher twice in turn (the first run misses
# every cache, the second reruns unchanged), then restores the files. Run it
# through `quest gate` on a clean tree; it prints one row per run: the variant,
# scenario, run, and the wall and child CPU seconds sh/dispatch.sh reports.
# Scenarios: docs (a Markdown page and a shell script), script (sh/text.sh only), js, go, cpp.
set -euo pipefail

ref=${1:?usage: bench/check-cache.sh REF [SCENARIO...]}
shift
(($#)) || set -- docs js go cpp
cd "$(git rev-parse --show-toplevel)"
if [[ -n "$(git status --porcelain)" ]]; then
    echo "error: commit or set aside your changes first; each scenario restores its files from HEAD" >&2
    exit 1
fi

scratch=.tmp/check-cache
# Each variant is a dispatcher with its own domain files beside it.
rm -rf "$scratch/before" "$scratch/after"
mkdir -p "$scratch/before" "$scratch/after"
git archive "$ref" sh | tar -x -C "$scratch/before" --strip-components=1
cp -r sh/. "$scratch/after"

declare -A edits=(
    [script]="sh/text.sh"
    [docs]="CONTRIBUTING.md sh/text.sh"
    [js]="js/signals/src/index.ts"
    [go]="go/wrapper/doc.go"
    [cpp]="cpp/moq/src/moq.cpp"
)

edit() {
    local file nonce
    nonce=$(python3 -c 'import uuid; print(uuid.uuid4())')
    for file; do
        case "$file" in
            *.md) printf '\nScratch %s.\n' "$nonce" >>"$file" ;;
            *.sh) printf '# Scratch %s.\n' "$nonce" >>"$file" ;;
            # gofmt wants a blank line before a trailing comment.
            *) printf '\n// Scratch %s.\n' "$nonce" >>"$file" ;;
        esac
    done
}

printf 'variant\tscenario\trun\twall_s\tcpu_s\tstatus\n'
for scenario; do
    files=${edits[$scenario]:?unknown scenario $scenario}
    # shellcheck disable=SC2086 # The list holds plain paths.
    trap 'git checkout -q -- $files' EXIT
    for variant in before after; do
        # shellcheck disable=SC2086
        edit $files
        for run in cold warm; do
            times=$scratch/$variant-$scenario-$run.times
            status=0
            rm -f "$times"
            CHECK_TIMES=$times bash "$scratch/$variant/dispatch.sh" check HEAD >"$scratch/$variant-$scenario-$run.log" 2>&1 || status=$?
            # A dispatch that stops before timing anything, such as at its tool preflight, has no row.
            wall=- cpu=-
            if [[ -s "$times" ]]; then
                read -r wall cpu _ < <(tail -n1 "$times")
                cpu=$((cpu / 1000))
            fi
            printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$variant" "$scenario" "$run" "$wall" "$cpu" "$status"
        done
        # shellcheck disable=SC2086
        git checkout -q -- $files
    done
done
