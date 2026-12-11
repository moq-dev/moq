#!/usr/bin/env bash
# Measure what the repository-wide lint modules and the tooling tests cost on a
# one-file branch: sh/scope-cost.sh REV [RUNS]
#
# For each scenario, a scratch worktree at REV commits one edit and runs
# `sh/dispatch.sh check` against its parent with only those modules, RUNS times
# after one untimed warmup, and prints each run's wall and CPU seconds. Run it
# inside the dev shell, as `just check` is.
set -euo pipefail

rev=${1:?usage: sh/scope-cost.sh REV [RUNS]}
runs=${2:-3}
modules='biome markdown shell toml nix justfile tooling'

root=$(git rev-parse --show-toplevel)
tree=$root/.tmp/scope-cost
times=$root/.tmp/scope-cost.times
# A run killed before its trap leaves the worktree behind.
git worktree remove --force "$tree" 2>/dev/null || true
git worktree add --quiet --detach "$tree" "$rev"
trap 'git worktree remove --force "$tree"' EXIT

edit() {
    case "$1" in
        doc) printf '\nA scratch paragraph.\n' >>"$tree/doc/index.md" ;;
        script) printf '# A scratch comment.\n' >>"$tree/sh/text.sh" ;;
        toml) printf '# A scratch comment.\n' >>"$tree/deny.toml" ;;
        rust) printf '// A scratch comment.\n' >>"$tree/rs/moq-net/src/lib.rs" ;;
    esac
}

printf '%-8s %-4s %8s %8s\n' scenario run wall_s cpu_s
for scenario in doc script toml rust; do
    git -C "$tree" checkout --quiet --detach "$rev"
    edit "$scenario"
    git -C "$tree" commit --quiet --all --no-verify --message "scope-cost $scenario"
    for ((run = 0; run <= runs; run++)); do
        (cd "$tree" && CHECK_MODULES=$modules CHECK_TIMES=$times sh/dispatch.sh check HEAD~1 >/dev/null 2>&1) || {
            echo "error: $scenario run $run failed; rerun its dispatch at $rev to see why" >&2
            exit 1
        }
        ((run > 0)) || continue
        # The last row is the whole run's wall seconds and CPU milliseconds.
        read -r wall cpu _ < <(tail -n 1 "$times")
        printf '%-8s %-4s %8s %8s\n' "$scenario" "$run" "$wall" "$((cpu / 1000)).$((cpu % 1000 / 100))"
    done
done
