#!/usr/bin/env bash
# Audit the root workspace against all of deny.toml, and every standalone workspace's advisories.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

failed=()
echo "Auditing Cargo.lock"
cargo deny check --show-stats || failed+=(Cargo.lock)

# Every tracked lockfile, so a new workspace can't fall out of the audit. Only
# advisories: bench/cc-sim compares QUIC stacks that the root bans. Assigned
# first, so a failing `git` fails the audit instead of skipping them.
locks=$(git ls-files '*/Cargo.lock')
while IFS= read -r lock; do
    [[ -n "$lock" ]] || continue
    echo "Auditing $lock"
    cargo deny --manifest-path "${lock%Cargo.lock}Cargo.toml" --locked check advisories </dev/null || failed+=("$lock")
done <<<"$locks"

if ((${#failed[@]})); then
    printf 'Audit failed: %s\n' "${failed[@]}" >&2
    exit 1
fi
