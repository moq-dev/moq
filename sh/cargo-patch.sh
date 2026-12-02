#!/usr/bin/env bash
# Every build resolves the crates crates.io users get: a git or path consumer never inherits
# a `[patch]`, and `cargo publish` ignores it, so a tracked one tests what nobody ships.
# A change spanning another repository lands there first; then bump to the published version.
set -euo pipefail
cd "$(dirname "$0")/.."
status=0
while IFS= read -r -d '' file; do
    # A `[patch.*]` table, or a top-level `patch.*` dotted key.
    if grep -nE '^[[:space:]]*(\[[[:space:]]*patch[].[:space:]]|patch\.)' "$file"; then
        echo "error: $file patches a dependency; publish the change and bump to it instead" >&2
        status=1
    fi
done < <(git ls-files -z -- 'Cargo.toml' '*/Cargo.toml')
while IFS= read -r -d '' file; do
    if grep -nE '^[[:space:]]*(\[[[:space:]]*patch[].[:space:]]|patch\.|paths[[:space:]]*=)' "$file"; then
        echo "error: $file overrides a dependency; publish the change and bump to it instead" >&2
        status=1
    fi
done < <(git ls-files -z -- '.cargo/config.toml' '.cargo/config' '*/.cargo/config.toml' '*/.cargo/config')
exit "$status"
