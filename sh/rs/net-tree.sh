#!/usr/bin/env bash
set -euo pipefail

# Check each root alone so a sibling cannot supply a missing feature edge.
# Test edges must not leak `async` or `_fuzz` either, or the poll-only tests would hide it.
for crate in kio kixel-net moq-net; do
    tree=(cargo tree --locked -p "$crate" --prefix none --format '{p} [{f}]')
    normal=$("${tree[@]}" -e normal)
    tests=$("${tree[@]}")
    if grep -E '^tokio |^(kio|kixel-net|moq-net) .*\[[^]]*(_fuzz|async)' <<<"$normal" ||
        grep -E '^(kixel-net|moq-net) .*\[[^]]*(_fuzz|async)' <<<"$tests"; then
        echo "$crate must remain poll-only by default" >&2
        exit 1
    fi
done

# A library can return a handle it never awaits, so only its caller would miss the wrappers.
for crate in moq-json hang moq-stats moq-mux; do
    normal=$(cargo tree --locked -p "$crate" --no-default-features --features async -e normal --prefix none --format '{lib} {f}')
    if grep -E '^(kio|moq_net|moq_json|hang) ' <<<"$normal" | grep -vw async; then
        echo "$crate/async must enable async on its dependencies" >&2
        exit 1
    fi
done

normal=$(cargo tree --locked -p hang -e normal --prefix none)
if grep '^tokio ' <<<"$normal"; then
    echo "hang must remain poll-only by default" >&2
    exit 1
fi

# moq-mux needs Tokio through kio's timers, but neither the muxer nor mp4-atom uses it directly.
direct=$(cargo tree --locked -p moq-mux -e normal --depth 1 --prefix none --format '{p} [{f}]')
if grep -E '^tokio |^mp4-atom .*\[[^]]*tokio' <<<"$direct"; then
    echo "moq-mux must keep Tokio out of its direct dependencies and mp4-atom" >&2
    exit 1
fi

normal=$(cargo tree --locked -p moq-hls --no-default-features -e normal --prefix none)
if grep -E '^(reqwest|rind) ' <<<"$normal"; then
    echo "moq-hls without async must not pull in reqwest or rind" >&2
    exit 1
fi
