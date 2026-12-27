#!/usr/bin/env bash
set -euo pipefail

# Check each root alone so a sibling cannot supply a missing feature edge.
# Check crossbeam-epoch on normal edges and feature leakage on test edges too.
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
