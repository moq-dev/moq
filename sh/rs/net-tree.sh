#!/usr/bin/env bash
set -euo pipefail

# moq-mux needs Tokio through kio's timers, but neither the muxer nor mp4-atom uses it directly.
direct=$(cargo tree --locked -p moq-mux -e normal --depth 1 --prefix none --format '{p} [{f}]')
if grep -E '^tokio |^mp4-atom .*\[[^]]*tokio' <<<"$direct"; then
    echo "moq-mux must keep Tokio out of its direct dependencies and mp4-atom" >&2
    exit 1
fi
