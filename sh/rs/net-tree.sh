#!/usr/bin/env bash
set -euo pipefail

# Check each root alone so a sibling cannot supply a missing feature edge.
# The benchmark and pool probes use crossbeam-epoch as a dev-dependency.
# Check its absence on normal edges and feature leakage on test edges too.
crates=(kio kixel-net moq-net)
for crate in "${crates[@]}"; do
    tree=(cargo tree --locked -p "$crate" --prefix none --format '{p} [{f}]')
    normal=$("${tree[@]}" -e normal)
    if ! grep -q '^crossbeam-epoch ' <<<"$normal" ||
        grep -E '^(kio|kixel-net|moq-net) ' <<<"$normal" | grep -v '\[[^]]*unsafe'; then
        echo "$crate must enable unsafe storage by default throughout its normal dependencies" >&2
        exit 1
    fi
    if grep -E '^tokio |^(kio|kixel-net|moq-net) .*\[[^]]*(_fuzz|async)' <<<"$normal"; then
        echo "$crate must remain poll-only by default" >&2
        exit 1
    fi
    for mode in poll async; do
        args=(--no-default-features)
        if [[ $mode == async ]]; then args+=(--features async); fi
        normal=$("${tree[@]}" -e normal "${args[@]}")
        tests=$("${tree[@]}" "${args[@]}")
        if grep -E '^crossbeam-epoch |^(kio|kixel-net|moq-net) .*\[[^]]*unsafe' <<<"$normal" ||
            grep -E '^(kio|kixel-net|moq-net) .*\[[^]]*(default|unsafe)' <<<"$tests"; then
            echo "$crate ($mode) enabled unsafe storage without defaults" >&2
            exit 1
        fi
        if [[ $mode == poll ]]; then
            if grep -E '^tokio ' <<<"$normal" || grep -E '^(kixel-net|moq-net) .*\[[^]]*(_fuzz|async)' <<<"$tests"; then
                echo "$crate without async must keep the poll-only model" >&2
                exit 1
            fi
        fi
    done
done
