#!/usr/bin/env bash
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi

# Even the full matrix must keep this library build free of dev-dependencies.
if [[ $# != 0 && ! ($# == 1 && $1 == --all) ]]; then
    echo 'usage: just rs net-features [--all]' >&2
    exit 2
fi

# shellcheck source=sh/checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

# One library at a time. A sibling or a test can supply missing async wrappers
# on handles that the library returns without ever awaiting them itself.
for crate in moq-json hang moq-stats moq-mux; do
    flags=(-p "$crate" --no-default-features)
    run cargo check --locked --lib "${flags[@]}"
    flags+=(--features async)
    run cargo check --locked --lib "${flags[@]}"
    normal=$(cargo tree --locked "${flags[@]}" -e normal --prefix none --format '{lib} {f}')
    if grep -E '^(kio|moq_net|moq_json|hang) ' <<<"$normal" | grep -vw async; then
        failed+=("$crate/async must enable async on its dependencies")
    fi
done
# The player always uses the async muxer.
run cargo check --locked --lib -p moq-watch --no-default-features

traces=$(mktemp -d)
trap 'rm -rf "$traces"' EXIT
packages=(-p kio -p kixel-net -p moq-net)
for storage in default safe; do
    flags=()
    if [[ $storage == safe ]]; then flags+=(--no-default-features); fi
    run cargo clippy --locked "${packages[@]}" "${flags[@]}" --lib -- -D warnings
    run env RUSTDOCFLAGS="-D warnings" cargo doc --locked "${packages[@]}" "${flags[@]}" --no-deps
    mkdir "$traces/$storage"
    run env STORAGE_TRACE_DIR="$traces/$storage" bash sh/rs/nextest.sh cargo nextest run --locked "${packages[@]}" "${flags[@]}" --tests
done
# Keep sessions, downstream Send checks and the allocation counter in the safe suite.
run bash sh/rs/nextest.sh cargo nextest run --locked -p moq-net --no-default-features --features async --tests
# The canonical storage allocation counter, on the safe chain storage it weighs.
run bash sh/rs/nextest.sh cargo nextest run --locked -p moq-net --no-default-features --features _fuzz --test canonical_charge
for trace in log model; do
    run diff -u "$traces/default/$trace" "$traces/safe/$trace"
done
finish
